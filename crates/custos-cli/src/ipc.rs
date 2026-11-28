//! Engine-side IPC surface (setux-002 deliverable 3): the method set the
//! settings panel and tray consume, served on the local socket from
//! `custos start`.
//!
//! Liveness IS the status: a panel's green 服务运行中 badge means the socket
//! answered — there is no static state behind it. Configuration truth is
//! reported from the running process (argv) plus the validated config
//! snapshot; applies persist what the engine owns (`[service].interval_ms`
//! in the TOML, comment-preserving via toml_edit) and attempt a service
//! restart through the platform's init-system controller when one is
//! available, reporting the honest outcome either way.

use custos_config::{ChannelConfig, ValidatedConfig};
use custos_ipc::Handler;
use custos_platform::ServiceState;
use custos_store::Store;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

/// Everything the handler reads, assembled once at startup.
pub struct IpcContext {
    /// Config file path as given on the command line (process truth).
    pub config_path: String,
    /// State database path as given on the command line.
    pub db_path: String,
    /// Effective tick interval (flag > `[service].interval_ms` > default).
    pub interval_ms: u64,
    pub started_at: Instant,
    pub started_at_unix_ms: u64,
    /// Validated config snapshot from startup: resources for the monitoring
    /// page, notification channels for the notifications page.
    pub config: ValidatedConfig,
    /// Live store: per-resource latest health for the badge/table.
    pub store: Arc<Store>,
}

/// Best-effort controller status for the `custos` unit, surfaced so the
/// panel can distinguish "engine process alive" from "service manager
/// supervises it". `None` = no service manager knows this unit (a
/// foreground `custos start`).
fn service_unit_state() -> Option<String> {
    let controller = custos_platform::default_service_controller();
    match controller.status("custos") {
        Ok(ServiceState::Running) => Some("running".into()),
        Ok(ServiceState::Stopped) => Some("stopped".into()),
        Ok(_) => Some("transitioning".into()),
        Err(_) => None,
    }
}

pub struct EngineIpc {
    pub ctx: IpcContext,
}

impl Handler for EngineIpc {
    fn handle(&self, method: &str, params: &Value) -> Result<Value, String> {
        match method {
            "status" => Ok(self.status()),
            "resources.list" => self.resources(),
            "settings.get" => Ok(self.settings_get()),
            "settings.diff" => self.settings_diff(params),
            "settings.apply" => self.settings_apply(params),
            "notify.get" => Ok(self.notify_get()),
            _ => Err(format!("unknown method: {method}")),
        }
    }
}

impl EngineIpc {
    fn status(&self) -> Value {
        json!({
            "pid": std::process::id(),
            "version": env!("CARGO_PKG_VERSION"),
            "started_at_unix_ms": self.ctx.started_at_unix_ms,
            "uptime_ms": self.ctx.started_at.elapsed().as_millis() as u64,
            "config_path": self.ctx.config_path,
            "db_path": self.ctx.db_path,
            "interval_ms": self.ctx.interval_ms,
            "watching": self.ctx.config.resources.len(),
            "service_unit_state": service_unit_state(),
        })
    }

    fn resources(&self) -> Result<Value, String> {
        // Latest health row per resource id (the store keeps the newest
        // first per resource; a BTreeMap keeps the first win predictable).
        let rows = self.ctx.store.latest_health().map_err(|e| e.to_string())?;
        let mut latest: BTreeMap<&str, &custos_store::ProbeRow> = BTreeMap::new();
        for row in &rows {
            latest.entry(row.resource_id.as_str()).or_insert(row);
        }
        let resources: Vec<Value> = self
            .ctx
            .config
            .resources
            .iter()
            .map(|r| {
                // 等待依赖: an upstream is failing, so this resource is not
                // judged on its own probe (the engine skips gated checks).
                let waiting_on_dep = r.dependencies.iter().any(|d| {
                    latest
                        .get(d.target_resource_id.as_str())
                        .is_some_and(|row| !row.succeeded)
                });
                let state = if waiting_on_dep {
                    "wait"
                } else {
                    match latest.get(r.id.as_str()) {
                        Some(row) if row.succeeded => "ok",
                        Some(_) => "fail",
                        None => "unknown",
                    }
                };
                let probe = latest.get(r.id.as_str()).map(|row| {
                    json!({
                        "probe": row.probe_name,
                        "succeeded": row.succeeded,
                        "observation": row.observation,
                        "at_unix_ms": row.collected_at_unix_ms,
                    })
                });
                json!({
                    "id": r.id.as_str(),
                    "display_name": r.display_name,
                    "resource_type": r.resource_type,
                    "dependencies": r
                        .dependencies
                        .iter()
                        .map(|d| {
                            self.ctx
                                .config
                                .resource(&d.target_resource_id)
                                .map(|t| t.display_name.clone())
                                .unwrap_or_else(|| d.target_resource_id.as_str().to_owned())
                        })
                        .collect::<Vec<_>>(),
                    "plans": r.recovery_policy.plans.len(),
                    "enabled": r.enabled,
                    "state": state,
                    "health": probe,
                })
            })
            .collect();
        Ok(json!({ "resources": resources }))
    }

