//! Main production binary (`rachibot`) backed by embedded SQLite.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand};
use rb_core::{DomainError, ErrorKind, Reply, Request, Result};
use rb_edge as edge;
use rb_engine::Engine;
use rb_infra::config::{CapabilitySummary, Config};
use rb_infra::{HttpClients, Runtime, otel};
use rb_store::{Db, DbStats, LATEST_SCHEMA_VERSION};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Debug, Parser)]
#[command(
    name = "rachibot",
    version,
    about = "Ultra-low-memory Rust AI & utility bot"
)]
struct Cli {
    /// Target SQLite database path (overrides `DB_PATH` when non-empty).
    #[arg(long, global = true)]
    db_path: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start the HTTP server (QQ fixed protocol, curl SSE, webhooks) and Discord Gateway if configured.
    Serve,
    /// Start standalone Telegram long-polling and/or Discord Gateway bot mode.
    Bot,
    /// Apply embedded SQLite schema migrations (`PRAGMA user_version`) and exit.
    Migrate,
    /// Verify SQLite readiness, schema version, and configured capabilities (never prints secrets).
    Doctor {
        /// Emit structured machine-readable JSON diagnostics.
        #[arg(long)]
        json: bool,
        /// Exit non-zero if the database is missing, behind latest schema, or unhealthy.
        #[arg(long)]
        strict: bool,
        /// Run `PRAGMA quick_check` to verify SQLite B-tree and index integrity.
        #[arg(long)]
        integrity: bool,
    },
    /// Execute a single DSL/command invocation locally against SQLite and print the reply.
    Exec {
        /// Caller user identifier.
        #[arg(long, default_value = "cli")]
        qq: String,
        /// Caller group identifier (empty for DM context).
        #[arg(long, default_value = "")]
        group: String,
        /// Read message body from stdin instead of positional arguments.
        #[arg(long)]
        stdin: bool,
        /// Command or prompt message (e.g. `/x echo ok` or `ping`; use `--` before leading `-`).
        #[arg(num_args = 0..)]
        msg: Vec<String>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let cfg = Config::from_env();
    let db_path = resolve_db_path(cli.db_path, cfg.db_path.clone());
    let already_logged = matches!(cli.command, Command::Serve | Command::Bot);

    match run(cli.command, cfg, db_path) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if !already_logged {
                eprintln!("{err}");
            }
            ExitCode::FAILURE
        }
    }
}

fn resolve_db_path(cli_override: Option<String>, cfg_default: PathBuf) -> PathBuf {
    cli_override
        .filter(|s| !s.trim().is_empty())
        .map_or(cfg_default, PathBuf::from)
}

fn build_tokio_runtime(worker_threads: usize) -> Result<tokio::runtime::Runtime> {
    let mut builder = if worker_threads == 0 {
        tokio::runtime::Builder::new_current_thread()
    } else {
        let mut mt = tokio::runtime::Builder::new_multi_thread();
        mt.worker_threads(worker_threads);
        mt
    };
    builder
        .enable_all()
        .max_blocking_threads(16)
        .thread_stack_size(2 * 1024 * 1024)
        .build()
        .map_err(|e| DomainError::wrap(ErrorKind::Internal, format!("build tokio runtime: {e}"), e))
}

fn log_config_warnings(warnings: &[String]) {
    for warning in warnings {
        tracing::warn!(%warning, "configuration warning");
    }
}

fn run(command: Command, mut cfg: Config, db_path: PathBuf) -> Result<()> {
    cfg.db_path = db_path;
    match command {
        Command::Migrate => cmd_migrate(&cfg),
        Command::Doctor {
            json,
            strict,
            integrity,
        } => cmd_doctor(&cfg, json, strict, integrity),
        Command::Exec {
            qq,
            group,
            stdin,
            msg,
        } => cmd_exec(cfg, qq, group, stdin, &msg),
        Command::Serve => cmd_serve_or_bot(cfg, true),
        Command::Bot => cmd_serve_or_bot(cfg, false),
    }
}

