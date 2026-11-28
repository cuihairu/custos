//! Custos CLI — the primary management interface
//! (docs/guide/overview.md §2.2).
//!
//! P0 commands: `validate` (startup gate incl. dependency cycles), `start`
//! (run the engine loop), `status` (store counters + recent audit), and
//! `resources`/`graph` for configuration introspection. `init` scaffolds a
//! complete configuration for a resource type (src/init.rs).

mod init;
mod ipc;

use custos_config::ValidatedConfig;
use std::process::ExitCode;
use std::time::Duration;

const USAGE: &str = "\
custos - cross-platform local self-healing engine

USAGE:
    custos <COMMAND> [ARGS]

COMMANDS:
    validate <CONFIG>          Parse and validate a configuration file
                               (rejects duplicate IDs, dangling references
                               and dependency cycles before startup)
    init <TYPE> --id <ID> [--out PATH] [--force]
                               Scaffold a complete configuration template for
                               a resource type (placeholder values; see
                               docs/guide/resources.md §3.1)
    start <CONFIG> [OPTIONS]   Run the engine loop
        --db PATH              Database file (default: custos.db)
        --interval MS          Tick interval override (default: 5s)
        --once                 Run one observation tick and exit
        --strict-config        Fail on an invalid config instead of falling
                               back to the <CONFIG>.last-good snapshot
    status [--db PATH] [--json]
                               Store counters, per-resource health and recent
                               audit events
    runs [--db PATH] [--json]  Recent recovery runs, newest first
    incidents [--db PATH] [--json]
                               Incident history, newest first
    notify status [--db PATH]  Notification queue counts and recent entries
    notify retry <ID> [--db PATH]
                               Requeue a dead-lettered notification
    resources <CONFIG>         List configured resources
    graph <CONFIG>             Dependency graph in topological order
    help                       Print this message";

fn main() -> ExitCode {
    custos_core::init_tracing();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("validate") => match args.get(1) {
            Some(path) => validate(path),
            None => missing_arg("validate", "CONFIG"),
        },
        Some("init") => init::run(&args[1..], USAGE),
        Some("start") => match args.get(1) {
            Some(path) => start(path, &args[2..]),
            None => missing_arg("start", "CONFIG"),
        },
        Some("status") => status(&args[1..]),
        Some("runs") => runs(&args[1..]),
        Some("incidents") => incidents(&args[1..]),
        Some("notify") => notify(&args[1..]),
        Some("resources") => match args.get(1) {
            Some(path) => resources(path),
            None => missing_arg("resources", "CONFIG"),
        },
        Some("graph") => match args.get(1) {
            Some(path) => graph(path),
            None => missing_arg("graph", "CONFIG"),
        },
        Some("help") | None => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("error: unknown command `{other}`");
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn missing_arg(command: &str, what: &str) -> ExitCode {
    eprintln!("error: `{command}` requires {what}");
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

fn load_config(path: &str) -> Result<ValidatedConfig, ExitCode> {
    read_and_validate(path).map_err(|err| {
        eprintln!("configuration invalid: {err}");
        ExitCode::FAILURE
    })
}

/// Reads a config file and runs the full validation gate; `Err` carries the
/// human-readable reason (shared by `validate`, which prints it, and the
/// start path, which may fall back).
fn read_and_validate(path: &str) -> Result<ValidatedConfig, String> {
    let text = std::fs::read_to_string(path).map_err(|err| format!("cannot read {path}: {err}"))?;
    custos_config::load(&text).map_err(|err| err.to_string())
}

/// Sibling snapshot path of the last config that parsed and validated
/// cleanly (`<CONFIG>.last-good`).
fn last_good_path(path: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(format!("{path}.last-good"))
}

/// Records `text` as the last-known-good config, atomically (temp file +
/// rename, so a crash mid-write can never leave a truncated snapshot).
/// Best-effort: failure to record is a warning, never a startup failure.
fn persist_last_good(path: &str, text: &str) {
    let target = last_good_path(path);
    let tmp = std::path::PathBuf::from(format!("{path}.last-good.tmp"));
    if let Err(err) = std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &target)) {
        eprintln!(
            "warning: could not record last-known-good config {}: {err}",
            target.display()
        );
    }
}