    fn settings_get(&self) -> Value {
        json!({
            "service": {
                // The engine is answering over IPC, so from the user's
                // perspective the service is on; the diff captures turning
                // it off, and apply resolves that through the platform
                // controller when one exists.
                "enabled": true,
                "interval_ms": self.ctx.interval_ms,
                "config_path": self.ctx.config_path,
                "db_path": self.ctx.db_path,
            },
            "sources": {
                // 运行参数 source: UCI on OpenWrt (the init script passes
                // them as flags), otherwise the process/service definition.
                "runtime": if custos_platform::openwrt::is_openwrt() {
                    "UCI"
                } else {
                    "process"
                },
                "monitoring": "TOML",
            },
            "platform": std::env::consts::OS,
        })
    }

    /// Validates a candidate and returns the review rows (设置/当前值/新值)
    /// for the apply-review page. Pure: no I/O beyond the config file
    /// existence probe, so it is safe to call repeatedly.
    fn candidate_review(
        &self,
        params: &Value,
    ) -> Result<(Vec<Value>, bool, Option<String>), String> {
        let service = params
            .get("service")
            .ok_or_else(|| "missing params.service".to_string())?;
        let cur_enabled = true;
        let cur_interval_ms = self.ctx.interval_ms;
        let cur_config = self.ctx.config_path.clone();
        let cur_db = self.ctx.db_path.clone();

        let enabled = service
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(cur_enabled);
        let interval_sec = service
            .get("interval_sec")
            .and_then(Value::as_f64)
            .unwrap_or(cur_interval_ms as f64 / 1000.0);
        let config_path = service
            .get("config_path")
            .and_then(Value::as_str)
            .unwrap_or(&cur_config);
        let db_path = service
            .get("db_path")
            .and_then(Value::as_str)
            .unwrap_or(&cur_db);

        // Validation mirrors the prototype's service-page preflight: the
        // interval must be positive and both paths non-empty; the config
        // path must point at an existing file (the apply chain reads it).
        let problem =
            if interval_sec <= 0.0 || config_path.trim().is_empty() || db_path.trim().is_empty() {
                Some("检查周期和两个文件路径。".to_string())
            } else if !std::path::Path::new(config_path).is_file() {
                Some(format!("监控配置文件不存在：{config_path}"))
            } else {
                None
            };

        let mut rows = Vec::new();
        if enabled != cur_enabled {
            rows.push(json!({
                "setting": "启用服务",
                "current": "开启",
                "proposed": if enabled { "开启" } else { "关闭" },
            }));
        }
        let proposed_interval_ms = (interval_sec * 1000.0).round() as u64;
        if proposed_interval_ms != cur_interval_ms {
            rows.push(json!({
                "setting": "引擎检查周期",
                "current": fmt_secs(cur_interval_ms),
                "proposed": fmt_secs(proposed_interval_ms),
            }));
        }
        if config_path != cur_config {
            rows.push(json!({
                "setting": "监控配置文件",
                "current": cur_config,
                "proposed": config_path,
            }));
        }
        if db_path != cur_db {
            rows.push(json!({
                "setting": "状态数据库",
                "current": cur_db,
                "proposed": db_path,
            }));
        }
        Ok((rows, problem.is_none(), problem))
    }

    fn settings_diff(&self, params: &Value) -> Result<Value, String> {
        let (rows, valid, problem) = self.candidate_review(params)?;
        Ok(json!({
            "rows": rows,
            "valid": valid,
            "problem": problem,
        }))
    }