fn cmd_migrate(cfg: &Config) -> Result<()> {
    let _otel = otel::init_tracing(&cfg.server, false);
    log_config_warnings(&cfg.warnings);
    let (_db, report) = Db::open_and_migrate(&cfg.db_path)?;
    tracing::info!(
        db_path = %cfg.db_path.display(),
        from_version = report.from_version,
        to_version = report.to_version,
        applied = report.applied,
        "sqlite schema migration complete"
    );
    println!(
        "rachibot migrate: schema v{} -> v{} (applied {} migration(s)) at {}",
        report.from_version,
        report.to_version,
        report.applied,
        cfg.db_path.display()
    );
    Ok(())
}

#[derive(Serialize)]
struct DoctorReport<'a> {
    db_path: String,
    db_exists: bool,
    healthy: bool,
    schema_version: u32,
    latest_schema_version: u32,
    pending_migrations: u32,
    size_kib: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    integrity_ok: Option<bool>,
    storage: DbStats,
    capabilities: &'a CapabilitySummary,
    config_warnings: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

struct DbInspection {
    exists: bool,
    ok: bool,
    schema_ver: u32,
    integrity_ok: Option<bool>,
    stats: DbStats,
    error: Option<String>,
}

fn inspect_db(path: &Path, check_integrity: bool) -> DbInspection {
    let opened = match Db::open_read_only(path) {
        Ok(Some(db)) => db,
        Ok(None) => {
            return DbInspection {
                exists: false,
                ok: true,
                schema_ver: 0,
                integrity_ok: None,
                stats: DbStats::default(),
                error: None,
            };
        }
        Err(err) => {
            return DbInspection {
                exists: true,
                ok: false,
                schema_ver: 0,
                integrity_ok: None,
                stats: DbStats::default(),
                error: Some(err.to_string()),
            };
        }
    };
    if let Err(err) = opened.ping() {
        return DbInspection {
            exists: true,
            ok: false,
            schema_ver: 0,
            integrity_ok: None,
            stats: DbStats::default(),
            error: Some(err.to_string()),
        };
    }
    let ver = match opened.schema_version() {
        Ok(v) => v,
        Err(err) => {
            return DbInspection {
                exists: true,
                ok: false,
                schema_ver: 0,
                integrity_ok: None,
                stats: DbStats::default(),
                error: Some(err.to_string()),
            };
        }
    };
    let integrity_ok = if check_integrity {
        match opened.quick_check() {
            Ok(()) => Some(true),
            Err(err) => {
                return DbInspection {
                    exists: true,
                    ok: false,
                    schema_ver: ver,
                    integrity_ok: Some(false),
                    stats: DbStats::default(),
                    error: Some(err.to_string()),
                };
            }
        }
    } else {
        None
    };
    if ver > LATEST_SCHEMA_VERSION {
        return DbInspection {
            exists: true,
            ok: false,
            schema_ver: ver,
            integrity_ok,
            stats: DbStats::default(),
            error: Some(format!(
                "database schema v{ver} is newer than binary v{LATEST_SCHEMA_VERSION}"
            )),
        };
    }
    if ver < LATEST_SCHEMA_VERSION {
        return DbInspection {
            exists: true,
            ok: true,
            schema_ver: ver,
            integrity_ok,
            stats: DbStats::default(),
            error: None,
        };
    }
    match opened.stats() {
        Ok(stats) => DbInspection {
            exists: true,
            ok: true,
            schema_ver: ver,
            integrity_ok,
            stats,
            error: None,
        },
        Err(err) => DbInspection {
            exists: true,
            ok: false,
            schema_ver: ver,
            integrity_ok,
            stats: DbStats::default(),
            error: Some(err.to_string()),
        },
    }
}