/// Start-path config load with the last-known-good safety net (2026-11-22
/// user rule: a failed validation must not switch the config and restart).
/// A broken edit must never take a supervised machine from "watched" to
/// "unwatched, no signal": when the live file fails validation and a usable
/// `<CONFIG>.last-good` snapshot exists, the engine keeps running under the
/// previous config with a loud warning instead of dying. `--strict-config`
/// restores fail-fast. The snapshot is recorded ONLY from a clean load of
/// the live file, so a broken file can never poison it.
fn load_config_for_start(path: &str, strict: bool) -> Result<ValidatedConfig, String> {
    match read_and_validate(path) {
        Ok(config) => {
            if let Ok(text) = std::fs::read_to_string(path) {
                persist_last_good(path, &text);
            }
            Ok(config)
        }
        Err(reason) => {
            if strict {
                return Err(format!(
                    "configuration invalid: {reason} (--strict-config: no fallback)"
                ));
            }
            let snapshot = last_good_path(path);
            let snapshot_str = snapshot.to_string_lossy().into_owned();
            match read_and_validate(&snapshot_str) {
                Ok(config) => {
                    // Through tracing (stdout), NOT eprintln: the SYSTEM-task
                    // wrapper captures stdout into the daemon log — a warning
                    // only a hidden console sees is no warning at all.
                    tracing::warn!(
                        "config fallback engaged: live configuration invalid ({reason}); \
                         continuing with last-known-good {} — machine STAYS supervised \
                         under the previous config; fix {path} and restart to apply it",
                        snapshot.display()
                    );
                    Ok(config)
                }
                Err(snapshot_reason) => Err(format!(
                    "configuration invalid: {reason}; last-known-good {} also unusable: \
                     {snapshot_reason}",
                    snapshot.display()
                )),
            }
        }
    }
}

/// Startup gate: parse, validate and build the dependency graph. Any failure
/// — including a dependency cycle — exits non-zero and prints the concrete
/// error path (docs/guide/resources.md §3.5).
fn validate(path: &str) -> ExitCode {
    match load_config(path) {
        Ok(config) => {
            println!(
                "configuration OK: {} resources, {} alternative groups",
                config.resources.len(),
                config.alternative_groups.len()
            );
            println!("dependency graph: acyclic, all references resolved");
            ExitCode::SUCCESS
        }
        Err(code) => code,
    }
}

struct StartOptions {
    db_path: String,
    /// `Some` only when `--interval` was given: an explicit flag outranks
    /// `[service].interval_ms` in the config (setux-002 precedence).
    interval_ms: Option<u64>,
    once: bool,
    strict_config: bool,
}

fn parse_start_options(args: &[String]) -> Result<StartOptions, ExitCode> {
    let mut options = StartOptions {
        db_path: "custos.db".to_owned(),
        interval_ms: None,
        once: false,
        strict_config: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => {
                options.db_path = args
                    .get(i + 1)
                    .ok_or_else(|| {
                        eprintln!("error: --db requires a path");
                        ExitCode::from(2)
                    })?
                    .clone();
                i += 2;
            }
            "--interval" => {
                let raw = args.get(i + 1).ok_or_else(|| {
                    eprintln!("error: --interval requires a value in milliseconds");
                    ExitCode::from(2)
                })?;
                options.interval_ms = Some(raw.parse().map_err(|_| {
                    eprintln!("error: --interval expects milliseconds, got `{raw}`");
                    ExitCode::from(2)
                })?);
                i += 2;
            }
            "--once" => {
                options.once = true;
                i += 1;
            }
            "--strict-config" => {
                options.strict_config = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `start`");
                return Err(ExitCode::from(2));
            }
        }
    }
    Ok(options)
}

