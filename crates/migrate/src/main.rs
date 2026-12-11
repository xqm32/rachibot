//! Standalone one-shot Redis `rb:v2:*` -> SQLite migration CLI.

use std::collections::{HashMap, HashSet};
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use rachibot_migrate::{
    MigrationRecord, ParsedV2Key, is_already_migrated, parse_v2_key, run_migration,
};
use rb_store::Db;
use redis::Commands;

#[derive(Debug, Parser)]
#[command(
    name = "rachibot-migrate",
    about = "One-shot offline migration from Redis rb:v2:* keys into rachibot SQLite"
)]
struct Args {
    /// Redis connection URL (falls back to `REDIS_URL`, `REDIS_PRIVATE_URL`, `VALKEY_URL`).
    #[arg(long)]
    redis_url: Option<String>,

    /// Target SQLite database path.
    #[arg(long, env = "DB_PATH", default_value = "./data/rachibot.db")]
    db_path: PathBuf,

    /// Scan and report without writing to SQLite.
    #[arg(long)]
    dry_run: bool,

    /// Skip ephemeral context history and logs cache keys.
    #[arg(long)]
    skip_ephemeral: bool,

    /// Exit 0 immediately if SQLite `meta.migrated_from_redis` is already set or no Redis URL is configured.
    #[arg(long)]
    skip_if_migrated: bool,
}

fn main() -> ExitCode {
    let args = Args::parse();
    match run(&args) {
        Ok(report_text) => {
            println!("{report_text}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn resolve_redis_url(cli_arg: Option<&str>) -> Option<String> {
    if let Some(u) = cli_arg.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(strip_family_query(u));
    }
    for key in ["REDIS_URL", "REDIS_PRIVATE_URL", "VALKEY_URL"] {
        if let Ok(val) = env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(strip_family_query(trimmed));
            }
        }
    }
    None
}

fn strip_family_query(raw: &str) -> String {
    let Some((base, query)) = raw.split_once('?') else {
        return raw.to_string();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|kv| !kv.is_empty() && !kv.starts_with("family="))
        .collect();
    if kept.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", kept.join("&"))
    }
}

fn run(args: &Args) -> Result<String, String> {
    let existing_db = if args.dry_run {
        None
    } else {
        let (db, schema) = Db::open_and_migrate(&args.db_path).map_err(|e| e.to_string())?;
        if args.skip_if_migrated && is_already_migrated(&db).map_err(|e| e.to_string())? {
            return Ok(format!(
                "rachibot-migrate: schema v{}->v{} (applied {}), already migrated; skipping redis",
                schema.from_version, schema.to_version, schema.applied
            ));
        }
        if args.skip_if_migrated && resolve_redis_url(args.redis_url.as_deref()).is_none() {
            return Ok(format!(
                "rachibot-migrate: schema v{}->v{} (applied {}), no Redis URL configured; skipping redis",
                schema.from_version, schema.to_version, schema.applied
            ));
        }
        Some(db)
    };

    let redis_url = resolve_redis_url(args.redis_url.as_deref())
        .unwrap_or_else(|| "redis://localhost:6379".to_string());

    let client =
        redis::Client::open(redis_url.as_str()).map_err(|e| format!("invalid redis url: {e}"))?;
    let mut con = client
        .get_connection()
        .map_err(|e| format!("connect to redis: {e}"))?;

    let mut keys = scan_v2_keys(&mut con)?;
    keys.sort();

    let mut records = Vec::with_capacity(keys.len());
    for key in keys {
        records.push(fetch_record(&mut con, &key)?);
    }

    let now_unix = rb_core::time::now_unix_secs();

    let report = run_migration(
        existing_db.as_ref(),
        records,
        args.dry_run,
        args.skip_ephemeral,
        now_unix,
    )
    .map_err(|e| e.to_string())?;
    Ok(report.format())
}

fn scan_v2_keys(con: &mut redis::Connection) -> Result<Vec<String>, String> {
    const MAX_SCAN_KEYS: usize = 200_000;
    let mut cursor: u64 = 0;
    let mut seen = HashSet::new();
    loop {
        let (next_cursor, batch): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg("rb:v2:*")
            .arg("COUNT")
            .arg(256)
            .query(con)
            .map_err(|e| format!("redis SCAN failed: {e}"))?;
        if seen.len() + batch.len() > MAX_SCAN_KEYS {
            return Err(format!("redis scan exceeded {MAX_SCAN_KEYS} keys"));
        }
        seen.extend(batch);
        cursor = next_cursor;
        if cursor == 0 {
            break;
        }
    }
    Ok(seen.into_iter().collect())
}