fn cmd_doctor(cfg: &Config, json: bool, strict: bool, check_integrity: bool) -> Result<()> {
    let _otel = otel::init_tracing(&cfg.server, false);
    let insp = inspect_db(&cfg.db_path, check_integrity);
    let pending_migrations = LATEST_SCHEMA_VERSION.saturating_sub(insp.schema_ver);
    let healthy = insp.ok && (!strict || (insp.exists && pending_migrations == 0));
    let db_kib = (insp.stats.page_size.saturating_mul(insp.stats.page_count)) / 1024;
    let caps = cfg.capabilities();

    if json {
        let out = serde_json::to_string_pretty(&DoctorReport {
            db_path: cfg.db_path.display().to_string(),
            db_exists: insp.exists,
            healthy,
            schema_version: insp.schema_ver,
            latest_schema_version: LATEST_SCHEMA_VERSION,
            pending_migrations,
            size_kib: db_kib,
            integrity_ok: insp.integrity_ok,
            storage: insp.stats,
            capabilities: &caps,
            config_warnings: &cfg.warnings,
            error: insp.error.clone(),
        })
        .map_err(|e| {
            DomainError::wrap(ErrorKind::Internal, format!("encode doctor json: {e}"), e)
        })?;
        println!("{out}");
    } else {
        println!(
            "rachibot doctor\ndb_path: {} (exists={} healthy={healthy})\nschema_version: v{} (latest=v{LATEST_SCHEMA_VERSION} pending={pending_migrations})\nstorage: entries={} revisions={} prefs={} sessions={} turns={} usage={} plugin_kv={} size_kib={} freelist_pages={}\ncapabilities: {caps}",
            cfg.db_path.display(),
            insp.exists,
            insp.schema_ver,
            insp.stats.entries,
            insp.stats.revisions,
            insp.stats.user_prefs,
            insp.stats.sessions,
            insp.stats.session_turns,
            insp.stats.session_usage,
            insp.stats.plugin_kv,
            db_kib,
            insp.stats.freelist_count,
        );
        if let Some(ok) = insp.integrity_ok {
            println!("integrity_ok: {ok}");
        }
        if !cfg.warnings.is_empty() {
            println!("warnings: {}", cfg.warnings.join("; "));
        }
        if let Some(ref err_msg) = insp.error {
            println!("error: {err_msg}");
        }
    }

    if !insp.ok || (strict && !healthy) {
        return Err(DomainError::unavailable(
            insp.error
                .unwrap_or_else(|| "database readiness check failed".to_string()),
        ));
    }
    Ok(())
}

fn cmd_exec(
    cfg: Config,
    qq: String,
    group: String,
    stdin: bool,
    msg_parts: &[String],
) -> Result<()> {
    let _otel = otel::init_tracing(&cfg.server, false);
    log_config_warnings(&cfg.warnings);
    let raw_msg = if stdin {
        let mut buf = String::new();
        std::io::stdin()
            .take(1 << 20)
            .read_to_string(&mut buf)
            .map_err(|e| DomainError::bad_input(format!("read stdin: {e}")))?;
        buf
    } else if msg_parts.is_empty() {
        return Err(DomainError::bad_input(
            "missing message argument (pass message text or --stdin)",
        ));
    } else {
        msg_parts.join(" ")
    };

    let (db, _) = Db::open_and_migrate(&cfg.db_path)?;
    let rt = build_tokio_runtime(0)?;
    let engine = Arc::new(Engine::from_config(cfg, db)?);
    let normalized_msg = normalize_exec_msg(&raw_msg);

    let res = rt.block_on(async move {
        let res = engine
            .execute(Request {
                qq,
                group,
                msg: normalized_msg,
                trusted_cli: true,
                ..Default::default()
            })
            .await;
        if let Ok(ref reply) = res {
            match reply {
                Reply::Text { text, .. } => println!("{text}"),
                Reply::Json(v) => println!("{v}"),
                Reply::Images { urls, text, .. } => {
                    for url in urls {
                        println!("{url}");
                    }
                    if !text.is_empty() {
                        println!("{text}");
                    }
                }
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), engine.shutdown()).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), engine.db().shutdown()).await;
        res.map(|_| ())
    });
    rt.shutdown_timeout(Duration::from_millis(500));
    res
}

fn cmd_serve_or_bot(cfg: Config, is_serve: bool) -> Result<()> {
    let otel_flush_budget = cfg.server.shutdown_budget().otel_flush;
    let rt = build_tokio_runtime(cfg.server.tokio_worker_threads)
        .inspect_err(|err| eprintln!("{err}"))?;
    let res = rt.block_on(async move {
        let otel_guard = otel::init_tracing(&cfg.server, cfg.server.otel_enabled);
        log_config_warnings(&cfg.warnings);

        let res = run_server_lifecycle(cfg, is_serve, otel_guard.is_enabled()).await;
        if let Err(ref err) = res {
            tracing::error!(error = %err, "rachibot exited with error");
        }
        otel_guard.shutdown_with_timeout(otel_flush_budget).await;
        res
    });
    rt.shutdown_timeout(Duration::from_millis(500));
    res
}

