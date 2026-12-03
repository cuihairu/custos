//! Engine-side IPC surface (setux-002 deliverable 3): the method set the
//! settings panel and tray consume, served on the local socket from
//! `custos start`.
//!
//! Liveness IS the status: a panel's green "service running" badge means the socket
//! answered — there is no static state behind it. Configuration truth is
//! reported from the running process (argv) plus the validated config
//! snapshot; applies persist what the engine owns (`[service].interval_ms`
//! in the TOML, comment-preserving via toml_edit) and attempt a service
//! restart through the platform's init-system controller when one is
//! available, reporting the honest outcome either way.

use custos_config::{ChannelConfig, ValidatedConfig};
use custos_ipc::Handler;
use custos_model::{ResourceId, Severity};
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

/// Concrete fields of a resource edit candidate (setux-002 deliverable 5).
struct ResourceFields {
    id: String,
    display_name: Option<String>,
    depends_on: Option<String>,
    interval_ms: u64,
    timeout_ms: u64,
    cur_display_name: String,
    cur_depends_on: Option<String>,
    cur_interval_ms: u64,
    cur_timeout_ms: u64,
}

/// Notification candidate from the notifications page (setux-002
/// deliverable 6): the canonical panel-model section — one catch-all rule
/// plus the channels the prototype form drives. Applying it REPLACES the
/// whole `[notification]` section (the prototype's "the panel replaces
/// the whole TOML notification section" semantics, stated verbatim in the review).
struct NotificationFields {
    severity_min: Severity,
    local_log: bool,
    /// `(bot_token, chat_id)` — both required, per the prototype's pair
    /// copy; `None` = the telegram channel is not part of this candidate.
    telegram: Option<(String, String)>,
    /// `(base_url, app, optional token)`.
    herald: Option<(String, String, Option<String>)>,
}

/// Baseline the candidate is diffed against, read from the config file on
/// disk (same rationale as resource candidates: applies land in the file
/// and take effect on restart, so the file is the source of truth).
struct NotificationCurrent {
    severity_min: Severity,
    local_log: bool,
    telegram_present: bool,
    herald_present: bool,
    rules_count: usize,
}

/// The channel secrets and pair halves currently stored on disk. The form
/// shows tokens as presence flags only, so a candidate with an empty token
/// means keep the stored one; this snapshot is also what changed-detection
/// compares exact values against.
struct NotificationStored {
    /// `(bot_token, chat_id)`.
    telegram: Option<(String, String)>,
    /// `(base_url, app, optional token)`.
    herald: Option<(String, String, Option<String>)>,
}

