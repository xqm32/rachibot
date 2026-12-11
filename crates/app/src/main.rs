//! Main production binary (`rachibot`) with zero Redis dependencies.

use std::env;
use std::io::IsTerminal;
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
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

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
    /// Start the HTTP server (QQ fixed protocol, curl SSE, Memos & Telegram webhooks).
    Serve,
    /// Start the Telegram long-polling bot.
    Bot,
    /// Apply embedded SQLite schema migrations (`PRAGMA user_version`) and exit.
    Migrate {
        /// Target SQLite database path.
        #[arg(long, env = "DB_PATH")]
        db_path: Option<PathBuf>,
    },
    /// Verify SQLite readiness, schema version, and configured capabilities (never prints secrets).
    Doctor {
        /// Target SQLite database path.
        #[arg(long, env = "DB_PATH")]
        db_path: Option<PathBuf>,
        /// Emit structured machine-readable JSON diagnostics.
        #[arg(long)]
        json: bool,
    },
    /// Execute a single DSL/command invocation locally against SQLite and print the reply.
    Exec {
        /// Target SQLite database path.
        #[arg(long, env = "DB_PATH")]
        db_path: Option<PathBuf>,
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
    init_tracing(&cfg.server.log_level);

    if let Err(err) = run(cli.command, cfg) {
        eprintln!("{}", err.user_message());
        tracing::error!(error = %err, "rachibot exited with error");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn init_tracing(log_level: &str) {
    let targets = log_level
        .trim()
        .parse::<Targets>()
        .unwrap_or_else(|_| Targets::new().with_default(tracing::Level::INFO));
    let mode = env::var("LOG_FORMAT").unwrap_or_default();
    let use_json = if mode.trim().eq_ignore_ascii_case("json") {
        true
    } else if mode.trim().eq_ignore_ascii_case("pretty") {
        false
    } else {
        !std::io::stderr().is_terminal()
    };

    if use_json {
        tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .json()
                    .with_current_span(false)
                    .with_writer(std::io::stderr),
            )
            .with(targets)
            .init();
    } else {
        tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .compact()
                    .with_ansi(false)
                    .with_target(false)
                    .with_writer(std::io::stderr),
            )
            .with(targets)
            .init();
    }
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
        .max_blocking_threads(4)
        .thread_stack_size(512 * 1024)
        .build()
        .map_err(|e| DomainError::wrap(ErrorKind::Internal, format!("build tokio runtime: {e}"), e))
}

fn run(command: Command, mut cfg: Config) -> Result<()> {
    match command {
        Command::Migrate { db_path } => {
            let path = db_path.unwrap_or(cfg.db_path);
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
            let path = db_path.unwrap_or_else(|| cfg.db_path.clone());
            let (db, report) = Db::open_and_migrate(&path)?;
            db.ping()?;
            let schema_ver = db.schema_version()?;
            let db_stats = db.stats()?;
            let db_kib = (db_stats.page_size.saturating_mul(db_stats.page_count)) / 1024;
            let caps = cfg.capabilities();
            if json {
                #[derive(Serialize)]
                struct DoctorReport<'a> {
                    db_path: String,
                    schema_version: u32,
                    migrated_from: u32,
                    migrated_to: u32,
                    size_kib: u64,
                    storage: rb_store::DbStats,
                    capabilities: &'a rachibot::config::CapabilitySummary,
                }
                let out = serde_json::to_string_pretty(&DoctorReport {
                    db_path: path.display().to_string(),
                    schema_version: schema_ver,
                    migrated_from: report.from_version,
                    migrated_to: report.to_version,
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
                    "rachibot doctor\ndb_path: {}\nschema_version: v{schema_ver} (migrated v{} -> v{})\nstorage: entries={} revisions={} prefs={} sessions={} turns={} usage={} plugin_kv={} size_kib={} freelist_pages={}\ncapabilities: gemini={} openrouter={} opencode={} s3={} logs_s3={} telegram={} memos={} fuzzy_match={} cer={} aliyun={} api_auth={}",
                    path.display(),
                    report.from_version,
                    report.to_version,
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
                    caps.s3,
                    caps.logs_s3,
                    caps.telegram,
                    caps.memos,
                    caps.fuzzy_match,
                    caps.cer,
                    caps.aliyun,
                    caps.api_auth,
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
            if let Some(p) = db_path {
                cfg.db_path = p;
            }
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
                        ..Default::default()
                    })
                    .await;
                let _ = tokio::time::timeout(Duration::from_secs(5), engine.shutdown()).await;
                let reply = res?;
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
                Ok(())
            });
        }
        Command::Serve | Command::Bot => {}
    }

    let (db, schema) = Db::open_and_migrate(&cfg.db_path)?;
    db.ping()?;
    let caps = cfg.capabilities();
    tracing::info!(
        db_path = %cfg.db_path.display(),
        schema_from = schema.from_version,
        schema_to = schema.to_version,
        schema_applied = schema.applied,
        tokio_worker_threads = cfg.server.tokio_worker_threads,
        gemini = caps.gemini,
        openrouter = caps.openrouter,
        opencode = caps.opencode,
        s3 = caps.s3,
        logs_s3 = caps.logs_s3,
        telegram = caps.telegram,
        memos = caps.memos,
        fuzzy_match = caps.fuzzy_match,
        aliyun = caps.aliyun,
        api_auth = caps.api_auth,
        "runtime ready"
    );

    let worker_threads = cfg.server.tokio_worker_threads;
    let rt = build_tokio_runtime(worker_threads)?;
    let engine = Arc::new(Engine::from_config(cfg, db)?);
    rt.block_on(async move {
        let cancel = CancellationToken::new();
        edge::spawn_shutdown_listener(cancel.clone());
        engine.start_janitor(cancel.clone());

        let res = match command {
            Command::Serve => edge::serve(Arc::clone(&engine), cancel.clone()).await,
            Command::Bot => edge::run_bot(Arc::clone(&engine), cancel.clone()).await,
            Command::Migrate { .. } | Command::Doctor { .. } | Command::Exec { .. } => Ok(()),
        };
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(10), engine.shutdown()).await;
        res
    })
}

fn normalize_exec_msg(raw: &str) -> String {
    raw.strip_prefix("/x")
        .map_or(raw, str::trim_start)
        .to_string()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn exec_strips_optional_slash_x_with_whitespace() {
        assert_eq!(normalize_exec_msg("/x ping"), "ping");
        assert_eq!(normalize_exec_msg("/x#en help"), "#en help");
        assert_eq!(normalize_exec_msg("/x   #en   help"), "#en   help");
        assert_eq!(normalize_exec_msg("ping"), "ping");
    }
}