async fn run_server_lifecycle(cfg: Config, is_serve: bool, otel_active: bool) -> Result<()> {
    let http = HttpClients::new()?;
    let (db, schema) = Db::open_and_migrate(&cfg.db_path)?;
    db.ping()?;
    let caps = cfg.capabilities();
    let (_, is_zero_drain) = cfg.server.effective_shutdown_budget();
    let budget = cfg.server.shutdown_budget();

    if is_serve && !cfg.server.admin_user_ids.is_empty() && cfg.server.api_token.is_empty() {
        tracing::error!(
            "ADMIN_USER_IDS is configured while API_TOKEN is unset; HTTP POST / callers can spoof admin qq IDs"
        );
    }
    if is_serve && cfg.server.api_token.is_empty() {
        tracing::warn!("API_TOKEN is unset; HTTP POST / endpoint accepts unauthenticated requests");
    }
    if is_serve && cfg.telegram.configured() && cfg.telegram.webhook_secret.is_empty() {
        tracing::warn!(
            "TELEGRAM_WEBHOOK_SECRET is unset; Telegram webhook verifies bot token path only"
        );
    }
    if cfg.server.admin_user_ids.is_empty() {
        tracing::warn!("ADMIN_USER_IDS is unset; admin skill mutations use open fallback");
    }
    if is_serve && is_zero_drain {
        tracing::warn!(
            "RAILWAY_DEPLOYMENT_DRAINING_SECONDS=0; skipping HTTP graceful connection drain"
        );
    }

    tracing::info!(
        db_path = %cfg.db_path.display(),
        schema_from = schema.from_version,
        schema_to = schema.to_version,
        schema_applied = schema.applied,
        tokio_worker_threads = cfg.server.tokio_worker_threads,
        capabilities = %caps,
        otel = otel_active,
        "runtime ready"
    );

    let runtime = Runtime::with_http(cfg, db, http);
    let engine = Arc::new(Engine::new(runtime));
    let cancel = CancellationToken::new();
    edge::spawn_shutdown_listener(cancel.clone());
    engine.start_janitor(cancel.clone());
    let drain_cancel = cancel.clone();
    let drain_engine = Arc::clone(&engine);
    tokio::spawn(async move {
        drain_cancel.cancelled().await;
        drain_engine.runtime().active_memo_jobs.begin_drain();
    });

    let res = if is_serve {
        edge::http::serve_with_drain_budget(Arc::clone(&engine), cancel.clone(), budget.http_drain)
            .await
    } else {
        edge::run_bot(Arc::clone(&engine), cancel.clone()).await
    };

    cancel.cancel();
    engine.runtime().active_memo_jobs.begin_drain();
    engine.begin_shutdown();
    if tokio::time::timeout(
        budget.task_drain,
        futures_util::future::join(
            engine.runtime().active_memo_jobs.wait_idle(),
            engine.shutdown(),
        ),
    )
    .await
    .is_err()
    {
        tracing::warn!(
            timeout_ms = u64::try_from(budget.task_drain.as_millis()).unwrap_or(u64::MAX),
            active_memo_jobs = engine.runtime().active_memo_jobs.active_count(),
            "background task drain timed out"
        );
    }
    let db_budget = if budget.db_checkpoint.is_zero() {
        Duration::from_millis(250)
    } else {
        budget.db_checkpoint
    };
    let flush_budget = Duration::from_millis(250).min(db_budget);
    if tokio::time::timeout(
        flush_budget,
        engine
            .runtime()
            .telemetry
            .flush_to_db(engine.db(), rb_core::time::now_unix_secs()),
    )
    .await
    .is_err()
    {
        tracing::warn!(
            timeout_ms = u64::try_from(flush_budget.as_millis()).unwrap_or(u64::MAX),
            "post-drain telemetry flush timed out"
        );
    }
    if tokio::time::timeout(db_budget, engine.db().shutdown())
        .await
        .is_err()
    {
        tracing::warn!(
            timeout_ms = u64::try_from(db_budget.as_millis()).unwrap_or(u64::MAX),
            "sqlite shutdown checkpoint timed out"
        );
    }
    let m = engine.metrics();
    tracing::info!(
        requests_total = m.requests_total,
        requests_ok = m.requests_ok,
        requests_err = m.requests_err,
        ai_turns = m.ai_turns,
        skill_turns = m.skill_turns,
        rate_limited = m.rate_limited,
        dedup_hits = m.dedup_hits,
        "rachibot shutdown complete"
    );
    res
}