impl Handler for EngineIpc {
    fn handle(&self, method: &str, params: &Value) -> Result<Value, String> {
        match method {
            "status" => Ok(self.status()),
            "resources.list" => self.resources(),
            "settings.get" => Ok(self.settings_get()),
            "settings.diff" => self.settings_diff(params),
            "settings.apply" => self.settings_apply(params),
            "resources.diff" => self.settings_diff(params),
            "resources.apply" => self.resources_apply(params),
            "notifications.diff" => self.settings_diff(params),
            "notifications.apply" => self.notifications_apply(params),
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
        // Who depends on whom, for the resources page's downstream sentence
        // ("X is a prerequisite of Y").
        let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for r in &self.ctx.config.resources {
            for d in &r.dependencies {
                dependents
                    .entry(d.target_resource_id.as_str())
                    .or_default()
                    .push(r.display_name.as_str());
            }
        }
        // Whether the dependency edge is editable through the shorthand
        // `depends_on` (single upstream, no full `[[resources.dependencies]]`
        // table, ≤1 edge). The page disables the select otherwise.
        let config_text = std::fs::read_to_string(&self.ctx.config_path).ok();
        let resources: Vec<Value> = self
            .ctx
            .config
            .resources
            .iter()
            .map(|r| {
                // Waiting on a dependency: an upstream is failing, so this
                // resource is not judged on its own probe (the engine skips
                // gated checks).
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
                    // Raw edge id for the editor's select value (the page
                    // shows display names but the engine keys by id).
                    "depends_id": r.dependencies.first().map(|d| d.target_resource_id.as_str()),
                    "dependents": dependents.get(r.id.as_str()).cloned().unwrap_or_default(),
                    "probe": {
                        "interval_ms": r.config.get("interval_ms").and_then(Value::as_u64).unwrap_or(10_000),
                        "timeout_ms": r.config.get("timeout_ms").and_then(Value::as_u64).unwrap_or(3_000),
                    },
                    "dep_editable": config_text
                        .as_deref()
                        .map(|text| dependency_editable(text, r.id.as_str()))
                        .unwrap_or(false),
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
                // Runtime-parameter source: UCI on OpenWrt (the init script passes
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

    /// Validates a candidate and returns the review rows (setting/current/proposed)
    /// for the apply-review page. Both sections are optional: `service`
    /// drives the service page flow, `resource` the resources page flow.
    /// Pure beyond the config file existence probe, so it is safe to call
    /// repeatedly.
    fn candidate_review(
        &self,
        params: &Value,
    ) -> Result<(Vec<Value>, bool, Option<String>), String> {
        let mut rows = Vec::new();
        let mut problem: Option<String> = None;

        if let Some(service) = params.get("service").filter(|v| v.is_object()) {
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
            problem = if interval_sec <= 0.0
                || config_path.trim().is_empty()
                || db_path.trim().is_empty()
            {
                Some("检查周期和两个文件路径。".to_string())
            } else if !std::path::Path::new(config_path).is_file() {
                Some(format!("监控配置文件不存在：{config_path}"))
            } else {
                None
            };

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
        }

        if let Some(section) = params.get("resource").filter(|v| v.is_object()) {
            let fields = self.resource_fields(section)?;
            let (resource_rows, resource_problem) = self.resource_review_rows(&fields);
            if problem.is_none() {
                problem = resource_problem;
            }
            rows.extend(resource_rows);
        }

        if let Some(section) = params.get("notification").filter(|v| v.is_object()) {
            // Field-level problems (bad severity name, half a channel pair)
            // become preflight problems instead of failing the diff call —
            // same treatment as the resource page's invalid-input path.
            match self.notification_fields(section) {
                Ok((fields, current, stored)) => {
                    let (notification_rows, notification_problem) =
                        notification_review_rows(&fields, &current, &stored);
                    if problem.is_none() {
                        problem = notification_problem;
                    }
                    rows.extend(notification_rows);
                }
                Err(message) => {
                    if problem.is_none() {
                        problem = Some(message);
                    }
                }
            }
        }

        Ok((rows, problem.is_none(), problem))
    }

    /// Parses the `notification` section of a diff/apply candidate into the
    /// canonical panel-model fields, plus the on-disk baseline it diffs
    /// against and the stored channel values keeps compare against.
    /// Validation problems come back as Err here; the diff hook turns them
    /// into preflight problems and apply refuses with the same message, so
    /// the page shows them in the preflight card either way.
    fn notification_fields(
        &self,
        section: &Value,
    ) -> Result<(NotificationFields, NotificationCurrent, NotificationStored), String> {
        let config = self.fresh_config()?;
        let current = notification_current(&config);
        let stored = NotificationStored {
            telegram: config
                .notification
                .channel("telegram")
                .and_then(|c| match c {
                    ChannelConfig::Telegram(t) => {
                        Some((t.bot_token.expose().to_owned(), t.chat_id.clone()))
                    }
                    _ => None,
                }),
            herald: config.notification.channel("herald").and_then(|c| match c {
                ChannelConfig::Herald(h) => Some((
                    h.base_url.clone(),
                    h.app.clone(),
                    h.token.as_ref().map(|t| t.expose().to_owned()),
                )),
                _ => None,
            }),
        };

        let severity_min = match section.get("severity_min").and_then(Value::as_str) {
            Some(name) => {
                Severity::from_wire(name).ok_or_else(|| "最低通知级别无效。".to_string())?
            }
            None => current.severity_min,
        };
        let local_log = section
            .get("local_log")
            .and_then(Value::as_bool)
            .unwrap_or(current.local_log);

        // Telegram: absent object or both fields empty = not configuring;
        // a filled token without a chat is the prototype's pair-check
        // failure; an empty token keeps the stored one (the form shows
        // presence flags only and can never re-display the token).
        let telegram = match section.get("telegram").filter(|v| v.is_object()) {
            None => None,
            Some(t) => {
                let token = t.get("token").and_then(Value::as_str).unwrap_or("");
                let chat = t.get("chat_id").and_then(Value::as_str).unwrap_or("");
                if token.is_empty() && chat.is_empty() {
                    None
                } else if (token.is_empty() && stored.telegram.is_none())
                    || (!token.is_empty() && chat.is_empty())
                {
                    // Nothing stored to keep, or a new token without a chat:
                    // the prototype's pair caption either way.
                    return Err("同时填写机器人令牌和接收会话 ID。".to_string());
                } else {
                    let kept_token = match (&stored.telegram, token.is_empty()) {
                        (Some((stored_token, _)), true) => stored_token.clone(),
                        _ => token.to_owned(),
                    };
                    Some((kept_token, chat.to_owned()))
                }
            }
        };

        // Herald keeps stored halves the same way: a cleared url or app
        // field means keep that half when a channel is already configured,
        // and an empty token keeps the stored one. Both halves empty = not
        // configuring.
        let herald = match section.get("herald").filter(|v| v.is_object()) {
            None => None,
            Some(h) => {
                let url = h.get("base_url").and_then(Value::as_str).unwrap_or("");
                let app = h.get("app").and_then(Value::as_str).unwrap_or("");
                let token = h.get("token").and_then(Value::as_str).unwrap_or("");
                if url.is_empty() && app.is_empty() {
                    None
                } else {
                    let halves = stored.herald.as_ref().map(|(stored_url, stored_app, _)| {
                        (stored_url.clone(), stored_app.clone())
                    });
                    let (url, app) = match halves {
                        Some((stored_url, stored_app)) => (
                            if url.is_empty() {
                                stored_url
                            } else {
                                url.to_owned()
                            },
                            if app.is_empty() {
                                stored_app
                            } else {
                                app.to_owned()
                            },
                        ),
                        None if url.is_empty() || app.is_empty() => {
                            return Err("填写 Herald 服务地址和应用 ID。".to_string());
                        }
                        None => (url.to_owned(), app.to_owned()),
                    };
                    let token = if token.is_empty() {
                        stored.herald.as_ref().and_then(|(_, _, t)| t.clone())
                    } else {
                        Some(token.to_owned())
                    };
                    Some((url, app, token))
                }
            }
        };

        Ok((
            NotificationFields {
                severity_min,
                local_log,
                telegram,
                herald,
            },
            current,
            stored,
        ))
    }

    /// Re-reads the config file from disk. Settings edits land in the file
    /// and take effect on restart, so for candidate diff/apply the file —
    /// not the boot-time snapshot — is the baseline (two applies in one
    /// engine lifetime must see each other's writes). The RUNNING resources
    /// table stays on the boot snapshot by design.
    fn fresh_config(&self) -> Result<ValidatedConfig, String> {
        let text = std::fs::read_to_string(&self.ctx.config_path)
            .map_err(|e| format!("读取配置失败: {e}"))?;
        custos_config::load(&text).map_err(|e| format!("校验失败: {e}"))
    }

    /// Parses the `resource` section of a diff/apply candidate into concrete
    /// fields. The id must reference an EXISTING resource: panel v1 edits
    /// existing blocks (creation stays a TOML-file edit, reported honestly).
    fn resource_fields(&self, section: &Value) -> Result<ResourceFields, String> {
        let id = section
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing resource.id".to_string())?;
        let config = self.fresh_config()?;
        let current = config
            .resource(&ResourceId::new(id))
            .ok_or_else(|| format!("资源不存在：{id}"))?;
        let cur_interval = current
            .config
            .get("interval_ms")
            .and_then(Value::as_u64)
            .unwrap_or(10_000);
        let cur_timeout = current
            .config
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(3_000);
        let interval_sec = section
            .get("interval_sec")
            .and_then(Value::as_f64)
            .unwrap_or(cur_interval as f64 / 1000.0);
        let timeout_sec = section
            .get("timeout_sec")
            .and_then(Value::as_f64)
            .unwrap_or(cur_timeout as f64 / 1000.0);
        Ok(ResourceFields {
            id: id.to_owned(),
            display_name: section
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::to_owned),
            depends_on: section
                .get("depends_on")
                .and_then(Value::as_str)
                .map(str::to_owned),
            interval_ms: (interval_sec * 1000.0).round() as u64,
            timeout_ms: (timeout_sec * 1000.0).round() as u64,
            cur_display_name: current.display_name.clone(),
            cur_depends_on: current.dependencies.first().map(|d| {
                config
                    .resource(&d.target_resource_id)
                    .map(|t| t.id.as_str().to_owned())
                    .unwrap_or_else(|| d.target_resource_id.as_str().to_owned())
            }),
            cur_interval_ms: cur_interval,
            cur_timeout_ms: cur_timeout,
        })
    }

    /// Review rows for one resource candidate plus the preflight verdict.
    /// The validation copy reuses the prototype's resources-flow string.
    fn resource_review_rows(&self, f: &ResourceFields) -> (Vec<Value>, Option<String>) {
        // Dependency existence/display resolve against the file on disk (the
        // baseline an apply writes to, including out-of-band TOML edits).
        let config = match self.fresh_config() {
            Ok(config) => config,
            Err(err) => return (Vec::new(), Some(err)),
        };
        let invalid = "检查资源 ID、探测间隔、超时与自身依赖。";
        let problem = if f.display_name.as_ref().is_some_and(|n| n.trim().is_empty())
            || f.interval_ms == 0
            || f.timeout_ms == 0
        {
            Some(invalid.to_string())
        } else if let Some(dep) = f.depends_on.as_deref() {
            if dep == f.id {
                Some(invalid.to_string())
            } else if dep != "无" && config.resource(&ResourceId::new(dep)).is_none() {
                Some(format!("依赖资源不存在：{dep}"))
            } else {
                None
            }
        } else {
            None
        };

        // An absent display_name means "field not submitted": unchanged,
        // never an edit to the empty string.
        let mut rows = Vec::new();
        if f.display_name
            .as_deref()
            .is_some_and(|n| n != f.cur_display_name)
        {
            rows.push(json!({
                "setting": "显示名称",
                "current": f.cur_display_name,
                "proposed": f.display_name.clone().unwrap_or_default(),
            }));
        }
        if f.interval_ms != f.cur_interval_ms {
            rows.push(json!({
                "setting": "资源探测间隔",
                "current": fmt_secs(f.cur_interval_ms),
                "proposed": fmt_secs(f.interval_ms),
            }));
        }
        if f.timeout_ms != f.cur_timeout_ms {
            rows.push(json!({
                "setting": "探测超时",
                "current": fmt_secs(f.cur_timeout_ms),
                "proposed": fmt_secs(f.timeout_ms),
            }));
        }
        if let Some(dep) = f.depends_on.clone() {
            let cur_display = f
                .cur_depends_on
                .as_ref()
                .map(|id| dep_display(&config, id))
                .unwrap_or_else(|| "无".to_owned());
            let proposed_display = if dep == "无" {
                "无".to_owned()
            } else {
                dep_display(&config, &dep)
            };
            if proposed_display != cur_display {
                rows.push(json!({
                    "setting": "依赖资源",
                    "current": cur_display,
                    "proposed": proposed_display,
                }));
            }
        }
        (rows, problem)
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
        let mut applied = Vec::new();
        let mut skipped = Vec::new();

        // Service section (optional: the resources page applies without it).
        let service = params.get("service").filter(|v| v.is_object());
        let enabled = service
            .and_then(|s| s.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let interval_sec = service
            .and_then(|s| s.get("interval_sec"))
            .and_then(Value::as_f64)
            .unwrap_or(self.ctx.interval_ms as f64 / 1000.0);
        let proposed_interval_ms = (interval_sec * 1000.0).round() as u64;

        // Path rows are service-definition facts (argv of the unit); the
        // engine cannot rewrite its own launch definition, so they are
        // reported as skipped rather than silently dropped.
        if let Some(service) = service {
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
        }

        // Turning the service off: respond first, then stop through the
        // controller (the response must flush before this process dies).
        let stop_requested = !enabled;
        if stop_requested && service.is_some() {
            applied.push("启用服务 → 关闭".to_string());
        }

        let interval_changed = rows
            .iter()
            .any(|r| r.get("setting").and_then(Value::as_str) == Some("引擎检查周期"));
        if interval_changed {
            write_service_interval(&self.ctx.config_path, proposed_interval_ms)?;
            applied.push(format!("引擎检查周期 → {}", fmt_secs(proposed_interval_ms)));
        }

        // Resource section: name, probe cadence and the single dependency
        // edge are the engine-writable fields (surgical toml_edit of the
        // matching [[resources]] block); everything else stays a TOML edit.
        if let Some(section) = params.get("resource").filter(|v| v.is_object()) {
            let fields = self.resource_fields(section)?;
            self.write_resource_fields(&fields, &mut applied, &mut skipped)?;
        }

        // Notification section: the canonical panel-model section replaces
        // the whole [notification] table (prototype semantics, stated in
        // the review's notification-rules row).
        if let Some(section) = params.get("notification").filter(|v| v.is_object()) {
            self.write_notification_section(section, &mut applied)?;
        }

        // The consequence the panel shows (a service restart): restart through
        // the platform controller when one supervises us; a foreground
        // process honestly reports "written, restart pending".
        let supervised = service_unit_state().is_some();
        let will_stop = stop_requested && service.is_some();
        let restart_planned = !applied.is_empty() && !will_stop;
        if will_stop || restart_planned {
            let stop = will_stop;
            std::thread::spawn(move || {
                // Let the IPC response flush and the panel render before
                // the service bounces.
                std::thread::sleep(std::time::Duration::from_millis(500));
                let controller = custos_platform::default_service_controller();
                let outcome = if stop {
                    controller.stop("custos")
                } else {
                    controller.restart("custos")
                };
                match outcome {
                    Ok(()) => {
                        tracing::info!(target: "custos::ipc", "service {} via controller", if stop { "stopped" } else { "restarted" })
                    }
                    Err(err) => {
                        tracing::warn!(target: "custos::ipc", error = %err, "controller {} failed", if stop { "stop" } else { "restart" })
                    }
                }
            });
        }

        let message = if will_stop {
            "已应用 · 服务即将停止。".to_string()
        } else if restart_planned {
            if supervised {
                "已应用 · 服务重启中，稍后自动确认状态。".to_string()
            } else {
                "已写入 · 未检测到服务管理器，重启后生效。".to_string()
            }
        } else if !skipped.is_empty() && applied.is_empty() {
            // Every row skipped: name the escape hatch each kind needs.
            let service_only = skipped
                .iter()
                .all(|s| s["reason"].as_str() == Some("需要修改服务定义"));
            if service_only {
                "没有可应用的改动 · 所选项目需要修改服务定义。".to_string()
            } else {
                "没有可应用的改动 · 所选项目需直接编辑 TOML。".to_string()
            }
        } else {
            "当前没有改动".to_string()
        };

        Ok(json!({
            "applied": applied,
            "skipped": skipped,
            "message": message,
        }))
    }

    /// Resource-only apply (the resources page footer): identical chain,
    /// restricted to the resource section so a stray service section can
    /// not ride along on this method.
    fn resources_apply(&self, params: &Value) -> Result<Value, String> {
        if params.get("resource").filter(|v| v.is_object()).is_none() {
            return Err("missing params.resource".to_string());
        }
        let resource_only = json!({ "resource": params["resource"].clone() });
        self.settings_apply(&resource_only)
    }

    /// Notification-only apply (the notifications page footer): identical
    /// chain, restricted to the notification section.
    fn notifications_apply(&self, params: &Value) -> Result<Value, String> {
        if params
            .get("notification")
            .filter(|v| v.is_object())
            .is_none()
        {
            return Err("missing params.notification".to_string());
        }
        let notification_only = json!({ "notification": params["notification"].clone() });
        self.settings_apply(&notification_only)
    }

    /// Persists the canonical panel-model `[notification]` section: one
    /// catch-all rule at the chosen severity plus the channels the form
    /// configured. The previous section survives in the `.toml.bak`
    /// backup; tokens land in the config file like any hand-edited channel.
    fn write_notification_section(
        &self,
        section: &Value,
        applied: &mut Vec<String>,
    ) -> Result<(), String> {
        use toml_edit::{value, Array, Item, Table};

        let (fields, current, stored) = self.notification_fields(section)?;
        // Exact-value compares against the stored channels: a kept token
        // (the form can not re-display it) compares equal, a chat-id edit
        // or a re-entered token counts as an update even though the
        // presence flags match.
        let telegram_changed = fields.telegram != stored.telegram;
        let herald_changed = fields.herald != stored.herald;
        if fields.severity_min == current.severity_min
            && fields.local_log == current.local_log
            && !telegram_changed
            && !herald_changed
        {
            return Ok(());
        }

        let mut channel_names = Array::new();
        if fields.local_log {
            channel_names.push("local-log");
        }
        if fields.telegram.is_some() {
            channel_names.push("telegram");
        }
        if fields.herald.is_some() {
            channel_names.push("herald");
        }

        apply_config_edit(&self.ctx.config_path, |doc| {
            doc.remove("notification");
            doc["notification"] = toml_edit::table();
            let mut rule = Table::new();
            rule["id"] = value("panel");
            rule["severity_min"] = value(fields.severity_min.as_str());
            rule["channels"] = value(channel_names.clone());
            rule["log"] = value(fields.local_log);
            let mut rules = toml_edit::ArrayOfTables::new();
            rules.push(rule);
            doc["notification"]["rules"] = Item::ArrayOfTables(rules);
            doc["notification"]["channels"] = toml_edit::table();
            if fields.local_log {
                doc["notification"]["channels"]["local-log"] = toml_edit::table();
                doc["notification"]["channels"]["local-log"]["type"] = value("local-log");
                doc["notification"]["channels"]["local-log"]["enabled"] = value(true);
            }
            if let Some((token, chat)) = &fields.telegram {
                doc["notification"]["channels"]["telegram"] = toml_edit::table();
                doc["notification"]["channels"]["telegram"]["type"] = value("telegram");
                doc["notification"]["channels"]["telegram"]["bot_token"] = value(token);
                doc["notification"]["channels"]["telegram"]["chat_id"] = value(chat);
            }
            if let Some((url, app, token)) = &fields.herald {
                doc["notification"]["channels"]["herald"] = toml_edit::table();
                doc["notification"]["channels"]["herald"]["type"] = value("herald");
                doc["notification"]["channels"]["herald"]["base_url"] = value(url);
                doc["notification"]["channels"]["herald"]["app"] = value(app);
                if let Some(token) = token {
                    doc["notification"]["channels"]["herald"]["token"] = value(token);
                }
            }
            Ok(())
        })?;

        if fields.severity_min != current.severity_min {
            applied.push(format!(
                "最低通知级别 → {}",
                severity_label(fields.severity_min.as_str())
            ));
        }
        if fields.local_log != current.local_log {
            applied.push(format!(
                "本地日志 → {}",
                if fields.local_log { "开启" } else { "关闭" }
            ));
        }
        if telegram_changed {
            applied.push(format!(
                "Telegram → {}",
                match (&fields.telegram, &stored.telegram) {
                    (Some(_), None) => "已配置",
                    (None, _) => "未配置",
                    (Some(_), Some(_)) => "已更新",
                }
            ));
        }
        if herald_changed {
            applied.push(format!(
                "Herald → {}",
                match (&fields.herald, &stored.herald) {
                    (Some(_), None) => "已配置",
                    (None, _) => "未配置",
                    (Some(_), Some(_)) => "已更新",
                }
            ));
        }
        applied.push(format!(
            "通知规则 → 面板覆盖（1 条规则，{} 个渠道）",
            channel_names.iter().count()
        ));
        Ok(())
    }

    /// Persists a resource candidate into the matching `[[resources]]`
    /// block. Only changed fields are written; the dependency edge goes
    /// through the `depends_on` shorthand, and the full
    /// `[[resources.dependencies]]` form is reported as skipped rather
    /// than silently rewritten.
    fn write_resource_fields(
        &self,
        f: &ResourceFields,
        applied: &mut Vec<String>,
        skipped: &mut Vec<Value>,
    ) -> Result<(), String> {
        // An absent display_name means "field not submitted": unchanged.
        let name_changed = f
            .display_name
            .as_deref()
            .is_some_and(|n| n != f.cur_display_name);
        let interval_changed = f.interval_ms != f.cur_interval_ms;
        let timeout_changed = f.timeout_ms != f.cur_timeout_ms;

        // Dependency edge: only when the candidate carries one AND the
        // current shape is engine-writable.
        let mut dep_changed = false;
        if let Some(dep) = f.depends_on.clone() {
            let config_text = std::fs::read_to_string(&self.ctx.config_path)
                .map_err(|e| format!("读取配置失败: {e}"))?;
            if !dependency_editable(&config_text, &f.id) {
                skipped.push(json!({
                    "setting": "依赖资源",
                    "reason": "需在 TOML 中编辑（dependencies 表格式或多项依赖）",
                }));
            } else if dep != f.cur_depends_on.as_deref().unwrap_or("无") {
                dep_changed = true;
            }
        }

        if !name_changed && !interval_changed && !timeout_changed && !dep_changed {
            return Ok(());
        }

        apply_config_edit(&self.ctx.config_path, |doc| {
            let items = doc
                .get_mut("resources")
                .and_then(|v| v.as_array_of_tables_mut())
                .ok_or_else(|| "配置无 [[resources]] 表".to_string())?;
            let item = items
                .iter_mut()
                .find(|t| t.get("id").and_then(|v| v.as_str()) == Some(f.id.as_str()))
                .ok_or_else(|| format!("资源不存在：{}", f.id))?;
            use toml_edit::{value, Array};
            if name_changed {
                item["display_name"] = value(f.display_name.clone().unwrap_or_default());
            }
            if interval_changed || timeout_changed {
                if item.get("probe").is_none() {
                    item["probe"] = toml_edit::table();
                }
                if interval_changed {
                    let ms =
                        i64::try_from(f.interval_ms).map_err(|_| "探测间隔超出范围".to_string())?;
                    item["probe"]["interval_ms"] = value(ms);
                }
                if timeout_changed {
                    let ms =
                        i64::try_from(f.timeout_ms).map_err(|_| "探测超时超出范围".to_string())?;
                    item["probe"]["timeout_ms"] = value(ms);
                }
            }
            if dep_changed {
                let dep = f.depends_on.clone().unwrap_or_default();
                if dep == "无" {
                    item.remove("depends_on");
                } else {
                    let mut arr = Array::new();
                    arr.push(dep);
                    item["depends_on"] = value(arr);
                }
            }
            Ok(())
        })?;

        // Applied-line labels match the review rows exactly (one resource
        // per apply in panel v1, so no per-resource suffix is needed).
        if name_changed {
            applied.push(format!(
                "显示名称 → {}",
                f.display_name.clone().unwrap_or_default()
            ));
        }
        if interval_changed {
            applied.push(format!("资源探测间隔 → {}", fmt_secs(f.interval_ms)));
        }
        if timeout_changed {
            applied.push(format!("探测超时 → {}", fmt_secs(f.timeout_ms)));
        }
        if dep_changed {
            let dep = f.depends_on.clone().unwrap_or_default();
            let dep_label = if dep == "无" {
                "无".to_owned()
            } else {
                dep_display(&self.fresh_config()?, &dep)
            };
            applied.push(format!("依赖资源 → {dep_label}"));
        }
        Ok(())
    }

    /// Notification truth for the notifications page. Tokens never leave
    /// the process: only presence flags cross the socket (the preview
    /// never shows tokens, per the prototype footer).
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
        // The prototype form's current values: chat ids and URLs are not
        // credentials and pre-fill the form; tokens come back as presence
        // flags only (the preview never shows tokens, per the prototype footer).
        let current = notification_current(&self.ctx.config);
        json!({
            // Runtime-parameter badge semantics: the desktop panel reads the TOML
            // notification section; the LuCI override is an OpenWrt face
            // and shows up as UCI there, not here.
            "source": "TOML",
            "channels": channels,
            "rules": rules,
            "form": {
                "severity_min": current.severity_min.as_str(),
                "local_log": current.local_log,
                "telegram": current.telegram_present.then(|| json!({
                    "chat_id": notification
                        .channel("telegram")
                        .and_then(|c| match c {
                            ChannelConfig::Telegram(t) => Some(t.chat_id.clone()),
                            _ => None,
                        })
                        .unwrap_or_default(),
                    "token_present": true,
                })),
                "herald": current.herald_present.then(|| json!({
                    "base_url": notification
                        .channel("herald")
                        .and_then(|c| match c {
                            ChannelConfig::Herald(h) => Some(h.base_url.clone()),
                            _ => None,
                        })
                        .unwrap_or_default(),
                    "app": notification
                        .channel("herald")
                        .and_then(|c| match c {
                            ChannelConfig::Herald(h) => Some(h.app.clone()),
                            _ => None,
                        })
                        .unwrap_or_else(|| "custos".to_owned()),
                    "token_present": notification
                        .channel("herald")
                        .is_some_and(|c| matches!(c, ChannelConfig::Herald(h) if h.token.is_some())),
                })),
            },
            "rules_count": current.rules_count,
        })
    }
}

/// `5000 -> "5 s"`, `2500 -> "2.5 s"`: seconds as the prototype copy
/// writes them (the shipped strings carry the Chinese unit glyph).
fn fmt_secs(ms: u64) -> String {
    if ms.is_multiple_of(1000) {
        format!("{} 秒", ms / 1000)
    } else {
        format!("{} 秒", ms as f64 / 1000.0)
    }
}

/// A dependency rendered the way the resources page names resources:
/// display name, falling back to the id.
fn dep_display(config: &ValidatedConfig, id: &str) -> String {
    config
        .resource(&ResourceId::new(id))
        .map(|t| t.display_name.clone())
        .unwrap_or_else(|| id.to_owned())
}

/// Baseline notification facts from the validated config: the catch-all
/// rule's severity (the page's minimum-severity selector), whether a
/// local-log channel
/// is enabled, and which of the prototype-form channels exist.
fn notification_current(config: &ValidatedConfig) -> NotificationCurrent {
    let notification = &config.notification;
    let severity_min = notification
        .rules
        .iter()
        .find(|rule| rule.event.is_none() && rule.resource.is_none())
        .map(|rule| rule.severity_min)
        .unwrap_or(Severity::Info);
    let local_log = notification
        .channel("local-log")
        .is_some_and(|channel| matches!(channel, ChannelConfig::LocalLog { enabled: true }));
    NotificationCurrent {
        severity_min,
        local_log,
        telegram_present: notification.channel("telegram").is_some(),
        herald_present: notification.channel("herald").is_some(),
        rules_count: notification.rules.len(),
    }
}

/// Severity wire name → the notifications-page select label (prototype
/// copy, same order as the prototype's options).
fn severity_label(name: &str) -> &'static str {
    match name {
        "critical" => "仅严重",
        "warning" => "警告及以上",
        _ => "信息及以上",
    }
}

/// Review rows for one notification candidate plus the preflight verdict.
/// Copy follows the prototype's notifications page (pair checks reuse its
/// field captions verbatim); tokens never appear in any row — presence
/// only (configured/not configured), and a same-presence value change
/// shows as updated.
fn notification_review_rows(
    fields: &NotificationFields,
    current: &NotificationCurrent,
    stored: &NotificationStored,
) -> (Vec<Value>, Option<String>) {
    let mut problem: Option<String> = None;
    if fields.telegram.is_none() && fields.herald.is_none() && !fields.local_log {
        // Prototype caption ("enable at least one valid channel…") —
        // none enabled is a no-op apply.
        problem = Some("至少启用一个有效通知渠道。".to_string());
    }

    let mut rows = Vec::new();
    if fields.severity_min != current.severity_min {
        rows.push(json!({
            "setting": "最低通知级别",
            "current": severity_label(current.severity_min.as_str()),
            "proposed": severity_label(fields.severity_min.as_str()),
        }));
    }
    if fields.local_log != current.local_log {
        rows.push(json!({
            "setting": "本地日志",
            "current": if current.local_log { "开启" } else { "关闭" },
            "proposed": if fields.local_log { "开启" } else { "关闭" },
        }));
    }
    if fields.telegram.is_some() != current.telegram_present {
        rows.push(json!({
            "setting": "Telegram",
            "current": if current.telegram_present { "已配置" } else { "未配置" },
            "proposed": if fields.telegram.is_some() { "已配置" } else { "未配置" },
        }));
    } else if fields.telegram.is_some() && fields.telegram != stored.telegram {
        // Same presence, different pair: a chat-id edit or a re-entered
        // token. The token itself still never shows.
        rows.push(json!({
            "setting": "Telegram",
            "current": "已配置",
            "proposed": "已更新",
        }));
    }
    if fields.herald.is_some() != current.herald_present {
        rows.push(json!({
            "setting": "Herald",
            "current": if current.herald_present { "已配置" } else { "未配置" },
            "proposed": if fields.herald.is_some() { "已配置" } else { "未配置" },
        }));
    } else if fields.herald.is_some() && fields.herald != stored.herald {
        rows.push(json!({
            "setting": "Herald",
            "current": "已配置",
            "proposed": "已更新",
        }));
    }
    // The panel section REPLACES the whole [notification] table (prototype
    // semantics); say so whenever any row is pending so the review shows
    // what happens to existing rules.
    if !rows.is_empty() {
        rows.push(json!({
            "setting": "通知规则",
            "current": format!("{} 条规则", current.rules_count),
            "proposed": "面板覆盖（1 条规则）",
        }));
    }
    (rows, problem)
}

/// Persists `[service].interval_ms` into the config TOML via the shared
/// edit-validate-backup-replace chain.
fn write_service_interval(config_path: &str, interval_ms: u64) -> Result<(), String> {
    use toml_edit::value;

    apply_config_edit(config_path, |doc| {
        if !doc.contains_key("service") {
            doc["service"] = toml_edit::table();
        }
        let interval = i64::try_from(interval_ms).map_err(|_| "检查周期超出范围".to_string())?;
        doc["service"]["interval_ms"] = value(interval);
        Ok(())
    })
}

/// Shared settings-write chain: comment- and layout-preserving edit
/// (toml_edit), candidate re-validated by the real config parser BEFORE
/// the file is replaced, previous file kept as `<config>.bak` so a botched
/// apply has a rollback path.
fn apply_config_edit(
    config_path: &str,
    edit: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<(), String>,
) -> Result<(), String> {
    let original =
        std::fs::read_to_string(config_path).map_err(|e| format!("读取配置失败: {e}"))?;
    let mut doc = original
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| format!("配置不是有效 TOML: {e}"))?;
    edit(&mut doc)?;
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

/// Whether the dependency edge of this `[[resources]]` block is
/// engine-writable: only the `depends_on` shorthand with at most one
/// entry qualifies. The full `[[resources.dependencies]]` form carries
/// requirement/group/condition that the panel does not model, so it is
/// reported as needing a TOML edit instead of being silently rewritten.
fn dependency_editable(config_text: &str, id: &str) -> bool {
    let doc = match config_text.parse::<toml_edit::DocumentMut>() {
        Ok(doc) => doc,
        Err(_) => return false,
    };
    let items = match doc.get("resources").and_then(|v| v.as_array_of_tables()) {
        Some(items) => items,
        None => return false,
    };
    let item = match items
        .iter()
        .find(|t| t.get("id").and_then(|v| v.as_str()) == Some(id))
    {
        Some(item) => item,
        None => return false,
    };
    if item.get("dependencies").is_some() {
        return false;
    }
    match item.get("depends_on") {
        None => true,
        Some(dep) => dep.as_array().is_some_and(|a| a.iter().count() <= 1),
    }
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
    /// with a leading user comment that apply must preserve. Two resources
    /// so dependency-edge tests have a target to point at.
    const DEMO_CONFIG: &str = "# demo supervision config, comments must survive applies\nversion = 1\n\n[[resources]]\nid = \"worker\"\ntype = \"process\"\ndisplay_name = \"demo worker\"\n\n[resources.probe]\npid_file = \"/tmp/custos-demo-worker.pid\"\ninterval_ms = 1000\ntimeout_ms = 2000\n\n[resources.health_policy]\nfailure_threshold = 2\nsuccess_threshold = 2\n\n[[resources.recovery_policy.plans]]\nplan_id = \"restart\"\napplicable_faults = [\"process_exited\", \"probe_timeout\"]\nrisk = \"low\"\nidempotent = false\ntimeout_ms = 5000\nmax_attempts = 2\ncooldown_ms = 5000\n\n[resources.recovery_policy.plans.action]\nprogram = \"sh\"\nargs = [\"-c\", \"true\"]\n\n[resources.recovery_policy.plans.verification]\nstatus_is = \"healthy\"\n\n[[resources]]\nid = \"upstream\"\ntype = \"process\"\ndisplay_name = \"上游服务\"\n\n[resources.probe]\npid_file = \"/tmp/custos-demo-upstream.pid\"\ninterval_ms = 10000\ntimeout_ms = 3000\n\n[resources.health_policy]\nfailure_threshold = 2\nsuccess_threshold = 2\n";

    /// DEMO_CONFIG variant where `worker` carries the `depends_on`
    /// shorthand pointing at `upstream`.
    fn demo_config_with_dep() -> String {
        DEMO_CONFIG.replace(
            "display_name = \"demo worker\"\n",
            "display_name = \"demo worker\"\ndepends_on = [\"upstream\"]\n",
        )
    }

    /// DEMO_CONFIG variant where `worker` carries the full
    /// `[[resources.dependencies]]` form (requirement/group/condition) that
    /// the panel does not model.
    fn demo_config_with_full_dep_form() -> String {
        DEMO_CONFIG.replace(
            "display_name = \"demo worker\"\n",
            "display_name = \"demo worker\"\n\n[[resources.dependencies]]\nresource = \"upstream\"\nrequirement = \"required\"\n",
        )
    }

    /// Handler wired against caller-provided config text (variants of
    /// DEMO_CONFIG) and a fresh sqlite store.
    fn handler_with_text(config: &Scratch, db: &Scratch, text: &str) -> EngineIpc {
        std::fs::write(config.path(), text).expect("write demo config");
        EngineIpc {
            ctx: IpcContext {
                config_path: config.path().display().to_string(),
                db_path: db.path().display().to_string(),
                interval_ms: 5_000,
                started_at: Instant::now(),
                started_at_unix_ms: 0,
                config: custos_config::load(text).expect("demo config validates"),
                store: Arc::new(custos_store::Store::open(db.path()).expect("open store")),
            },
        }
    }

    /// Seeds one probe row through the real store write path.
    fn seed_probe(store: &custos_store::Store, id: &str, succeeded: bool, at: u64) {
        use custos_engine::events::RunStore as _;
        store.save_probe_result(&custos_model::Evidence {
            resource_id: custos_model::ResourceId::new(id),
            probe_name: "process".to_owned(),
            succeeded,
            observation: if succeeded {
                "pid alive".to_owned()
            } else {
                "pid file missing".to_owned()
            },
            collected_at_unix_ms: at,
        });
    }

    /// Handler wired against real temp files: the demo config on disk (the
    /// apply chain probes its existence) and a real sqlite store.
    fn handler_with(config: &Scratch, db: &Scratch) -> EngineIpc {
        handler_with_text(config, db, DEMO_CONFIG)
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

    #[test]
    fn resources_list_carries_health_probe_and_editability() {
        let config = Scratch::new("res-list-cfg");
        let db = Scratch::new("res-list-db");
        let ipc = handler_with(&config, &db);
        seed_probe(&ipc.ctx.store, "worker", true, 100);
        seed_probe(&ipc.ctx.store, "upstream", true, 200);

        let list = ipc.resources().expect("resources list");
        let items = list["resources"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        let worker = items.iter().find(|r| r["id"] == "worker").unwrap();
        assert_eq!(worker["display_name"], "demo worker");
        assert_eq!(worker["state"], "ok");
        assert_eq!(worker["health"]["succeeded"], true);
        assert_eq!(worker["health"]["observation"], "pid alive");
        assert_eq!(worker["probe"]["interval_ms"], 1000);
        assert_eq!(worker["probe"]["timeout_ms"], 2000);
        assert_eq!(worker["plans"], 1);
        assert_eq!(worker["dependents"], json!([]));
        assert_eq!(worker["dep_editable"], true);
        let upstream = items.iter().find(|r| r["id"] == "upstream").unwrap();
        assert_eq!(upstream["probe"]["interval_ms"], 10_000);
        assert_eq!(upstream["probe"]["timeout_ms"], 3000);
    }

    #[test]
    fn resources_list_flags_wait_on_failing_dependency() {
        let config = Scratch::new("res-wait-cfg");
        let db = Scratch::new("res-wait-db");
        let text = demo_config_with_dep();
        let ipc = handler_with_text(&config, &db, &text);
        seed_probe(&ipc.ctx.store, "worker", true, 100);
        seed_probe(&ipc.ctx.store, "upstream", false, 200);

        let list = ipc.resources().expect("resources list");
        let items = list["resources"].as_array().unwrap();
        let worker = items.iter().find(|r| r["id"] == "worker").unwrap();
        // Its own probe succeeds, but the failing upstream gates the check:
        // the page shows waiting-on-dependency, not healthy.
        assert_eq!(worker["state"], "wait");
        assert_eq!(worker["dependencies"], json!(["上游服务"]));
        let upstream = items.iter().find(|r| r["id"] == "upstream").unwrap();
        assert_eq!(upstream["state"], "fail");
        // Downstream sentence data: worker depends on upstream.
        assert_eq!(upstream["dependents"], json!(["demo worker"]));
    }

    #[test]
    fn dependency_editable_rejects_full_form_and_multi_edge() {
        // No edge at all: writable through the shorthand.
        assert!(dependency_editable(DEMO_CONFIG, "worker"));
        // One-entry shorthand: writable.
        assert!(dependency_editable(&demo_config_with_dep(), "worker"));
        // Full [[resources.dependencies]] form: not modeled by the panel.
        assert!(!dependency_editable(
            &demo_config_with_full_dep_form(),
            "worker"
        ));
        // Two-entry shorthand would silently drop an edge: refuse.
        let multi = DEMO_CONFIG.replace(
            "display_name = \"demo worker\"\n",
            "display_name = \"demo worker\"\ndepends_on = [\"upstream\", \"worker\"]\n",
        );
        assert!(!dependency_editable(&multi, "worker"));
        // Unknown id / broken TOML: conservatively not editable.
        assert!(!dependency_editable(DEMO_CONFIG, "ghost"));
        assert!(!dependency_editable("not toml [", "worker"));
    }

    #[test]
    fn resource_diff_lists_probe_and_dependency_changes() {
        let config = Scratch::new("res-diff-cfg");
        let db = Scratch::new("res-diff-db");
        let text = demo_config_with_dep();
        let ipc = handler_with_text(&config, &db, &text);

        let (rows, valid, problem) = ipc
            .candidate_review(&json!({
                "resource": {
                    "id": "worker",
                    "interval_sec": 5.0,
                    "timeout_sec": 2.0,
                    "depends_on": "无",
                }
            }))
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
                ("资源探测间隔".into(), "1 秒".into(), "5 秒".into()),
                ("依赖资源".into(), "上游服务".into(), "无".into()),
            ]
        );
    }

    #[test]
    fn resource_apply_writes_probe_fields_and_preserves_comments() {
        let config = Scratch::new("res-apply-cfg");
        let db = Scratch::new("res-apply-db");
        let ipc = handler_with(&config, &db);
        let original = std::fs::read_to_string(config.path()).unwrap();

        let reply = ipc
            .handle(
                "resources.apply",
                &json!({
                    "resource": {
                        "id": "worker",
                        "interval_sec": 5.0,
                        "timeout_sec": 4.0,
                    }
                }),
            )
            .expect("apply runs");
        assert_eq!(
            reply["applied"],
            json!(["资源探测间隔 → 5 秒", "探测超时 → 4 秒"])
        );
        assert!(reply["message"]
            .as_str()
            .unwrap()
            .starts_with("已写入 · 未检测到服务管理器"));

        let updated = std::fs::read_to_string(config.path()).unwrap();
        assert!(
            updated.starts_with("# demo supervision config"),
            "user comment survived"
        );
        assert!(updated.contains("interval_ms = 5000"));
        assert!(updated.contains("timeout_ms = 4000"));
        let reloaded = custos_config::load(&updated).expect("written config loads");
        let worker = reloaded
            .resource(&custos_model::ResourceId::new("worker"))
            .unwrap();
        assert_eq!(worker.config["interval_ms"], 5000);
        assert_eq!(worker.config["timeout_ms"], 4000);
        let backup = config.path().with_extension("toml.bak");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
        std::fs::remove_file(&backup).ok();
    }

    #[test]
    fn resource_apply_updates_and_clears_dependency_edge() {
        let config = Scratch::new("res-dep-cfg");
        let db = Scratch::new("res-dep-db");
        let ipc = handler_with(&config, &db);

        // Set the edge: no dependency -> upstream.
        let reply = ipc
            .handle(
                "resources.apply",
                &json!({"resource": {"id": "worker", "depends_on": "upstream"}}),
            )
            .expect("apply runs");
        assert_eq!(reply["applied"], json!(["依赖资源 → 上游服务"]));
        let updated = std::fs::read_to_string(config.path()).unwrap();
        assert!(updated.contains("depends_on = [\"upstream\"]"));
        let reloaded = custos_config::load(&updated).unwrap();
        let worker = reloaded
            .resource(&custos_model::ResourceId::new("worker"))
            .unwrap();
        assert_eq!(worker.dependencies.len(), 1);
        assert_eq!(
            worker.dependencies[0].target_resource_id.as_str(),
            "upstream"
        );

        // Clear the edge again through the page's "none" option.
        let reply = ipc
            .handle(
                "resources.apply",
                &json!({"resource": {"id": "worker", "depends_on": "无"}}),
            )
            .expect("apply runs");
        assert_eq!(reply["applied"], json!(["依赖资源 → 无"]));
        let updated = std::fs::read_to_string(config.path()).unwrap();
        assert!(!updated.contains("depends_on"), "edge removed from TOML");
        let reloaded = custos_config::load(&updated).unwrap();
        let worker = reloaded
            .resource(&custos_model::ResourceId::new("worker"))
            .unwrap();
        assert!(worker.dependencies.is_empty());
    }

    #[test]
    fn resource_apply_rejects_unknown_id_self_dep_and_invalid_values() {
        let config = Scratch::new("res-reject-cfg");
        let db = Scratch::new("res-reject-db");
        let ipc = handler_with(&config, &db);
        let before = std::fs::read_to_string(config.path()).unwrap();

        let err = ipc
            .handle(
                "resources.apply",
                &json!({"resource": {"id": "ghost", "interval_sec": 5.0}}),
            )
            .expect_err("unknown id must fail");
        assert!(err.contains("资源不存在：ghost"), "got: {err}");

        let err = ipc
            .handle(
                "resources.apply",
                &json!({"resource": {"id": "worker", "depends_on": "worker"}}),
            )
            .expect_err("self dependency must fail");
        assert_eq!(err, "检查资源 ID、探测间隔、超时与自身依赖。");

        let err = ipc
            .handle(
                "resources.apply",
                &json!({"resource": {"id": "worker", "interval_sec": 0.0}}),
            )
            .expect_err("zero interval must fail");
        assert_eq!(err, "检查资源 ID、探测间隔、超时与自身依赖。");

        // No rejected candidate ever touched the file.
        assert_eq!(std::fs::read_to_string(config.path()).unwrap(), before);
    }

    #[test]
    fn resource_apply_reports_full_form_dependency_as_skipped() {
        let config = Scratch::new("res-full-cfg");
        let db = Scratch::new("res-full-db");
        let text = demo_config_with_full_dep_form();
        let ipc = handler_with_text(&config, &db, &text);

        let reply = ipc
            .handle(
                "resources.apply",
                &json!({"resource": {"id": "worker", "depends_on": "无"}}),
            )
            .expect("apply runs");
        assert!(reply["applied"].as_array().unwrap().is_empty());
        let skipped = reply["skipped"].as_array().unwrap();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0]["setting"], "依赖资源");
        assert_eq!(
            reply["message"],
            "没有可应用的改动 · 所选项目需直接编辑 TOML。"
        );
        // The full form is still on disk, untouched.
        assert!(std::fs::read_to_string(config.path())
            .unwrap()
            .contains("[[resources.dependencies]]"));
    }