    fn settings_apply(&self, params: &Value) -> Result<Value, String> {
        let (rows, valid, problem) = self.candidate_review(params)?;
        if !valid {
            return Err(problem.unwrap_or_else(|| "参数校验失败".into()));
        }
        let service = params
            .get("service")
            .ok_or_else(|| "missing params.service".to_string())?;
        let enabled = service
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let interval_sec = service
            .get("interval_sec")
            .and_then(Value::as_f64)
            .unwrap_or(self.ctx.interval_ms as f64 / 1000.0);
        let proposed_interval_ms = (interval_sec * 1000.0).round() as u64;

        let mut applied = Vec::new();
        let mut skipped = Vec::new();

        // Path rows are service-definition facts (argv of the unit); the
        // engine cannot rewrite its own launch definition, so they are
        // reported as skipped rather than silently dropped.
        if service.get("config_path").and_then(Value::as_str).is_some()
            && service["config_path"].as_str() != Some(self.ctx.config_path.as_str())
        {
            skipped.push(json!({
                "setting": "监控配置文件",
                "reason": "需要修改服务定义",
            }));
        }
        if service.get("db_path").and_then(Value::as_str).is_some()
            && service["db_path"].as_str() != Some(self.ctx.db_path.as_str())
        {
            skipped.push(json!({
                "setting": "状态数据库",
                "reason": "需要修改服务定义",
            }));
        }

        // Turning the service off: respond first, then stop through the
        // controller (the response must flush before this process dies).
        let stop_requested = !enabled;
        if stop_requested {
            applied.push("启用服务 → 关闭".to_string());
        }

        let interval_changed = rows
            .iter()
            .any(|r| r.get("setting").and_then(Value::as_str) == Some("引擎检查周期"));
        if interval_changed {
            write_service_interval(&self.ctx.config_path, proposed_interval_ms)?;
            applied.push(format!("引擎检查周期 → {}", fmt_secs(proposed_interval_ms)));
        }

        // The consequence the panel shows (服务重启提示): restart through
        // the platform controller when one supervises us; a foreground
        // process honestly reports "written, restart pending".
        let supervised = service_unit_state().is_some();
        let will_stop = stop_requested;
        let restart_planned = interval_changed && !will_stop;
        if !rows.is_empty() {
            std::thread::spawn(move || {
                // Let the IPC response flush and the panel render before
                // the service bounces.
                std::thread::sleep(std::time::Duration::from_millis(500));
                let controller = custos_platform::default_service_controller();
                let outcome = if will_stop {
                    controller.stop("custos")
                } else {
                    controller.restart("custos")
                };
                match outcome {
                    Ok(()) => {
                        tracing::info!(target: "custos::ipc", "service {} via controller", if will_stop { "stopped" } else { "restarted" })
                    }
                    Err(err) => {
                        tracing::warn!(target: "custos::ipc", error = %err, "controller {} failed", if will_stop { "stop" } else { "restart" })
                    }
                }
            });
        }

        let message = if stop_requested {
            "已应用 · 服务即将停止。".to_string()
        } else if restart_planned {
            if supervised {
                "已应用 · 服务重启中，稍后自动确认状态。".to_string()
            } else {
                "已写入 · 未检测到服务管理器，重启后生效。".to_string()
            }
        } else if !skipped.is_empty() && skipped.len() == rows.len() {
            "没有可应用的改动 · 所选项目需要修改服务定义。".to_string()
        } else {
            "当前没有改动".to_string()
        };

        Ok(json!({
            "applied": applied,
            "skipped": skipped,
            "message": message,
        }))
    }

    /// Notification truth for the notifications page. Tokens never leave
    /// the process: only presence flags cross the socket (预览不会显示
    /// 令牌, per the prototype footer).
    fn notify_get(&self) -> Value {
        let notification = &self.ctx.config.notification;
        let channels: Vec<Value> = notification
            .channels
            .iter()
            .map(|(name, cfg)| match cfg {
                ChannelConfig::LocalLog { enabled } => {
                    json!({"name": name, "kind": "local-log", "enabled": enabled})
                }
                ChannelConfig::Webhook(_) => json!({"name": name, "kind": "webhook"}),
                ChannelConfig::Smtp(_) => json!({"name": name, "kind": "smtp"}),
                ChannelConfig::Herald(h) => json!({
                    "name": name,
                    "kind": "herald",
                    "base_url": h.base_url,
                    "app": h.app,
                    "token_present": h.token.as_ref().is_some_and(|t| !t.expose().is_empty()),
                }),
                ChannelConfig::Telegram(t) => json!({
                    "name": name,
                    "kind": "telegram",
                    "token_present": !t.bot_token.expose().is_empty(),
                    "chat_id": t.chat_id,
                }),
            })
            .collect();
        let rules: Vec<Value> = notification
            .rules
            .iter()
            .map(|rule| {
                json!({
                    "id": rule.id,
                    "severity_min": rule.severity_min,
                    "resource": rule.resource.as_ref().map(|r| r.as_str()),
                    "channels": rule.channels,
                    "log": rule.log,
                })
            })
            .collect();
        json!({
            // 运行参数 badge semantics: the desktop panel reads the TOML
            // notification section; the LuCI override is an OpenWrt face
            // and shows up as UCI there, not here.
            "source": "TOML",
            "channels": channels,
            "rules": rules,
        })
    }
}

