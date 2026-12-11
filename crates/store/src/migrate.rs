//! Built-in transactional `PRAGMA user_version` schema migrations & atomic bulk import.

use rb_core::{DomainError, Locale, Result};
use rusqlite::{Connection, TransactionBehavior, params};

use crate::entries::{Entry, EntryKind, EntryRevision};
use crate::prefs::UserPref;
use crate::sessions::UsageSummary;
use crate::{Db, sqlite_err};

const SCHEMA_V1_SQL: &str = include_str!("schema.sql");

/// Versioned schema migrations applied in ascending order via `PRAGMA user_version`.
pub(crate) const MIGRATIONS: &[(u32, &str)] = &[(1, SCHEMA_V1_SQL)];

/// Latest embedded SQLite schema version (`PRAGMA user_version`).
pub const LATEST_SCHEMA_VERSION: u32 = 1;

/// Summary returned by [`Db::open_and_migrate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaMigrationReport {
    pub from_version: u32,
    pub to_version: u32,
    pub applied: usize,
}

/// Migration row types for atomic bulk import (`rachibot-migrate`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MigrationSnapshot {
    pub meta: Vec<(String, String)>,
    pub entries: Vec<Entry>,
    pub revisions: Vec<(EntryKind, String, EntryRevision)>,
    pub user_prefs: Vec<(String, String, UserPref)>,
    /// `(user_id, group_id, messages_json, expires_at)` tuples grouped into normalized `sessions` + `session_turns`.
    pub session_turns: Vec<(String, String, String, i64)>,
    /// `(user_id, group_id, summary, expires_at)` tuples.
    pub session_usage: Vec<(String, String, UsageSummary, i64)>,
    /// `(ns, scope, key, value, updated_at, expires_at)` rows imported into `plugin_kv`.
    pub plugin_kv: Vec<(String, String, String, String, i64, Option<i64>)>,
}

/// Counts of rows imported by [`Db::import_snapshot`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportStats {
    pub meta: usize,
    pub entries: usize,
    pub revisions: usize,
    pub user_prefs: usize,
    pub session_turns: usize,
    pub session_usage: usize,
    pub plugin_kv: usize,
}

pub(crate) fn run_schema_migrations(conn: &mut Connection) -> Result<SchemaMigrationReport> {
    let from_version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
        .map_err(sqlite_err("read sqlite user_version"))?;
    if from_version > LATEST_SCHEMA_VERSION {
        return Err(DomainError::unavailable(format!(
            "sqlite schema version {from_version} is newer than supported v{LATEST_SCHEMA_VERSION}"
        )));
    }
    let mut to_version = from_version;
    let mut applied = 0usize;
    for &(version, sql) in MIGRATIONS {
        if version <= to_version {
            continue;
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_err("begin schema migration transaction"))?;
        tx.execute_batch(sql)
            .map_err(sqlite_err("apply sqlite schema migration"))?;
        tx.pragma_update(None, "user_version", version)
            .map_err(sqlite_err("update sqlite user_version"))?;
        tx.commit().map_err(sqlite_err("commit schema migration"))?;
        to_version = version;
        applied += 1;
    }
    Ok(SchemaMigrationReport {
        from_version,
        to_version,
        applied,
    })
}

impl Db {
    /// Atomically imports a full [`MigrationSnapshot`] into SQLite (used by `rachibot-migrate`).
    pub fn import_snapshot(&self, snap: &MigrationSnapshot) -> Result<ImportStats> {
        let stats = self.with_write(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sqlite_err("begin import_snapshot"))?;
            let mut stats = ImportStats::default();

            if !snap.meta.is_empty() {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO meta (key, value) VALUES (?1, ?2)
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    )
                    .map_err(sqlite_err("prepare import meta"))?;
                for (k, v) in &snap.meta {
                    stmt.execute(params![k, v])
                        .map_err(sqlite_err("import meta"))?;
                    stats.meta += 1;
                }
            }

            if !snap.entries.is_empty() {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO entries (kind, name, value, updated_by, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT(kind, name) DO UPDATE SET
                           value      = excluded.value,
                           updated_by = excluded.updated_by,
                           updated_at = excluded.updated_at",
                    )
                    .map_err(sqlite_err("prepare import entries"))?;
                for entry in &snap.entries {
                    stmt.execute(params![
                        entry.kind.as_str(),
                        entry.name,
                        entry.value,
                        entry.updated_by,
                        entry.updated_at,
                    ])
                    .map_err(sqlite_err("import entries"))?;
                    stats.entries += 1;
                }
            }

            if !snap.revisions.is_empty() {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO entry_revisions (kind, name, value, updated_by, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                    )
                    .map_err(sqlite_err("prepare import entry_revisions"))?;
                for (kind, name, rev) in &snap.revisions {
                    stmt.execute(params![
                        kind.as_str(),
                        name,
                        rev.value,
                        rev.updated_by,
                        rev.updated_at,
                    ])
                    .map_err(sqlite_err("import entry_revisions"))?;
                    stats.revisions += 1;
                }
            }