fn fetch_ttl(con: &mut redis::Connection, key: &str) -> Result<Option<i64>, String> {
    let raw: i64 = con
        .ttl(key)
        .map_err(|e| format!("redis TTL {key} failed: {e}"))?;
    match raw {
        -1 => Ok(None),
        -2 | 0 => Ok(Some(0)),
        pos if pos > 0 => Ok(Some(pos)),
        _ => Ok(None),
    }
}

fn fetch_record(con: &mut redis::Connection, key: &str) -> Result<MigrationRecord, String> {
    match parse_v2_key(key) {
        ParsedV2Key::Meta => {
            let fields: HashMap<String, String> = con
                .hgetall(key)
                .map_err(|e| format!("redis HGETALL {key}: {e}"))?;
            Ok(MigrationRecord::Meta(fields))
        }
        ParsedV2Key::Entry { kind, name } => {
            let value: Option<String> =
                con.get(key).map_err(|e| format!("redis GET {key}: {e}"))?;
            Ok(match value {
                Some(v) => MigrationRecord::Entry {
                    kind,
                    name,
                    value: v,
                },
                None => MigrationRecord::Unknown(key.to_string()),
            })
        }
        ParsedV2Key::Audit { kind, name } => {
            let items: Vec<String> = con
                .lrange(key, 0, -1)
                .map_err(|e| format!("redis LRANGE {key}: {e}"))?;
            Ok(MigrationRecord::Audit { kind, name, items })
        }
        ParsedV2Key::Pref { qq, scope } => {
            let fields: HashMap<String, String> = con
                .hgetall(key)
                .map_err(|e| format!("redis HGETALL {key}: {e}"))?;
            Ok(MigrationRecord::Pref { qq, scope, fields })
        }
        ParsedV2Key::Context { qq, grp } => {
            let ttl_secs = fetch_ttl(con, key)?;
            let items: Vec<String> = con
                .lrange(key, 0, -1)
                .map_err(|e| format!("redis LRANGE {key}: {e}"))?;
            Ok(MigrationRecord::Context {
                qq,
                grp,
                items,
                ttl_secs,
            })
        }
        ParsedV2Key::Usage { qq, grp } => {
            let ttl_secs = fetch_ttl(con, key)?;
            let fields: HashMap<String, String> = con
                .hgetall(key)
                .map_err(|e| format!("redis HGETALL {key}: {e}"))?;
            Ok(MigrationRecord::Usage {
                qq,
                grp,
                fields,
                ttl_secs,
            })
        }
        ParsedV2Key::Todo { scope } => {
            let value: Option<String> =
                con.get(key).map_err(|e| format!("redis GET {key}: {e}"))?;
            Ok(match value {
                Some(board_json) => MigrationRecord::Todo { scope, board_json },
                None => MigrationRecord::Unknown(key.to_string()),
            })
        }
        ParsedV2Key::Vote { scope } => {
            let ttl_secs = fetch_ttl(con, key)?;
            let fields: HashMap<String, String> = con
                .hgetall(key)
                .map_err(|e| format!("redis HGETALL {key}: {e}"))?;
            Ok(MigrationRecord::Vote {
                scope,
                fields,
                ttl_secs,
            })
        }
        ParsedV2Key::Quote { scope } => {
            let fields: HashMap<String, String> = con
                .hgetall(key)
                .map_err(|e| format!("redis HGETALL {key}: {e}"))?;
            Ok(MigrationRecord::Quote { scope, fields })
        }
        ParsedV2Key::Watch { qq } => {
            let value: Option<String> =
                con.get(key).map_err(|e| format!("redis GET {key}: {e}"))?;
            Ok(match value {
                Some(symbols_json) => MigrationRecord::Watch { qq, symbols_json },
                None => MigrationRecord::Unknown(key.to_string()),
            })
        }
        ParsedV2Key::LogsCache { scope } => {
            let ttl_secs = fetch_ttl(con, key)?;
            let value: Option<String> =
                con.get(key).map_err(|e| format!("redis GET {key}: {e}"))?;
            Ok(match value {
                Some(v) => MigrationRecord::LogsCache {
                    scope,
                    value: v,
                    ttl_secs,
                },
                None => MigrationRecord::Unknown(key.to_string()),
            })
        }
        ParsedV2Key::Unknown(k) => Ok(MigrationRecord::Unknown(k)),
    }
}