    #[test]
    fn settings_apply_without_service_section_is_resource_only() {
        let config = Scratch::new("res-only-cfg");
        let db = Scratch::new("res-only-db");
        let ipc = handler_with(&config, &db);

        // The resources page never sends a service section; the apply must
        // not demand one (and must not stop the "service" for it).
        let reply = ipc
            .handle(
                "settings.apply",
                &json!({"resource": {"id": "worker", "interval_sec": 6.0}}),
            )
            .expect("apply runs");
        assert_eq!(reply["applied"], json!(["资源探测间隔 → 6 秒"]));

        // And a stray service section cannot ride along on resources.apply.
        let err = ipc
            .handle(
                "resources.apply",
                &json!({"service": {"interval_sec": 5.0}}),
            )
            .expect_err("resource-only method must reject service-only body");
        assert_eq!(err, "missing params.resource");
    }

    #[test]
    fn notify_get_exposes_form_facts_without_tokens() {
        let config = Scratch::new("notify-cfg");
        let db = Scratch::new("notify-db");
        let ipc = handler_with(&config, &db);

        let reply = ipc.handle("notify.get", &json!({})).expect("notify runs");
        // DEMO_CONFIG has no [notification]: the form baseline is the
        // engine defaults (info, no channels).
        assert_eq!(reply["form"]["severity_min"], "info");
        assert_eq!(reply["form"]["local_log"], false);
        assert_eq!(reply["form"]["telegram"], Value::Null);
        assert_eq!(reply["form"]["herald"], Value::Null);
        assert_eq!(reply["rules_count"], 0);
        // No token-shaped string anywhere in the reply.
        assert!(!reply.to_string().contains("bot_token"));
    }