/// `5000 -> "5 秒"`, `2500 -> "2.5 秒"`: seconds as the prototype copy
/// writes them.
fn fmt_secs(ms: u64) -> String {
    if ms.is_multiple_of(1000) {
        format!("{} 秒", ms / 1000)
    } else {
        format!("{} 秒", ms as f64 / 1000.0)
    }
}

/// Persists `[service].interval_ms` into the config TOML: comment- and
/// layout-preserving edit (toml_edit), candidate re-validated by the real
/// config parser BEFORE the file is replaced, previous file kept as
/// `<config>.bak` so a botched apply has a rollback path.
fn write_service_interval(config_path: &str, interval_ms: u64) -> Result<(), String> {
    use toml_edit::{value, DocumentMut};

    let original =
        std::fs::read_to_string(config_path).map_err(|e| format!("读取配置失败: {e}"))?;
    let mut doc = original
        .parse::<DocumentMut>()
        .map_err(|e| format!("配置不是有效 TOML: {e}"))?;
    if !doc.contains_key("service") {
        doc["service"] = toml_edit::table();
    }
    let interval = i64::try_from(interval_ms).map_err(|_| "检查周期超出范围".to_string())?;
    doc["service"]["interval_ms"] = value(interval);
    let new_text = doc.to_string();

    // Reject at write time, never run on a config the engine cannot load.
    custos_config::load(&new_text).map_err(|e| format!("校验失败: {e}"))?;

    let path = std::path::Path::new(config_path);
    let backup = path.with_extension("toml.bak");
    std::fs::copy(path, &backup).map_err(|e| format!("备份失败: {e}"))?;
    let tmp = path.with_extension("toml.new");
    std::fs::write(&tmp, &new_text).map_err(|e| format!("写入失败: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("替换失败: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Removes a scratch file when the test ends.
    struct Scratch(std::path::PathBuf);
    impl Scratch {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("custos-cli-ipc-{name}-{}", std::process::id()));
            std::fs::remove_file(&path).ok();
            Self(path)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_file(&self.0).ok();
        }
    }

    /// A minimal valid config (same shape as examples/basic-process.toml)
    /// with a leading user comment that apply must preserve.
    const DEMO_CONFIG: &str = "# demo supervision config, comments must survive applies\nversion = 1\n\n[[resources]]\nid = \"worker\"\ntype = \"process\"\ndisplay_name = \"demo worker\"\n\n[resources.probe]\npid_file = \"/tmp/custos-demo-worker.pid\"\ninterval_ms = 1000\ntimeout_ms = 2000\n\n[resources.health_policy]\nfailure_threshold = 2\nsuccess_threshold = 2\n\n[[resources.recovery_policy.plans]]\nplan_id = \"restart\"\napplicable_faults = [\"process_exited\", \"probe_timeout\"]\nrisk = \"low\"\nidempotent = false\ntimeout_ms = 5000\nmax_attempts = 2\ncooldown_ms = 5000\n\n[resources.recovery_policy.plans.action]\nprogram = \"sh\"\nargs = [\"-c\", \"true\"]\n\n[resources.recovery_policy.plans.verification]\nstatus_is = \"healthy\"\n";

    /// Handler wired against real temp files: the demo config on disk (the
    /// apply chain probes its existence) and a real sqlite store.
    fn handler_with(config: &Scratch, db: &Scratch) -> EngineIpc {
        std::fs::write(config.path(), DEMO_CONFIG).expect("write demo config");
        let text = std::fs::read_to_string(config.path()).expect("read demo config");
        EngineIpc {
            ctx: IpcContext {
                config_path: config.path().display().to_string(),
                db_path: db.path().display().to_string(),
                interval_ms: 5_000,
                started_at: Instant::now(),
                started_at_unix_ms: 0,
                config: custos_config::load(&text).expect("demo config validates"),
                store: Arc::new(custos_store::Store::open(db.path()).expect("open store")),
            },
        }
    }

    fn service_params(json: Value) -> Value {
        json!({ "service": json })
    }

    #[test]
    fn fmt_secs_matches_prototype_copy() {
        assert_eq!(fmt_secs(5_000), "5 秒");
        assert_eq!(fmt_secs(1_000), "1 秒");
        assert_eq!(fmt_secs(2_500), "2.5 秒");
        assert_eq!(fmt_secs(1_500), "1.5 秒");
    }

    #[test]
    fn candidate_review_no_change_yields_empty_rows() {
        let config = Scratch::new("review-clean-cfg");
        let db = Scratch::new("review-clean-db");
        let ipc = handler_with(&config, &db);
        let (rows, valid, problem) = ipc
            .candidate_review(&service_params(json!({"interval_sec": 5.0})))
            .expect("review runs");
        assert!(rows.is_empty(), "no change must produce no rows");
        assert!(valid);
        assert_eq!(problem, None);
    }

    #[test]
    fn candidate_review_lists_changed_rows() {
        let config = Scratch::new("review-rows-cfg");
        let db = Scratch::new("review-rows-db");
        let ipc = handler_with(&config, &db);
        let (rows, valid, problem) = ipc
            .candidate_review(&service_params(json!({
                "enabled": false,
                "interval_sec": 30.0,
                "db_path": db.path().display().to_string(),
            })))
            .expect("review runs");
        assert!(valid);
        assert_eq!(problem, None);
        let pairs: Vec<(String, String, String)> = rows
            .iter()
            .map(|r| {
                (
                    r["setting"].as_str().unwrap().to_owned(),
                    r["current"].as_str().unwrap().to_owned(),
                    r["proposed"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("启用服务".into(), "开启".into(), "关闭".into()),
                ("引擎检查周期".into(), "5 秒".into(), "30 秒".into()),
            ]
        );
    }

    #[test]
    fn candidate_review_rejects_bad_input() {
        let config = Scratch::new("review-bad-cfg");
        let db = Scratch::new("review-bad-db");
        let ipc = handler_with(&config, &db);

        let (_, valid, problem) = ipc
            .candidate_review(&service_params(json!({"interval_sec": 0.0})))
            .expect("review runs");
        assert!(!valid);
        assert_eq!(problem.as_deref(), Some("检查周期和两个文件路径。"));

        let (_, valid, problem) = ipc
            .candidate_review(&service_params(json!({
                "config_path": "/nonexistent/custos-demo.toml",
            })))
            .expect("review runs");
        assert!(!valid);
        assert_eq!(
            problem.as_deref(),
            Some("监控配置文件不存在：/nonexistent/custos-demo.toml")
        );
    }

    #[test]
    fn write_service_interval_persists_and_preserves_comments() {
        let config = Scratch::new("apply-cfg");
        let db = Scratch::new("apply-db");
        let _ipc = handler_with(&config, &db); // writes DEMO_CONFIG to disk
        let original = std::fs::read_to_string(config.path()).unwrap();

        write_service_interval(config.path().to_str().unwrap(), 8_000).expect("apply interval");

        let updated = std::fs::read_to_string(config.path()).unwrap();
        assert!(
            updated.starts_with("# demo supervision config"),
            "user comment survived"
        );
        assert!(updated.contains("interval_ms = 8000"));
        // The written candidate re-validates through the real parser.
        let reloaded = custos_config::load(&updated).expect("written config loads");
        assert_eq!(reloaded.service_interval_ms, Some(8_000));
        // Backup keeps the pre-apply text for rollback.
        let backup = config.path().with_extension("toml.bak");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
        std::fs::remove_file(&backup).ok();
    }

    #[test]
    fn write_service_interval_refuses_invalid_values() {
        let config = Scratch::new("apply-zero-cfg");
        let db = Scratch::new("apply-zero-db");
        let _ipc = handler_with(&config, &db);
        let original = std::fs::read_to_string(config.path()).unwrap();

        let err = write_service_interval(config.path().to_str().unwrap(), 0)
            .expect_err("zero interval must be rejected by pre-write validation");
        assert!(err.contains("校验失败"), "got: {err}");
        // The file on disk is untouched: the candidate never replaced it.
        assert_eq!(std::fs::read_to_string(config.path()).unwrap(), original);
    }
}