            if !snap.user_prefs.is_empty() {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO user_prefs (user_id, scope, context_enabled, cheerio_enabled, context_len, lang, extra_json)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                         ON CONFLICT(user_id, scope) DO UPDATE SET
                           context_enabled = excluded.context_enabled,
                           cheerio_enabled = excluded.cheerio_enabled,
                           context_len     = excluded.context_len,
                           lang            = excluded.lang,
                           extra_json      = excluded.extra_json",
                    )
                    .map_err(sqlite_err("prepare import user_prefs"))?;
                for (user_id, raw_scope, pref) in &snap.user_prefs {
                    let scope = if raw_scope.is_empty() {
                        "global"
                    } else {
                        raw_scope.as_str()
                    };
                    let extra_json = pref.extra_json()?;
                    stmt.execute(params![
                        user_id,
                        scope,
                        pref.context_enabled.map(i64::from),
                        pref.cheerio_enabled.map(i64::from),
                        pref.context_len.map(i64::from),
                        pref.lang.map(Locale::as_str),
                        extra_json,
                    ])
                    .map_err(sqlite_err("import user_prefs"))?;
                    stats.user_prefs += 1;
                }
            }

            if !snap.session_turns.is_empty() {
                let mut parent_stmt = tx
                    .prepare(
                        "INSERT INTO sessions (user_id, group_id, thread, expires_at, updated_at)
                         VALUES (?1, ?2, '', ?3, ?3)
                         ON CONFLICT(user_id, group_id, thread) DO UPDATE SET
                           expires_at = MAX(sessions.expires_at, excluded.expires_at),
                           updated_at = MAX(sessions.updated_at, excluded.updated_at)
                         RETURNING id",
                    )
                    .map_err(sqlite_err("prepare import session parent"))?;
                let mut turn_stmt = tx
                    .prepare(
                        "INSERT INTO session_turns (session_id, messages_json, created_at)
                         VALUES (?1, ?2, ?3)",
                    )
                    .map_err(sqlite_err("prepare import session_turns"))?;
                for (user_id, group_id, messages_json, expires_at) in &snap.session_turns {
                    let session_id: i64 = parent_stmt
                        .query_row(params![user_id, group_id, expires_at], |row| row.get(0))
                        .map_err(sqlite_err("import session parent"))?;
                    turn_stmt
                        .execute(params![session_id, messages_json, expires_at])
                        .map_err(sqlite_err("import session_turns"))?;
                    stats.session_turns += 1;
                }
            }

            if !snap.session_usage.is_empty() {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO session_usage (
                             user_id, group_id, last_model, last_in, last_out, last_reasoning, last_total, last_cost,
                             total_calls, total_in, total_out, total_cost, updated_at, expires_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                         ON CONFLICT(user_id, group_id) DO UPDATE SET
                           last_model     = excluded.last_model,
                           last_in        = excluded.last_in,
                           last_out       = excluded.last_out,
                           last_reasoning = excluded.last_reasoning,
                           last_total     = excluded.last_total,
                           last_cost      = excluded.last_cost,
                           total_calls    = excluded.total_calls,
                           total_in       = excluded.total_in,
                           total_out      = excluded.total_out,
                           total_cost     = excluded.total_cost,
                           updated_at     = excluded.updated_at,
                           expires_at     = excluded.expires_at",
                    )
                    .map_err(sqlite_err("prepare import session_usage"))?;
                for (user_id, group_id, u, expires_at) in &snap.session_usage {
                    stmt.execute(params![
                        user_id,
                        group_id,
                        u.last_model,
                        i64::try_from(u.last_in).unwrap_or(i64::MAX),
                        i64::try_from(u.last_out).unwrap_or(i64::MAX),
                        i64::try_from(u.last_reasoning).unwrap_or(i64::MAX),
                        i64::try_from(u.last_total).unwrap_or(i64::MAX),
                        u.last_cost,
                        i64::try_from(u.total_calls).unwrap_or(i64::MAX),
                        i64::try_from(u.total_in).unwrap_or(i64::MAX),
                        i64::try_from(u.total_out).unwrap_or(i64::MAX),
                        u.total_cost,
                        u.updated_at,
                        expires_at,
                    ])
                    .map_err(sqlite_err("import session_usage"))?;
                    stats.session_usage += 1;
                }
            }

            if !snap.plugin_kv.is_empty() {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO plugin_kv (ns, scope, key, value, updated_at, expires_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                         ON CONFLICT(ns, scope, key) DO UPDATE SET
                           value      = excluded.value,
                           updated_at = excluded.updated_at,
                           expires_at = excluded.expires_at",
                    )
                    .map_err(sqlite_err("prepare import plugin_kv"))?;
                for (ns, scope, key, value, updated_at, expires_at) in &snap.plugin_kv {
                    stmt.execute(params![ns, scope, key, value, updated_at, expires_at])
                        .map_err(sqlite_err("import plugin_kv"))?;
                    stats.plugin_kv += 1;
                }
            }

            tx.commit().map_err(sqlite_err("commit import_snapshot"))?;
            Ok(stats)
        })?;
        self.caches.clear_all();
        Ok(stats)
    }
}