    #[test]
    fn notification_diff_lists_changes_and_pair_problems() {
        let config = Scratch::new("notify-diff-cfg");
        let db = Scratch::new("notify-diff-db");
        let ipc = handler_with(&config, &db);

        // Full candidate: severity + local log + telegram pair.
        let (rows, valid, problem) = ipc
            .candidate_review(&json!({
                "notification": {
                    "severity_min": "warning",
                    "local_log": true,
                    "telegram": {"token": "123456:AAA", "chat_id": "-100123"},
                }
            }))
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
                (
                    "最低通知级别".into(),
                    "信息及以上".into(),
                    "警告及以上".into()
                ),
                ("本地日志".into(), "关闭".into(), "开启".into()),
                ("Telegram".into(), "未配置".into(), "已配置".into()),
                (
                    "通知规则".into(),
                    "0 条规则".into(),
                    "面板覆盖（1 条规则）".into()
                ),
            ]
        );

        // Half a telegram pair is the prototype's field caption verbatim.
        let (_, valid, problem) = ipc
            .candidate_review(&json!({
                "notification": {
                    "local_log": true,
                    "telegram": {"token": "123456:AAA", "chat_id": ""},
                }
            }))
            .expect("review runs");
        assert!(!valid);
        assert_eq!(
            problem.as_deref(),
            Some("同时填写机器人令牌和接收会话 ID。")
        );

        // Herald half pair mirrors it.
        let (_, valid, problem) = ipc
            .candidate_review(&json!({
                "notification": {
                    "local_log": true,
                    "herald": {"base_url": "http://127.0.0.1:8080", "app": ""},
                }
            }))
            .expect("review runs");
        assert!(!valid);
        assert_eq!(problem.as_deref(), Some("填写 Herald 服务地址和应用 ID。"));

        // No channel at all: nothing to apply.
        let (_, valid, problem) = ipc
            .candidate_review(&json!({
                "notification": {"severity_min": "critical"},
            }))
            .expect("review runs");
        assert!(!valid);
        assert_eq!(problem.as_deref(), Some("至少启用一个有效通知渠道。"));

        // Invalid severity name.
        let (_, valid, problem) = ipc
            .candidate_review(&json!({
                "notification": {"severity_min": "loudest", "local_log": true},
            }))
            .expect("review runs");
        assert!(!valid);
        assert_eq!(problem.as_deref(), Some("最低通知级别无效。"));
    }

    #[test]
    fn notification_apply_replaces_section_and_preserves_comments() {
        let config = Scratch::new("notify-apply-cfg");
        let db = Scratch::new("notify-apply-db");
        let ipc = handler_with(&config, &db);
        let original = std::fs::read_to_string(config.path()).unwrap();

        let reply = ipc
            .handle(
                "notifications.apply",
                &json!({
                    "notification": {
                        "severity_min": "warning",
                        "local_log": true,
                        "telegram": {"token": "123456:AAA", "chat_id": "-100123"},
                    }
                }),
            )
            .expect("apply runs");
        let applied: Vec<String> = reply["applied"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        assert!(applied.contains(&"Telegram → 已配置".to_owned()));
        assert!(applied
            .iter()
            .any(|line| line.starts_with("通知规则 → 面板覆盖（1 条规则，2 个渠道）")));
        assert!(reply["message"]
            .as_str()
            .unwrap()
            .starts_with("已写入 · 未检测到服务管理器"));

        let updated = std::fs::read_to_string(config.path()).unwrap();
        assert!(
            updated.starts_with("# demo supervision config"),
            "user comment survived"
        );
        assert!(updated.contains("[[notification.rules]]"));
        assert!(updated.contains("severity_min = \"warning\""));
        assert!(updated.contains("[notification.channels.telegram]"));
        assert!(updated.contains("bot_token = \"123456:AAA\""));
        assert!(updated.contains("chat_id = \"-100123\""));
        // Written candidate re-validates through the real parser and the
        // running config now carries the panel rule + telegram channel.
        let reloaded = custos_config::load(&updated).expect("written config loads");
        assert!(reloaded.notification.channel("telegram").is_some());
        assert_eq!(reloaded.notification.rules.len(), 1);
        assert_eq!(
            reloaded.notification.rules[0].severity_min,
            Severity::Warning
        );
        let backup = config.path().with_extension("toml.bak");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
        std::fs::remove_file(&backup).ok();

        // Second apply with the same candidate is a no-op (disk baseline).
        let reply = ipc
            .handle(
                "notifications.apply",
                &json!({
                    "notification": {
                        "severity_min": "warning",
                        "local_log": true,
                        "telegram": {"token": "123456:AAA", "chat_id": "-100123"},
                    }
                }),
            )
            .expect("apply runs");
        assert!(reply["applied"].as_array().unwrap().is_empty());
        assert_eq!(reply["message"], "当前没有改动");
    }

    #[test]
    fn notifications_apply_rejects_missing_section() {
        let config = Scratch::new("notify-only-cfg");
        let db = Scratch::new("notify-only-db");
        let ipc = handler_with(&config, &db);
        let err = ipc
            .handle(
                "notifications.apply",
                &json!({"resource": {"id": "worker", "interval_sec": 6.0}}),
            )
            .expect_err("notification-only method must reject other bodies");
        assert_eq!(err, "missing params.notification");
    }

    #[test]
    fn notification_apply_keeps_stored_secrets_the_form_cannot_show() {
        // Seeded config carries a telegram channel; the form prefill shows
        // the chat id but never the token, so a candidate with an empty
        // token must keep the stored one (keep-semantics round trip).
        let seeded = format!(
            "{DEMO_CONFIG}\n[notification]\n[[notification.rules]]\nid = \"panel\"\nseverity_min = \"info\"\nchannels = [\"local-log\", \"telegram\"]\nlog = true\n\n[notification.channels.local-log]\ntype = \"local-log\"\nenabled = true\n\n[notification.channels.telegram]\ntype = \"telegram\"\nbot_token = \"123456:stored-token\"\nchat_id = \"-100old\"\n"
        );
        let config = Scratch::new("notify-keep-cfg");
        let db = Scratch::new("notify-keep-db");
        let ipc = handler_with_text(&config, &db, &seeded);

        // Severity-only change with the prefilled chat and an empty token
        // field: valid, no Telegram row (the stored pair survives). The
        // notification-rules row still shows — any apply replaces the whole
        // section.
        let (rows, valid, problem) = ipc
            .candidate_review(&json!({
                "notification": {
                    "severity_min": "critical",
                    "local_log": true,
                    "telegram": {"token": "", "chat_id": "-100old"},
                }
            }))
            .expect("review runs");
        assert!(valid);
        assert_eq!(problem, None);
        let settings: Vec<String> = rows
            .iter()
            .map(|r| r["setting"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            settings,
            vec!["最低通知级别".to_owned(), "通知规则".to_owned()]
        );

        // Editing the chat id while leaving the token field empty keeps the
        // stored token and reports an update, not a removal.
        let reply = ipc
            .handle(
                "notifications.apply",
                &json!({
                    "notification": {
                        "severity_min": "critical",
                        "local_log": true,
                        "telegram": {"token": "", "chat_id": "-100new"},
                    }
                }),
            )
            .expect("apply runs");
        let applied: Vec<String> = reply["applied"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        assert!(applied.contains(&"最低通知级别 → 仅严重".to_owned()));
        assert!(applied.contains(&"Telegram → 已更新".to_owned()));
        assert!(!applied.iter().any(|line| line.contains("未配置")));

        let updated = std::fs::read_to_string(config.path()).unwrap();
        assert!(updated.contains("bot_token = \"123456:stored-token\""));
        assert!(updated.contains("chat_id = \"-100new\""));
        assert!(updated.contains("severity_min = \"critical\""));
        let reloaded = custos_config::load(&updated).expect("written config loads");
        match reloaded.notification.channel("telegram") {
            Some(custos_config::ChannelConfig::Telegram(t)) => {
                assert_eq!(t.bot_token.expose(), "123456:stored-token");
                assert_eq!(t.chat_id, "-100new");
            }
            other => panic!("telegram channel missing after keep-apply: {other:?}"),
        }
        std::fs::remove_file(config.path().with_extension("toml.bak")).ok();
    }
}