fn normalize_exec_msg(raw: &str) -> String {
    let trimmed = raw.trim_start();
    let Some(after_slash) = trimmed.strip_prefix('/') else {
        return raw.to_string();
    };
    let (cmd, tail) = match after_slash.find(char::is_whitespace) {
        Some(idx) => (
            after_slash.get(..idx).unwrap_or(""),
            after_slash.get(idx..).unwrap_or("").trim_start(),
        ),
        None => (after_slash, ""),
    };
    edge::common::lower_x_slash_command(cmd, tail)
        .or_else(|| edge::common::rewrite_known_command_token(cmd, tail))
        .unwrap_or_else(|| raw.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_strips_optional_slash_x_with_whitespace() {
        assert_eq!(normalize_exec_msg("/x ping"), "ping");
        assert_eq!(normalize_exec_msg("/X ping"), "ping");
        assert_eq!(normalize_exec_msg("/x#en help"), "#en help");
        assert_eq!(normalize_exec_msg("/x   #en   help"), "#en   help");
        assert_eq!(normalize_exec_msg("/x/g hi"), "/g hi");
        assert_eq!(normalize_exec_msg("/x> hi"), "> hi");
        assert_eq!(normalize_exec_msg("/xkcd"), "xkcd");
        assert_eq!(normalize_exec_msg("/xm"), "m");
        assert_eq!(normalize_exec_msg("/xm#now url"), "#now m url");
        assert_eq!(normalize_exec_msg("/help"), "help");
        assert_eq!(normalize_exec_msg("/help#en"), "#en help");
        assert_eq!(normalize_exec_msg("/models#gemini"), "#gemini models");
        assert_eq!(normalize_exec_msg("/g hi"), "/g hi");
        assert_eq!(normalize_exec_msg("ping"), "ping");
    }

    #[test]
    fn cli_db_path_global_and_exec_flag_ordering() {
        let default = PathBuf::from("data/rachibot.db");
        assert_eq!(resolve_db_path(None, default.clone()), default);
        assert_eq!(
            resolve_db_path(Some(String::new()), default.clone()),
            default
        );
        assert_eq!(
            resolve_db_path(Some("   ".to_string()), default.clone()),
            default
        );
        assert_eq!(
            resolve_db_path(Some("/tmp/custom.db".to_string()), default),
            PathBuf::from("/tmp/custom.db")
        );
        assert!(Cli::try_parse_from(["rachibot", "migrate", "--db-path", ""]).is_ok());
        assert!(Cli::try_parse_from(["rachibot", "serve", "--db-path", "/tmp/a.db"]).is_ok());
        assert!(
            Cli::try_parse_from(["rachibot", "doctor", "--json", "--strict", "--integrity"])
                .is_ok()
        );

        let parsed =
            Cli::try_parse_from(["rachibot", "exec", "del", "/g", "--db-path", "/tmp/test.db"])
                .unwrap();
        assert_eq!(parsed.db_path.as_deref(), Some("/tmp/test.db"));
        match parsed.command {
            Command::Exec { msg, .. } => assert_eq!(msg, vec!["del", "/g"]),
            _ => panic!("expected Exec"),
        }

        let b1 = rb_infra::config::ServerConfig {
            railway_draining_secs: Some(1),
            ..Default::default()
        }
        .shutdown_budget();
        assert_eq!(b1.http_drain, Duration::ZERO);
        let b8 = rb_infra::config::ServerConfig {
            railway_draining_secs: Some(8),
            ..Default::default()
        }
        .shutdown_budget();
        assert_eq!(b8.http_drain, Duration::from_secs(5));
        assert_eq!(b8.task_drain, Duration::from_secs(2));
        assert_eq!(b8.db_checkpoint, Duration::from_secs(1));
    }
}
