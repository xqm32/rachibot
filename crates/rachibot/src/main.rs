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

    match run(cli.command, cfg, db_path) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{}", err.user_message());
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
        Command::Doctor { json, strict } => cmd_doctor(&cfg, json, strict),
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
    storage: DbStats,
    capabilities: &'a CapabilitySummary,
    config_warnings: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn inspect_db(path: &Path) -> (bool, bool, u32, DbStats, Option<String>) {
    let opened = match Db::open_read_only(path) {
        Ok(Some(db)) => db,
        Ok(None) => return (false, true, 0, DbStats::default(), None),
        Err(err) => return (true, false, 0, DbStats::default(), Some(err.to_string())),
    };
    if let Err(err) = opened.ping() {
        return (true, false, 0, DbStats::default(), Some(err.to_string()));
    }
    let ver = match opened.schema_version() {
        Ok(v) => v,
        Err(err) => return (true, false, 0, DbStats::default(), Some(err.to_string())),
    };
    if ver < LATEST_SCHEMA_VERSION {
        return (true, true, ver, DbStats::default(), None);
    }
    match opened.stats() {
        Ok(st) => (true, true, ver, st, None),
        Err(err) => (true, false, ver, DbStats::default(), Some(err.to_string())),
    }
}

fn cmd_doctor(cfg: &Config, json: bool, strict: bool) -> Result<()> {
    let _otel = otel::init_tracing(&cfg.server, false);
    let (db_exists, db_ok, schema_ver, db_stats, error) = inspect_db(&cfg.db_path);
    let pending_migrations = LATEST_SCHEMA_VERSION.saturating_sub(schema_ver);
    let healthy = db_ok && (!strict || (db_exists && pending_migrations == 0));
    let db_kib = (db_stats.page_size.saturating_mul(db_stats.page_count)) / 1024;
    let caps = cfg.capabilities();

    if json {
        let out = serde_json::to_string_pretty(&DoctorReport {
            db_path: cfg.db_path.display().to_string(),
            db_exists,
            healthy,
            schema_version: schema_ver,
            latest_schema_version: LATEST_SCHEMA_VERSION,
            pending_migrations,
            size_kib: db_kib,
            storage: db_stats,
            capabilities: &caps,
            config_warnings: &cfg.warnings,
            error: error.clone(),
        })
        .map_err(|e| {
            DomainError::wrap(ErrorKind::Internal, format!("encode doctor json: {e}"), e)
        })?;
        println!("{out}");
    } else {
        println!(
            "rachibot doctor\ndb_path: {} (exists={db_exists} healthy={healthy})\nschema_version: v{schema_ver} (latest=v{LATEST_SCHEMA_VERSION} pending={pending_migrations})\nstorage: entries={} revisions={} prefs={} sessions={} turns={} usage={} plugin_kv={} size_kib={} freelist_pages={}\ncapabilities: {caps}",
            cfg.db_path.display(),
            db_stats.entries,
            db_stats.revisions,
            db_stats.user_prefs,
            db_stats.sessions,
            db_stats.session_turns,
            db_stats.session_usage,
            db_stats.plugin_kv,
            db_kib,
            db_stats.freelist_count,
        );
        if !cfg.warnings.is_empty() {
            println!("warnings: {}", cfg.warnings.join("; "));
        }
        if let Some(ref err_msg) = error {
            println!("error: {err_msg}");
        }
    }

    if !db_ok || (strict && !healthy) {
        return Err(DomainError::unavailable(
            error.unwrap_or_else(|| "database readiness check failed".to_string()),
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

    rt.block_on(async move {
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
    })
}

fn compute_shutdown_budgets(total_drain: Duration, is_zero_drain: bool) -> (Duration, Duration) {
    if is_zero_drain {
        return (Duration::ZERO, Duration::from_secs(2));
    }
    let post_http_reserve = Duration::from_secs(2).min(total_drain);
    let http_drain = total_drain.saturating_sub(post_http_reserve);
    let post_http_budget = total_drain.saturating_sub(http_drain);
    (http_drain, post_http_budget)
}

fn cmd_serve_or_bot(cfg: Config, is_serve: bool) -> Result<()> {
    let rt = build_tokio_runtime(cfg.server.tokio_worker_threads)?;
    rt.block_on(async move {
        let otel_guard = otel::init_tracing(&cfg.server, cfg.server.otel_enabled);
        log_config_warnings(&cfg.warnings);

        let res = run_server_lifecycle(cfg, is_serve, otel_guard.is_enabled()).await;
        if let Err(ref err) = res {
            tracing::error!(error = %err, "rachibot exited with error");
        }
        otel_guard.shutdown().await;
        res
    })
}

async fn run_server_lifecycle(cfg: Config, is_serve: bool, otel_active: bool) -> Result<()> {
    let http = HttpClients::new()?;
    let (db, schema) = Db::open_and_migrate(&cfg.db_path)?;
    db.ping()?;
    let caps = cfg.capabilities();
    let (total_drain, is_zero_drain) = cfg.server.effective_shutdown_budget();
    let (http_drain, post_http_budget) = compute_shutdown_budgets(total_drain, is_zero_drain);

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
        edge::http::serve_with_drain_budget(Arc::clone(&engine), cancel.clone(), http_drain).await
    } else {
        edge::run_bot(Arc::clone(&engine), cancel.clone()).await
    };

    cancel.cancel();
    engine.runtime().active_memo_jobs.begin_drain();
    engine.begin_shutdown();
    let shutdown_deadline = tokio::time::Instant::now() + post_http_budget;
    let db_reserve = Duration::from_secs(1).min(post_http_budget);
    let task_budget = post_http_budget.saturating_sub(db_reserve);
    let _ = tokio::time::timeout(
        task_budget,
        futures_util::future::join(
            engine.runtime().active_memo_jobs.wait_idle(),
            engine.shutdown(),
        ),
    )
    .await;
    let db_budget = shutdown_deadline.saturating_duration_since(tokio::time::Instant::now());
    let _ = tokio::time::timeout(
        if db_budget.is_zero() {
            Duration::from_millis(250)
        } else {
            db_budget
        },
        engine.db().shutdown(),
    )
    .await;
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
#[allow(clippy::unwrap_used)]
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
        assert!(Cli::try_parse_from(["rachibot", "doctor", "--json", "--strict"]).is_ok());

        let parsed =
            Cli::try_parse_from(["rachibot", "exec", "del", "/g", "--db-path", "/tmp/test.db"])
                .unwrap();
        assert_eq!(parsed.db_path.as_deref(), Some("/tmp/test.db"));
        match parsed.command {
            Command::Exec { msg, .. } => assert_eq!(msg, vec!["del", "/g"]),
            _ => panic!("expected Exec"),
        }

        assert_eq!(
            compute_shutdown_budgets(Duration::from_secs(1), false),
            (Duration::ZERO, Duration::from_secs(1))
        );
        assert_eq!(
            compute_shutdown_budgets(Duration::from_secs(8), false),
            (Duration::from_secs(6), Duration::from_secs(2))
        );
    }
}
