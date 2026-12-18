//! Main production binary (`rachibot`) backed by embedded SQLite.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand};
use rachibot::{config::Config, edge, engine::Engine};
use rb_core::{DomainError, ErrorKind, Reply, Request, Result};
use rb_store::Db;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Debug, Parser)]
#[command(name = "rachibot", about = "Ultra-low-memory Rust AI & utility bot")]
struct Cli {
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
    Migrate {
        /// Target SQLite database path.
        #[arg(long)]
        db_path: Option<String>,
    },
    /// Verify SQLite readiness, schema version, and configured capabilities (never prints secrets).
    Doctor {
        /// Target SQLite database path.
        #[arg(long)]
        db_path: Option<String>,
        /// Emit structured machine-readable JSON diagnostics.
        #[arg(long)]
        json: bool,
    },
    /// Execute a single DSL/command invocation locally against SQLite and print the reply.
    Exec {
        /// Target SQLite database path.
        #[arg(long)]
        db_path: Option<String>,
        /// Caller user identifier.
        #[arg(long, default_value = "cli")]
        qq: String,
        /// Caller group identifier (empty for DM context).
        #[arg(long, default_value = "")]
        group: String,
        /// Command or prompt message (e.g. `"/x echo ok"` or `"ping"`).
        msg: String,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let cfg = Config::from_env();

    if let Err(err) = run(cli.command, cfg) {
        eprintln!("{}", err.user_message());
        tracing::error!(error = %err, "rachibot exited with error");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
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

fn run(command: Command, mut cfg: Config) -> Result<()> {
    match command {
        Command::Migrate { db_path } => {
            let _otel = rachibot::infra::otel::init_tracing(&cfg.server.log_level, false, None);
            let path = resolve_db_path(db_path, cfg.db_path);
            let (_db, report) = Db::open_and_migrate(&path)?;
            tracing::info!(
                db_path = %path.display(),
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
                path.display()
            );
            return Ok(());
        }
        Command::Doctor { db_path, json } => {
            let _otel = rachibot::infra::otel::init_tracing(&cfg.server.log_level, false, None);
            let path = resolve_db_path(db_path, cfg.db_path.clone());
            let (db_exists, schema_ver, db_stats) = match Db::open_read_only(&path)? {
                Some(db) => {
                    db.ping()?;
                    let ver = db.schema_version()?;
                    let st = db.stats()?;
                    (true, ver, st)
                }
                None => (false, 0, rb_store::DbStats::default()),
            };
            let db_kib = (db_stats.page_size.saturating_mul(db_stats.page_count)) / 1024;
            let caps = cfg.capabilities();
            if json {
                #[derive(Serialize)]
                struct DoctorReport<'a> {
                    db_path: String,
                    db_exists: bool,
                    schema_version: u32,
                    size_kib: u64,
                    storage: rb_store::DbStats,
                    capabilities: &'a rachibot::config::CapabilitySummary,
                }
                let out = serde_json::to_string_pretty(&DoctorReport {
                    db_path: path.display().to_string(),
                    db_exists,
                    schema_version: schema_ver,
                    size_kib: db_kib,
                    storage: db_stats,
                    capabilities: &caps,
                })
                .map_err(|e| {
                    DomainError::wrap(ErrorKind::Internal, format!("encode doctor json: {e}"), e)
                })?;
                println!("{out}");
            } else {
                println!(
                    "rachibot doctor\ndb_path: {} (exists={db_exists})\nschema_version: v{schema_ver}\nstorage: entries={} revisions={} prefs={} sessions={} turns={} usage={} plugin_kv={} size_kib={} freelist_pages={}\ncapabilities: gemini={} openrouter={} opencode={} deepseek={} s3={} logs_s3={} telegram={} discord={} memos={} fuzzy_match={} cer={} aliyun={} api_auth={} otel={}",
                    path.display(),
                    db_stats.entries,
                    db_stats.revisions,
                    db_stats.user_prefs,
                    db_stats.sessions,
                    db_stats.session_turns,
                    db_stats.session_usage,
                    db_stats.plugin_kv,
                    db_kib,
                    db_stats.freelist_count,
                    caps.gemini,
                    caps.openrouter,
                    caps.opencode,
                    caps.deepseek,
                    caps.s3,
                    caps.logs_s3,
                    caps.telegram,
                    caps.discord,
                    caps.memos,
                    caps.fuzzy_match,
                    caps.cer,
                    caps.aliyun,
                    caps.api_auth,
                    caps.otel,
                );
            }
            return Ok(());
        }
        Command::Exec {
            db_path,
            qq,
            group,
            msg,
        } => {
            let _otel = rachibot::infra::otel::init_tracing(&cfg.server.log_level, false, None);
            cfg.db_path = resolve_db_path(db_path, cfg.db_path);
            let (db, _) = Db::open_and_migrate(&cfg.db_path)?;
            let rt = build_tokio_runtime(0)?;
            let engine = Arc::new(Engine::from_config(cfg, db)?);
            let normalized_msg = normalize_exec_msg(&msg);
            return rt.block_on(async move {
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
                        Reply::Images { urls, text } => {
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
        }
        Command::Serve | Command::Bot => {}
    }

    let worker_threads = cfg.server.tokio_worker_threads;
    let rt = build_tokio_runtime(worker_threads)?;
    rt.block_on(async move {
        let otel_http = cfg
            .server
            .otel_enabled
            .then(rachibot::infra::build_otel_client)
            .transpose()?;
        let otel = rachibot::infra::otel::init_tracing(
            &cfg.server.log_level,
            cfg.server.otel_enabled,
            otel_http,
        );
        let http = rachibot::infra::HttpClients::new()?;
        let (db, schema) = Db::open_and_migrate(&cfg.db_path)?;
        db.ping()?;
        let caps = cfg.capabilities();
        let (total_drain, is_zero_drain) = cfg.server.effective_shutdown_budget();
        let post_http_reserve = Duration::from_secs(2);
        let http_drain = if is_zero_drain {
            Duration::ZERO
        } else {
            total_drain.saturating_sub(post_http_reserve)
        };
        let post_http_budget = total_drain
            .saturating_sub(http_drain)
            .max(post_http_reserve);

        if matches!(command, Command::Serve) && cfg.server.api_token.is_empty() {
            tracing::warn!(
                "API_TOKEN is unset; HTTP POST / endpoint accepts unauthenticated requests"
            );
        }
        if matches!(command, Command::Serve)
            && cfg.telegram.configured()
            && cfg.telegram.webhook_secret.is_empty()
        {
            tracing::warn!(
                "TELEGRAM_WEBHOOK_SECRET is unset; Telegram webhook verifies bot token path only"
            );
        }
        if cfg.server.admin_user_ids.is_empty() {
            tracing::warn!("ADMIN_USER_IDS is unset; admin skill mutations use open fallback");
        }
        if matches!(command, Command::Serve) && is_zero_drain {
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
            gemini = caps.gemini,
            openrouter = caps.openrouter,
            opencode = caps.opencode,
            deepseek = caps.deepseek,
            s3 = caps.s3,
            logs_s3 = caps.logs_s3,
            telegram = caps.telegram,
            discord = caps.discord,
            memos = caps.memos,
            fuzzy_match = caps.fuzzy_match,
            cer = caps.cer,
            aliyun = caps.aliyun,
            api_auth = caps.api_auth,
            otel = otel.is_enabled(),
            "runtime ready"
        );

        let runtime = rachibot::infra::Runtime::try_with_http(cfg, db, http)?;
        let engine = Arc::new(Engine::new(runtime));
        let cancel = CancellationToken::new();
        edge::spawn_shutdown_listener(cancel.clone());
        engine.start_janitor(cancel.clone());

        let res = match command {
            Command::Serve => {
                edge::http::serve_with_drain_budget(Arc::clone(&engine), cancel.clone(), http_drain)
                    .await
            }
            Command::Bot => edge::run_bot(Arc::clone(&engine), cancel.clone()).await,
            Command::Migrate { .. } | Command::Doctor { .. } | Command::Exec { .. } => Ok(()),
        };
        cancel.cancel();
        engine.runtime().active_memo_jobs.begin_drain();
        let shutdown_deadline = tokio::time::Instant::now() + post_http_budget;
        let _ = tokio::time::timeout_at(
            shutdown_deadline,
            futures_util::future::join(
                engine.runtime().active_memo_jobs.wait_idle(),
                engine.shutdown(),
            ),
        )
        .await;
        let db_budget = shutdown_deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .max(Duration::from_secs(1));
        let _ = tokio::time::timeout(db_budget, engine.db().shutdown()).await;
        otel.shutdown().await;
        res
    })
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
    rachibot::edge::common::lower_x_slash_command(cmd, tail)
        .or_else(|| rachibot::edge::common::rewrite_known_command_token(cmd, tail))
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
    fn cli_db_path_ignores_empty_override() {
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
        assert!(Cli::try_parse_from(["rachibot", "doctor", "--json"]).is_ok());
    }
}