/// Runs the engine: config → probes → engine, crash resume first, then the
/// observe/recover tick loop. Assembly is custos-core's (`assemble`), shared
/// with the Python bindings.
fn start(path: &str, args: &[String]) -> ExitCode {
    let options = match parse_start_options(args) {
        Ok(options) => options,
        Err(code) => return code,
    };
    let config = match load_config_for_start(path, options.strict_config) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let mut assembled = match custos_core::assemble(&config, &options.db_path) {
        Ok(assembled) => assembled,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };
    // `Assembled` owns plugin shutdown (Drop), so its fields cannot be
    // moved out: clone the shared `Arc`s first, then borrow the engine.
    let notification = assembled.notification();
    let store = assembled.store();
    let engine = assembled.engine_mut();

    // Tick interval precedence: an explicit `--interval` flag outranks
    // `[service].interval_ms` in the config (what the settings panel
    // persists), which outranks the 5 s default (setux-002).
    let interval_ms = options
        .interval_ms
        .or(config.service_interval_ms)
        .unwrap_or(5_000);

    // Engine IPC (setux-002): serve live status/settings on the local
    // socket. A bind failure never kills the engine — it logs and runs
    // headless; the panel simply shows the disconnected badge.
    if !options.once {
        let ipc_ctx = ipc::IpcContext {
            config_path: path.to_owned(),
            db_path: options.db_path.clone(),
            interval_ms,
            started_at: std::time::Instant::now(),
            started_at_unix_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            config: config.clone(),
            store: store.clone(),
        };
        match custos_ipc::IpcServer::bind(custos_ipc::socket_name()) {
            Ok(server) => {
                println!("custos: ipc listening on {}", server.path().display());
                let handler = std::sync::Arc::new(ipc::EngineIpc { ctx: ipc_ctx });
                std::mem::drop(server.serve_in_background(handler));
            }
            Err(err) => {
                eprintln!("custos: ipc disabled ({err})");
            }
        }
    }

    // Optional web dashboard: binds only when `[dashboard].enabled = true`;
    // disabled means zero listeners and no HTTP code path (ADR-0010).
    if config.dashboard.is_enabled() {
        match custos_dashboard::DashboardServer::bind(
            &config.dashboard,
            store.clone(),
            config.clone(),
        ) {
            Ok(server) => {
                let addr = server
                    .local_addr()
                    .unwrap_or_else(|_| config.dashboard.listen_addr());
                println!("custos: dashboard listening on {addr}");
                std::thread::spawn(move || server.serve());
            }
            Err(err) => {
                eprintln!("error: dashboard bind failed: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    // Crash recovery first (§6.6): mid-execution attempts become
    // OutcomeUnknown; they are never blindly re-executed.
    let resumed = engine.resume_unfinished();
    if resumed > 0 {
        println!("crash recovery: {resumed} unfinished run(s) marked outcome-unknown");
    }

    println!(
        "custos: watching {} resource(s), tick interval {} ms, db {}, {} notification rule(s)",
        config.resources.len(),
        interval_ms,
        options.db_path,
        config.notification.rules.len()
    );
    // Notification delivery worker (docs/guide/notification.md §8.6): claims
    // due queue entries in the background so a network outage delays sends
    // but never blocks recovery. Detached; the process owns the queue.
    if !options.once {
        let worker = notification.clone();
        std::thread::spawn(move || loop {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let report = worker.deliver_due(now, 32);
            if report.delivered + report.retried + report.dead > 0 {
                tracing::info!(
                    target: "custos::cli",
                    delivered = report.delivered,
                    retried = report.retried,
                    dead = report.dead,
                    "notification delivery pass"
                );
            }
            std::thread::sleep(Duration::from_millis(2_000));
        });
    }
    loop {
        for run in &engine.tick() {
            tracing::info!(
                target: "custos::cli",
                run = run.id.as_str(),
                resource = run.resource_id.as_str(),
                status = ?run.status,
                "recovery run finished"
            );
        }
        if options.once {
            // One delivery pass also runs in once mode so offline entries
            // drain when the operator inspects a single tick.
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            notification.deliver_due(now, 32);
            break;
        }
        std::thread::sleep(Duration::from_millis(interval_ms));
    }
    ExitCode::SUCCESS
}

/// Parses a lone `--db PATH` option shared by the history commands.
fn db_arg(args: &[String], command: &str) -> Result<String, ExitCode> {
    history_query_args(args, command).map(|(path, _json)| path)
}

/// Parses `--db PATH` and `--json` for the read-only history commands
/// (`status`/`runs`/`incidents`); `--json` emits the same rows as a machine
/// document instead of the aligned text table (consumed by the LuCI
/// dashboard, docs/analysis/istore-publishing-2026-11-14.md).
fn history_query_args(args: &[String], command: &str) -> Result<(String, bool), ExitCode> {
    let mut path = "custos.db".to_owned();
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => {
                path = args.get(i + 1).cloned().ok_or_else(|| {
                    eprintln!("error: --db requires a path");
                    ExitCode::from(2)
                })?;
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `{command}`");
                return Err(ExitCode::from(2));
            }
        }
    }
    Ok((path, json))
}

/// `status --json`: counters, per-resource latest health and recent audit
/// events in one document (the LuCI overview makes a single call).
fn status_json(store: &custos_store::Store) -> Result<serde_json::Value, custos_store::StoreError> {
    let counts = store.counts()?;
    let health = store.latest_health()?;
    let audit = store.recent_audit(10)?;
    Ok(serde_json::json!({
        "counts": {
            "runs": counts.runs,
            "attempts": counts.attempts,
            "verifications": counts.verifications,
            "audit_events": counts.audit_events,
        },
        "health": health
            .iter()
            .map(|row| {
                serde_json::json!({
                    "resource_id": row.resource_id,
                    "probe": row.probe_name,
                    "succeeded": row.succeeded,
                    "observation": row.observation,
                    "at": row.collected_at_unix_ms,
                })
            })
            .collect::<Vec<_>>(),
        "audit": audit
            .iter()
            .map(|row| {
                serde_json::json!({
                    "id": row.id,
                    "at": row.at_unix_ms,
                    "severity": row.severity,
                    "event_type": row.event_type,
                    "resource_id": row.resource_id,
                    "run_id": row.run_id,
                })
            })
            .collect::<Vec<_>>(),
    }))
}

/// `runs --json`.
fn runs_json(store: &custos_store::Store) -> Result<serde_json::Value, custos_store::StoreError> {
    let rows = store.list_runs(20)?;
    Ok(serde_json::json!({ "runs": rows
        .iter()
        .map(|row| {
            serde_json::json!({
                "id": row.id,
                "resource_id": row.resource_id,
                "status": row.status,
                "trigger": row.trigger,
                "started_at": row.started_at_unix_ms,
                "updated_at": row.updated_at_unix_ms,
            })
        })
        .collect::<Vec<_>>() }))
}

/// `incidents --json`.
fn incidents_json(
    store: &custos_store::Store,
) -> Result<serde_json::Value, custos_store::StoreError> {
    let rows = store.list_incidents(20)?;
    Ok(serde_json::json!({ "incidents": rows
        .iter()
        .map(|row| {
            serde_json::json!({
                "id": row.id,
                "resource_id": row.resource_id,
                "fault_code": row.fault_code,
                "summary": row.summary,
                "opened_at": row.opened_at_unix_ms,
                "closed_at": row.closed_at_unix_ms,
            })
        })
        .collect::<Vec<_>>() }))
}

/// Prints a JSON document built by one of the `*_json` builders; the Value
/// path is total, so the unwrap documents an invariant rather than a risk.
fn print_json(value: serde_json::Value) -> ExitCode {
    println!(
        "{}",
        serde_json::to_string(&value).expect("json value is always serializable")
    );
    ExitCode::SUCCESS
}

/// Opens the store for read-only history queries.
fn open_history(path: &str) -> Result<custos_store::Store, ExitCode> {
    custos_store::Store::open(path).map_err(|err| {
        eprintln!("error: cannot open database {path}: {err}");
        ExitCode::FAILURE
    })
}

/// Recent recovery runs, newest first.
fn runs(args: &[String]) -> ExitCode {
    let (path, json) = match history_query_args(args, "runs") {
        Ok(pair) => pair,
        Err(code) => return code,
    };
    let store = match open_history(&path) {
        Ok(store) => store,
        Err(code) => return code,
    };
    if json {
        return match runs_json(&store) {
            Ok(value) => print_json(value),
            Err(err) => {
                eprintln!("error: query failed: {err}");
                ExitCode::FAILURE
            }
        };
    }
    match store.list_runs(20) {
        Ok(rows) if rows.is_empty() => {
            println!("no recovery runs recorded");
            ExitCode::SUCCESS
        }
        Ok(rows) => {
            println!(
                "{:<16} {:<20} {:<14} {:<8} UPDATED",
                "RUN", "RESOURCE", "STATUS", "ATTEMPTS"
            );
            for row in rows {
                let attempts = match store.run(&custos_model::ids::RecoveryRunId::new(&row.id)) {
                    Ok(Some(run)) => run.action_attempts.len().to_string(),
                    _ => "-".to_owned(),
                };
                println!(
                    "{:<16} {:<20} {:<14} {:<8} {}",
                    row.id, row.resource_id, row.status, attempts, row.updated_at_unix_ms
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: query failed: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Incident history, newest first; open incidents are marked.
fn incidents(args: &[String]) -> ExitCode {
    let (path, json) = match history_query_args(args, "incidents") {
        Ok(pair) => pair,
        Err(code) => return code,
    };
    let store = match open_history(&path) {
        Ok(store) => store,
        Err(code) => return code,
    };
    if json {
        return match incidents_json(&store) {
            Ok(value) => print_json(value),
            Err(err) => {
                eprintln!("error: query failed: {err}");
                ExitCode::FAILURE
            }
        };
    }
    match store.list_incidents(20) {
        Ok(rows) if rows.is_empty() => {
            println!("no incidents recorded");
            ExitCode::SUCCESS
        }
        Ok(rows) => {
            println!(
                "{:<12} {:<20} {:<24} {:<8} OPENED",
                "INCIDENT", "RESOURCE", "FAULT", "STATE"
            );
            for row in rows {
                let state = if row.closed_at_unix_ms.is_some() {
                    "closed"
                } else {
                    "OPEN"
                };
                println!(
                    "{:<12} {:<20} {:<24} {:<8} {}",
                    row.id, row.resource_id, row.fault_code, state, row.opened_at_unix_ms
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: query failed: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Notification queue: `notify status` (counts + recent entries) and
/// `notify retry <ID>` (requeue a dead-lettered entry, docs/guide/
/// notification.md §8.6).
fn notify(args: &[String]) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("status") => notify_status(&args[1..]),
        Some("retry") => match args.get(1) {
            Some(id) => match id.parse::<u64>() {
                Ok(id) => notify_retry(id, &args[2..]),
                Err(_) => {
                    eprintln!("error: `notify retry` requires a numeric queue id, got `{id}`");
                    ExitCode::from(2)
                }
            },
            None => {
                eprintln!("error: `notify retry` requires a queue ID");
                ExitCode::from(2)
            }
        },
        other => {
            eprintln!(
                "error: unknown notify subcommand `{}` (expected status|retry)",
                other.unwrap_or("")
            );
            ExitCode::from(2)
        }
    }
}

fn notify_status(args: &[String]) -> ExitCode {
    let path = match db_arg(args, "notify status") {
        Ok(path) => path,
        Err(code) => return code,
    };
    let store = match open_history(&path) {
        Ok(store) => store,
        Err(code) => return code,
    };
    let counts = match store.notification_counts() {
        Ok(counts) => counts,
        Err(err) => {
            eprintln!("error: query failed: {err}");
            return ExitCode::FAILURE;
        }
    };
    println!(
        "queue: {} total ({} pending, {} sending, {} delivered, {} retry_scheduled, {} dead_letter)",
        counts.total(),
        counts.pending,
        counts.sending,
        counts.delivered,
        counts.retry_scheduled,
        counts.dead_letter
    );
    match store.list_notifications(20) {
        Ok(rows) if rows.is_empty() => {
            println!("no notifications recorded");
            ExitCode::SUCCESS
        }
        Ok(rows) => {
            println!(
                "{:<6} {:<16} {:<28} {:<15} {:<9} NEXT/LAST-ERROR",
                "ID", "CHANNEL", "EVENT", "STATE", "ATTEMPTS"
            );
            for row in rows {
                let tail = row.last_error.clone().unwrap_or_else(|| {
                    row.next_attempt_at_unix_ms
                        .map(|at| format!("next {at}"))
                        .unwrap_or_default()
                });
                println!(
                    "{:<6} {:<16} {:<28} {:<15} {:<9} {}",
                    row.id,
                    row.channel,
                    row.event.event_type.as_str(),
                    row.state.as_str(),
                    row.attempts,
                    tail
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: query failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn notify_retry(id: u64, args: &[String]) -> ExitCode {
    let path = match db_arg(args, "notify retry") {
        Ok(path) => path,
        Err(code) => return code,
    };
    let store = match open_history(&path) {
        Ok(store) => store,
        Err(code) => return code,
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    match store.retry_notification(id, now) {
        Ok(()) => {
            println!("notification {id} requeued (state: pending, next attempt: now)");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: retry failed: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Store counters, per-resource health and the newest audit events.
fn status(args: &[String]) -> ExitCode {
    let (path, json) = match history_query_args(args, "status") {
        Ok(pair) => pair,
        Err(code) => return code,
    };
    let store = match custos_store::Store::open(&path) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("error: cannot open database {path}: {err}");
            return ExitCode::FAILURE;
        }
    };
    if json {
        return match status_json(&store) {
            Ok(value) => print_json(value),
            Err(err) => {
                eprintln!("error: query failed: {err}");
                ExitCode::FAILURE
            }
        };
    }
    match (store.counts(), store.recent_audit(10)) {
        (Ok(counts), Ok(events)) => {
            println!(
                "runs: {}, attempts: {}, verifications: {}, audit events: {}",
                counts.runs, counts.attempts, counts.verifications, counts.audit_events
            );
            if events.is_empty() {
                println!("no audit events yet");
            }
            for event in events {
                let run = event.run_id.as_deref().unwrap_or("-");
                println!(
                    "#{:<4} {:>13} {} {} run={}",
                    event.id, event.severity, event.event_type, event.resource_id, run
                );
            }
            ExitCode::SUCCESS
        }
        (Err(err), _) | (_, Err(err)) => {
            eprintln!("error: query failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn resources(path: &str) -> ExitCode {
    let config = match load_config(path) {
        Ok(config) => config,
        Err(code) => return code,
    };
    for resource in &config.resources {
        println!(
            "{:<24} type={:<18} enabled={:<3} plans={:<2} dependencies={}",
            resource.id.as_str(),
            resource.resource_type,
            resource.enabled,
            resource.recovery_policy.plans.len(),
            resource
                .dependencies
                .iter()
                .map(|d| d.target_resource_id.as_str())
                .collect::<Vec<_>>()
                .join(",")
        );
    }
    ExitCode::SUCCESS
}

fn graph(path: &str) -> ExitCode {
    let config = match load_config(path) {
        Ok(config) => config,
        Err(code) => return code,
    };
    let order = config.graph.topological_order();
    println!("topological order (dependencies first):");
    for (i, id) in order.iter().enumerate() {
        let deps: Vec<&str> = config
            .graph
            .dependencies_of(id)
            .iter()
            .map(|d| d.as_str())
            .collect();
        println!(
            "  {:>2}. {:<24} <- [{}]",
            i + 1,
            id.as_str(),
            deps.join(", ")
        );
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    /// `expect_err` for results whose `Ok` side is not `Debug`.
    fn expect_exit_err<T>(result: Result<T, ExitCode>) -> ExitCode {
        match result {
            Ok(_) => panic!("expected an exit-code error"),
            Err(code) => code,
        }
    }

    /// Writes `text` to a uniquely named file under the temp dir and returns
    /// its path; the caller removes it when done.
    fn temp_config(name: &str, text: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "custos-cli-test-{}-{name}.toml",
            std::process::id()
        ));
        std::fs::write(&path, text).expect("write temp config");
        path
    }

    #[test]
    fn start_options_default_to_documented_values() {
        let options = parse_start_options(&[]).expect("no args parse");
        assert_eq!(options.db_path, "custos.db");
        assert_eq!(options.interval_ms, None);
        assert!(!options.once);
    }

    #[test]
    fn start_options_accept_every_flag_together() {
        let options =
            parse_start_options(&args(&["--db", "other.db", "--interval", "250", "--once"]))
                .expect("flags parse");
        assert_eq!(options.db_path, "other.db");
        assert_eq!(options.interval_ms, Some(250));
        assert!(options.once);
    }

    #[test]
    fn start_options_error_paths_exit_two() {
        // `--db` without a value.
        let err = expect_exit_err(parse_start_options(&args(&["--db"])));
        assert_eq!(err, ExitCode::from(2));
        // `--interval` without a value.
        let err = expect_exit_err(parse_start_options(&args(&["--interval"])));
        assert_eq!(err, ExitCode::from(2));
        // `--interval` with a non-numeric value.
        let err = expect_exit_err(parse_start_options(&args(&["--interval", "fast"])));
        assert_eq!(err, ExitCode::from(2));
        // Any unknown flag aborts parsing.
        let err = expect_exit_err(parse_start_options(&args(&["--once", "--verbose"])));
        assert_eq!(err, ExitCode::from(2));
    }

    #[test]
    fn db_arg_defaults_and_overrides() {
        let path = db_arg(&args(&[]), "runs").expect("default db");
        assert_eq!(path, "custos.db");
        let path = db_arg(&args(&["--db", "history.db"]), "runs").expect("override db");
        assert_eq!(path, "history.db");
    }

    #[test]
    fn db_arg_error_paths_exit_two() {
        let err = expect_exit_err(db_arg(&args(&["--db"]), "runs"));
        assert_eq!(err, ExitCode::from(2));
        let err = expect_exit_err(db_arg(&args(&["--limit", "5"]), "runs"));
        assert_eq!(err, ExitCode::from(2));
    }

    #[test]
    fn history_query_args_carry_the_json_flag() {
        let (path, json) = history_query_args(&args(&[]), "status").expect("defaults");
        assert_eq!(path, "custos.db");
        assert!(!json);
        let (path, json) =
            history_query_args(&args(&["--db", "h.db", "--json"]), "status").expect("flags");
        assert_eq!(path, "h.db");
        assert!(json);
        let err = expect_exit_err(history_query_args(&args(&["--jsonx"]), "status"));
        assert_eq!(err, ExitCode::from(2));
    }

    /// Seeds a temp database with one healthy probe, one failing probe, one
    /// run and one open incident, then returns its path (caller removes it).
    fn seeded_history_db(name: &str) -> std::path::PathBuf {
        use custos_engine::events::RunStore as _;
        let path = std::env::temp_dir().join(format!("custos-cli-json-{name}.db"));
        std::fs::remove_file(&path).ok();
        let store = custos_store::Store::open(&path).expect("open temp store");
        let now = 1_790_000_000_000u64;
        store.save_probe_result(&custos_model::Evidence {
            resource_id: custos_model::ResourceId::new("web"),
            probe_name: "http".into(),
            succeeded: true,
            observation: "200 OK in 12ms".into(),
            collected_at_unix_ms: now,
        });
        store.save_probe_result(&custos_model::Evidence {
            resource_id: custos_model::ResourceId::new("db"),
            probe_name: "tcp".into(),
            succeeded: false,
            observation: "connection refused".into(),
            collected_at_unix_ms: now + 1,
        });
        let run = custos_model::RecoveryRun::new(
            custos_model::ids::RecoveryRunId::new("run-1"),
            custos_model::ResourceId::new("db"),
            "failure threshold reached",
            now + 2,
        );
        store.save_run(&run);
        store.save_incident(&custos_model::Incident::open(
            custos_model::ids::IncidentId::new("inc-1"),
            custos_model::ResourceId::new("db"),
            custos_model::FaultCode::ProcessExited,
            "process exited".to_owned(),
            now + 3,
        ));
        path
    }

    #[test]
    fn status_json_reports_counts_health_and_audit() {
        let path = seeded_history_db("status");
        let store = custos_store::Store::open(&path).expect("reopen");
        let value = status_json(&store).expect("status json");
        let counts = &value["counts"];
        assert_eq!(counts["runs"].as_u64(), Some(1));
        assert_eq!(counts["attempts"].as_u64(), Some(0));
        assert_eq!(counts["verifications"].as_u64(), Some(0));
        let health = value["health"].as_array().expect("health array");
        assert_eq!(health.len(), 2, "one row per probed resource");
        let web = health
            .iter()
            .find(|row| row["resource_id"] == "web")
            .expect("web row");
        assert_eq!(web["succeeded"], serde_json::Value::Bool(true));
        assert_eq!(web["observation"], "200 OK in 12ms");
        let db = health
            .iter()
            .find(|row| row["resource_id"] == "db")
            .expect("db row");
        assert_eq!(db["succeeded"], serde_json::Value::Bool(false));
        // Audit is empty here (no engine events emitted) but the key exists.
        assert!(value["audit"].is_array());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn runs_and_incidents_json_roundtrip_seeded_rows() {
        let path = seeded_history_db("runs");
        let store = custos_store::Store::open(&path).expect("reopen");
        let value = runs_json(&store).expect("runs json");
        let rows = value["runs"].as_array().expect("runs array");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "run-1");
        assert_eq!(rows[0]["resource_id"], "db");
        assert!(rows[0]["status"].is_string());
        assert_eq!(rows[0]["trigger"], "failure threshold reached");
        assert!(rows[0]["started_at"].as_u64().is_some());
        assert!(rows[0]["updated_at"].as_u64().is_some());

        let value = incidents_json(&store).expect("incidents json");
        let rows = value["incidents"].as_array().expect("incidents array");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "inc-1");
        assert_eq!(rows[0]["fault_code"], "process_exited");
        assert_eq!(rows[0]["summary"], "process exited");
        assert!(
            rows[0]["closed_at"].is_null(),
            "an open incident has no closed_at"
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn load_config_reports_missing_and_invalid_files_as_failure() {
        let err = expect_exit_err(load_config("/nonexistent/custos-test.toml"));
        assert_eq!(err, ExitCode::FAILURE);
        let path = temp_config("invalid", "this is ] not toml [");
        let err = expect_exit_err(load_config(path.to_str().unwrap()));
        assert_eq!(err, ExitCode::FAILURE);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn validate_accepts_a_scaffolded_template() {
        // The same gate `custos validate` runs at startup: an `init`
        // template must pass it end to end from disk.
        let text = init::generate("process", "worker").expect("process template");
        let path = temp_config("valid", &text);
        assert_eq!(validate(path.to_str().unwrap()), ExitCode::SUCCESS);
        std::fs::remove_file(path).ok();
    }

    /// A config that fails the validation gate deterministically.
    const BROKEN_CONFIG: &str = "version = 1\n[dashboard]\nenabled = true\nlisten = \"bogus\"\n";

    fn remove_with_snapshot(path: &std::path::Path) {
        std::fs::remove_file(format!("{}.last-good", path.display())).ok();
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn broken_config_falls_back_to_last_known_good() {
        // A failed validation must not switch the config and restart: a
        // broken edit + restart must keep the machine supervised under the
        // previous config, not leave it unwatched.
        let path = temp_config("fallback-live", BROKEN_CONFIG);
        let snapshot = format!("{}.last-good", path.display());
        std::fs::write(&snapshot, "version = 1\n").expect("write snapshot");
        let loaded = load_config_for_start(path.to_str().unwrap(), false);
        remove_with_snapshot(&path);
        let config = loaded.expect("fallback must succeed");
        assert_eq!(config.resources.len(), 0, "snapshot config loaded");
    }

    #[test]
    fn strict_start_refuses_fallback() {
        let path = temp_config("fallback-strict", BROKEN_CONFIG);
        let snapshot = format!("{}.last-good", path.display());
        std::fs::write(&snapshot, "version = 1\n").expect("write snapshot");
        let loaded = load_config_for_start(path.to_str().unwrap(), true);
        remove_with_snapshot(&path);
        assert!(loaded.is_err(), "--strict-config must fail fast");
    }

    #[test]
    fn broken_snapshot_leaves_startup_failed() {
        // Both the live file and the snapshot broken → no silent anything:
        // the startup must fail loudly.
        let path = temp_config("fallback-none", BROKEN_CONFIG);
        let snapshot = format!("{}.last-good", path.display());
        std::fs::write(&snapshot, BROKEN_CONFIG).expect("write snapshot");
        let loaded = load_config_for_start(path.to_str().unwrap(), false);
        remove_with_snapshot(&path);
        assert!(loaded.is_err(), "unusable snapshot must surface the error");
    }

    #[test]
    fn clean_load_records_last_good_snapshot() {
        // Every successful start re-records the snapshot, atomically, so a
        // later broken edit always has something valid to fall back to.
        let path = temp_config("snapshot-record", "version = 1\n");
        let snapshot = format!("{}.last-good", path.display());
        let loaded = load_config_for_start(path.to_str().unwrap(), false);
        let recorded = std::fs::read_to_string(&snapshot).ok();
        remove_with_snapshot(&path);
        assert!(loaded.is_ok(), "clean config loads");
        assert_eq!(recorded.as_deref(), Some("version = 1\n"), "snapshot saved");
    }

    #[test]
    fn start_options_parse_strict_config_flag() {
        assert!(!parse_start_options(&[]).expect("defaults").strict_config);
        let args = args(&["--strict-config"]);
        assert!(parse_start_options(&args).expect("flag").strict_config);
    }

    #[test]
    fn notify_rejects_bad_retry_arguments_before_touching_the_store() {
        // Non-numeric queue id.
        let code = notify(&args(&["retry", "abc"]));
        assert_eq!(code, ExitCode::from(2));
        // `retry` without any id.
        let code = notify(&args(&["retry"]));
        assert_eq!(code, ExitCode::from(2));
        // Unknown subcommand.
        let code = notify(&args(&["purge"]));
        assert_eq!(code, ExitCode::from(2));
        // No subcommand at all.
        let code = notify(&args(&[]));
        assert_eq!(code, ExitCode::from(2));
    }
}
