//! SQLite-native, DX-first embedded storage layer (`rb-store`).
//!
//! Built on `STRICT` + `WITHOUT ROWID` SQLite tables, WAL mode, transactional
//! `PRAGMA user_version` schema migrations, and zero-cost typed domain repositories
//! (`db.entries()`, `db.prefs()`, `db.sessions()`, `db.namespace()`).

pub mod entries;
mod migrate;
pub mod plugin_kv;
pub mod prefs;
pub mod sessions;

use std::fs;
use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use rb_core::{DomainError, ErrorKind, Result};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

pub use entries::{
    EntriesRepo, Entry, EntryCounts, EntryKind, EntryRevision, RecentRevision, ResolvedChain,
    normalize_alias_name, parse_logical_key,
};
use migrate::run_schema_migrations;
pub use migrate::{LATEST_SCHEMA_VERSION, SchemaMigrationReport};
pub use plugin_kv::{KvMutation, Namespace, PluginEntry, RawNamespace, ScopeTx};
pub use prefs::{PrefsRepo, UserPref};
pub use sessions::{SessionsRepo, UsageSummary};

/// Embedded SQLite repository handle with WAL writer + read-only connections and typed sub-repos.
#[derive(Debug, Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
    read_conn: Arc<Mutex<Connection>>,
}

/// Aggregate row counts and SQLite storage page metrics returned by [`Db::stats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DbStats {
    pub entries: u64,
    pub revisions: u64,
    pub user_prefs: u64,
    pub sessions: u64,
    pub session_turns: u64,
    pub session_usage: u64,
    pub plugin_kv: u64,
    pub page_size: u64,
    pub page_count: u64,
    pub freelist_count: u64,
}

impl Db {
    /// Opens (or creates) a SQLite WAL database at `path` and applies pending schema migrations.
    pub fn open(path: &Path) -> Result<Self> {
        let (db, _) = Self::open_and_migrate(path)?;
        Ok(db)
    }

    /// Opens (or creates) a SQLite WAL database at `path`, runs versioned schema migrations,
    /// and returns both [`Db`] and a [`SchemaMigrationReport`].
    pub fn open_and_migrate(path: &Path) -> Result<(Self, SchemaMigrationReport)> {
        if path.as_os_str().is_empty() || path == Path::new(":memory:") {
            return Self::open_in_memory_and_migrate();
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                DomainError::wrap(
                    ErrorKind::Unavailable,
                    format!("create db parent dir {}: {e}", parent.display()),
                    e,
                )
            })?;
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut conn = Connection::open_with_flags(path, flags)
            .map_err(sqlite_err("open sqlite connection"))?;
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA auto_vacuum = INCREMENTAL;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA cache_size = -1024;
             PRAGMA mmap_size = 0;
             PRAGMA temp_store = MEMORY;
             PRAGMA journal_size_limit = 4194304;
             PRAGMA foreign_keys = ON;",
        )
        .map_err(sqlite_err("apply sqlite pragmas"))?;
        let report = run_schema_migrations(&mut conn)?;
        let auto_vacuum: i64 = conn
            .pragma_query_value(None, "auto_vacuum", |row| row.get(0))
            .map_err(sqlite_err("read sqlite auto_vacuum"))?;
        if auto_vacuum != 2 {
            conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;")
                .map_err(sqlite_err("enable incremental auto_vacuum via vacuum"))?;
        }
        conn.set_prepared_statement_cache_capacity(32);

        let read_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let read_conn = Connection::open_with_flags(path, read_flags)
            .map_err(sqlite_err("open read-only sqlite connection"))?;
        read_conn
            .execute_batch(
                "PRAGMA busy_timeout = 5000;
                 PRAGMA query_only = ON;
                 PRAGMA cache_size = -512;
                 PRAGMA mmap_size = 0;
                 PRAGMA temp_store = MEMORY;",
            )
            .map_err(sqlite_err("apply read-only sqlite pragmas"))?;
        read_conn.set_prepared_statement_cache_capacity(32);

        Ok((
            Self {
                conn: Arc::new(Mutex::new(conn)),
                read_conn: Arc::new(Mutex::new(read_conn)),
            },
            report,
        ))
    }

    fn open_in_memory_and_migrate() -> Result<(Self, SchemaMigrationReport)> {
        let mut conn = Connection::open_in_memory().map_err(sqlite_err("open in-memory sqlite"))?;
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA cache_size = -1024;
             PRAGMA mmap_size = 0;
             PRAGMA temp_store = MEMORY;
             PRAGMA foreign_keys = ON;",
        )
        .map_err(sqlite_err("apply in-memory sqlite pragmas"))?;
        let report = run_schema_migrations(&mut conn)?;
        conn.set_prepared_statement_cache_capacity(32);
        let shared = Arc::new(Mutex::new(conn));
        Ok((
            Self {
                conn: Arc::clone(&shared),
                read_conn: shared,
            },
            report,
        ))
    }

    /// Opens an isolated in-memory SQLite database (for tests).
    pub fn open_in_memory() -> Result<Self> {
        let (db, _) = Self::open_in_memory_and_migrate()?;
        Ok(db)
    }

    pub(crate) fn with_conn<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut guard = self.conn.lock();
        f(&mut guard)
    }

    pub(crate) fn with_read_conn<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        let mut guard = self.read_conn.lock();
        f(&mut guard)
    }

    /// Zero-cost repository for logical entries & revision trails (`entries`, `entry_revisions`).
    pub const fn entries(&self) -> EntriesRepo<'_> {
        EntriesRepo::new(self)
    }

    /// Zero-cost repository for scoped user preferences (`user_prefs`).
    pub const fn prefs(&self) -> PrefsRepo<'_> {
        PrefsRepo::new(self)
    }

    /// Zero-cost repository for normalized conversation history and usage stats.
    pub const fn sessions(&self) -> SessionsRepo<'_> {
        SessionsRepo::new(self)
    }

    /// Zero-cost typed extension repository backed by `plugin_kv`.
    pub const fn namespace<T: Serialize + DeserializeOwned>(
        &self,
        ns: &'static str,
    ) -> Namespace<'_, T> {
        Namespace::new(self, ns)
    }

    /// Zero-cost raw string extension repository backed by `plugin_kv`.
    pub const fn raw_namespace(&self, ns: &'static str) -> RawNamespace<'_> {
        RawNamespace::new(self, ns)
    }

    /// Returns the current SQLite `PRAGMA user_version`.
    pub fn schema_version(&self) -> Result<u32> {
        self.with_read_conn(|conn| {
            conn.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .map_err(sqlite_err("read sqlite schema version"))
        })
    }

    /// Checks database readiness.
    pub fn ping(&self) -> Result<()> {
        self.with_read_conn(|conn| {
            conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                .map_err(sqlite_err("sqlite ping"))?;
            Ok(())
        })
    }

    /// Returns table row counts and SQLite page/freelist metrics (useful for `rachibot doctor`).
    pub fn stats(&self) -> Result<DbStats> {
        self.with_read_conn(|conn| {
            let (entries, revisions, user_prefs, sessions, session_turns, session_usage, plugin_kv) = conn
                .query_row(
                    "SELECT
                        (SELECT COUNT(*) FROM entries),
                        (SELECT COUNT(*) FROM entry_revisions),
                        (SELECT COUNT(*) FROM user_prefs),
                        (SELECT COUNT(*) FROM sessions),
                        (SELECT COUNT(*) FROM session_turns),
                        (SELECT COUNT(*) FROM session_usage),
                        (SELECT COUNT(*) FROM plugin_kv)",
                    [],
                    |row| {
                        Ok((
                            to_u64(row.get::<_, i64>(0)?),
                            to_u64(row.get::<_, i64>(1)?),
                            to_u64(row.get::<_, i64>(2)?),
                            to_u64(row.get::<_, i64>(3)?),
                            to_u64(row.get::<_, i64>(4)?),
                            to_u64(row.get::<_, i64>(5)?),
                            to_u64(row.get::<_, i64>(6)?),
                        ))
                    },
                )
                .map_err(sqlite_err("query db stats"))?;

            let page_size = conn
                .pragma_query_value(None, "page_size", |r| r.get::<_, i64>(0))
                .map(to_u64)
                .map_err(sqlite_err("read page_size"))?;
            let page_count = conn
                .pragma_query_value(None, "page_count", |r| r.get::<_, i64>(0))
                .map(to_u64)
                .map_err(sqlite_err("read page_count"))?;
            let freelist_count = conn
                .pragma_query_value(None, "freelist_count", |r| r.get::<_, i64>(0))
                .map(to_u64)
                .map_err(sqlite_err("read freelist_count"))?;

            Ok(DbStats {
                entries,
                revisions,
                user_prefs,
                sessions,
                session_turns,
                session_usage,
                plugin_kv,
                page_size,
                page_count,
                freelist_count,
            })
        })
    }

    /// Purges expired rows across TTL tables without taking a write lock when idle.
    pub fn purge_expired(&self, now_unix: i64) -> Result<usize> {
        let has_expired = self.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT
                        EXISTS(SELECT 1 FROM sessions WHERE expires_at <= ?1)
                        OR EXISTS(SELECT 1 FROM session_usage WHERE expires_at <= ?1)
                        OR EXISTS(SELECT 1 FROM plugin_kv WHERE expires_at IS NOT NULL AND expires_at <= ?1)",
                )
                .map_err(sqlite_err("prepare check expired rows"))?;
            stmt.query_row(params![now_unix], |row| row.get::<_, bool>(0))
                .map_err(sqlite_err("check expired rows"))
        })?;
        if !has_expired {
            return Ok(0);
        }

        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sqlite_err("begin purge_expired"))?;
            let mut deleted = 0usize;
            for sql in [
                "DELETE FROM sessions WHERE expires_at <= ?1",
                "DELETE FROM session_usage WHERE expires_at <= ?1",
                "DELETE FROM plugin_kv WHERE expires_at IS NOT NULL AND expires_at <= ?1",
            ] {
                let mut stmt = tx
                    .prepare_cached(sql)
                    .map_err(sqlite_err("prepare purge expired rows"))?;
                deleted += stmt
                    .execute(params![now_unix])
                    .map_err(sqlite_err("purge expired rows"))?;
            }
            tx.commit().map_err(sqlite_err("commit purge_expired"))?;
            if deleted > 0 {
                let _ = conn.execute_batch(
                    "PRAGMA incremental_vacuum(64); PRAGMA optimize; PRAGMA wal_checkpoint(PASSIVE);",
                );
            }
            Ok(deleted)
        })
    }
}

pub(crate) fn sqlite_err(op: &'static str) -> impl FnOnce(rusqlite::Error) -> DomainError {
    move |err| DomainError::wrap(ErrorKind::Unavailable, format!("{op}: {err}"), err)
}

pub(crate) fn next_prefix_bound(prefix: &str) -> Option<String> {
    for (idx, ch) in prefix.char_indices().rev() {
        let next_code = match u32::from(ch) {
            0xD7FF => 0xE000,
            c if c < u32::from(char::MAX) => c + 1,
            _ => continue,
        };
        if let Some(next_ch) = char::from_u32(next_code) {
            let mut out = String::with_capacity(idx + next_ch.len_utf8());
            out.push_str(prefix.get(..idx).unwrap_or(""));
            out.push(next_ch);
            return Some(out);
        }
    }
    None
}

fn to_u64(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;

    use rb_core::{Locale, Message, Part, Role, SessionKey, Usage};
    use serde::Deserialize;

    use super::*;

    #[test]
    fn migrations_validate_schema_integrity() {
        assert_eq!(migrate::MIGRATIONS.len(), LATEST_SCHEMA_VERSION as usize);
        for (idx, &(version, sql)) in migrate::MIGRATIONS.iter().enumerate() {
            assert_eq!(version, u32::try_from(idx + 1).unwrap());
            assert_ne!(sql.trim(), "");
        }
        let mut conn = Connection::open_in_memory().unwrap();
        let r1 = run_schema_migrations(&mut conn).unwrap();
        assert_eq!(r1.from_version, 0);
        assert_eq!(r1.to_version, LATEST_SCHEMA_VERSION);
        assert_eq!(r1.applied, LATEST_SCHEMA_VERSION as usize);

        let r2 = run_schema_migrations(&mut conn).unwrap();
        assert_eq!(r2.from_version, LATEST_SCHEMA_VERSION);
        assert_eq!(r2.to_version, LATEST_SCHEMA_VERSION);
        assert_eq!(r2.applied, 0);
    }

    #[test]
    fn entries_revisions_prefix_and_alias_cycles() {
        let db = Db::open_in_memory().unwrap();
        db.ping().unwrap();
        let entries = db.entries();

        for i in 0..50 {
            entries
                .set(EntryKind::Kv, "k", &format!("v{i}"), "u1", 100 + i)
                .unwrap();
        }
        assert_eq!(
            entries.get(EntryKind::Kv, "k").unwrap().as_deref(),
            Some("v49")
        );
        let revs = entries.revisions(EntryKind::Kv, "k").unwrap();
        assert_eq!(revs.len(), 50);
        assert_eq!(revs[0].value, "v0");
        assert_eq!(revs[0].updated_by, "u1");
        assert_eq!(revs[0].updated_at, 100);
        assert_eq!(revs[49].value, "v49");
        assert_eq!(entries.revision_count(EntryKind::Kv, "k").unwrap(), 50);

        let latest = entries.latest_revisions(EntryKind::Kv, "k", 5).unwrap();
        assert_eq!(latest.len(), 5);
        assert_eq!(latest[0].value, "v49");
        assert_eq!(latest[4].value, "v45");

        assert!(
            entries
                .revision_at(EntryKind::Kv, "k", 0)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            entries
                .revision_at(EntryKind::Kv, "k", 1)
                .unwrap()
                .unwrap()
                .value,
            "v0"
        );
        assert_eq!(
            entries
                .revision_at(EntryKind::Kv, "k", 50)
                .unwrap()
                .unwrap()
                .value,
            "v49"
        );
        assert!(
            entries
                .revision_at(EntryKind::Kv, "k", 51)
                .unwrap()
                .is_none()
        );

        entries.set(EntryKind::Alias, "fast", "g", "u1", 1).unwrap();
        entries
            .set(
                EntryKind::Alias,
                "fast_pro",
                "gemini/gemini-2.5-pro",
                "u1",
                2,
            )
            .unwrap();
        entries
            .set(EntryKind::Alias, "g", "gemini/gemini-2.5-flash", "u1", 3)
            .unwrap();

        let counts = entries.count_by_kind().unwrap();
        assert_eq!(
            counts,
            EntryCounts {
                alias: 3,
                prompt: 0,
                cfg: 0,
                kv: 1,
            }
        );
        assert_eq!(entries.count_prefix(EntryKind::Alias, "fast").unwrap(), 2);
        assert_eq!(entries.count_prefix(EntryKind::Alias, "").unwrap(), 3);

        let recent = entries.recent_revisions(4).unwrap();
        assert_eq!(recent.len(), 4);
        assert_eq!(recent[0].kind, EntryKind::Alias);
        assert_eq!(recent[0].name, "g");
        assert_eq!(recent[3].kind, EntryKind::Kv);
        assert_eq!(recent[3].value, "v49");

        let prefixed = entries.list(EntryKind::Alias, "fast", 10).unwrap();
        assert_eq!(prefixed.len(), 2);
        assert_eq!(prefixed[0].name, "fast");
        assert_eq!(prefixed[1].name, "fast_pro");

        let resolved = entries.resolve_alias(&["fast".to_string()], 42).unwrap();
        assert_eq!(resolved.target_spec, "gemini/gemini-2.5-flash");
        assert_eq!(resolved.chain, vec!["fast", "g", "gemini/gemini-2.5-flash"]);

        entries
            .set(EntryKind::Alias, "loop_a", "loop_b", "u1", 4)
            .unwrap();
        entries
            .set(EntryKind::Alias, "loop_b", "loop_a", "u1", 5)
            .unwrap();
        let err = entries
            .resolve_alias(&["loop_a".to_string()], 42)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.render(Locale::En).contains("Cycle detected"));
        assert!(err.render(Locale::Zh).contains("循环引用"));
    }

    #[test]
    fn sessions_cascade_usage_single_upsert_and_caps() {
        let db = Db::open_in_memory().unwrap();
        let sess = SessionKey {
            qq: "u1",
            group: "g1",
        };
        let huge = "a".repeat(12_000);
        for i in 0..45 {
            let turn = vec![Message {
                role: Role::User,
                parts: [
                    Part::Text(Arc::from(format!("turn-{i}:{huge}"))),
                    Part::File {
                        url: "https://example.com/a.png".to_string(),
                        media_type: "image/png".to_string(),
                    },
                ]
                .into_iter()
                .collect(),
            }];
            db.sessions().append_turn(sess, &turn, 2000, 1000).unwrap();
        }
        let msgs = db.sessions().load_context(sess, 42, 1500).unwrap();
        assert_eq!(msgs.len(), 42);
        match &msgs[0].parts[0] {
            Part::Text(t) => {
                assert!(t.starts_with("turn-3:"));
                assert!(t.len() <= rb_core::MAX_HISTORY_TEXT_BYTES);
            }
            other => panic!("unexpected part {other:?}"),
        }
        assert_eq!(
            msgs[0].parts[1],
            Part::Text(Arc::from("[attachment omitted from history]"))
        );
        assert_eq!(
            db.sessions().load_context(sess, 42, 2500).unwrap(),
            Vec::<Message>::new()
        );
        assert!(db.sessions().clear_context(sess).unwrap());
        assert!(!db.sessions().clear_context(sess).unwrap());

        let u1 = Usage {
            input_tokens: 10,
            output_tokens: 20,
            reasoning_tokens: 5,
            total_tokens: 35,
            cost: Some(0.01),
        };
        db.sessions()
            .record_usage(sess, "gemini/gemini-2.5-flash", &u1, 2000, 1000)
            .unwrap();
        let u2 = Usage {
            input_tokens: 5,
            output_tokens: 15,
            reasoning_tokens: 0,
            total_tokens: 20,
            cost: Some(0.02),
        };
        db.sessions()
            .record_usage(sess, "gemini/gemini-2.5-pro", &u2, 2000, 1100)
            .unwrap();
        let st = db.sessions().get_usage(sess, 1500).unwrap().unwrap();
        assert_eq!(st.total_calls, 2);
        assert_eq!(st.total_in, 15);
        assert_eq!(st.total_out, 35);
        assert!((st.total_cost - 0.03).abs() < 1e-9);

        // Recording after expiration (now >= 2000) resets cumulative counters atomically.
        db.sessions()
            .record_usage(sess, "gemini/gemini-2.5-flash", &u1, 4000, 2100)
            .unwrap();
        let st_reset = db.sessions().get_usage(sess, 2200).unwrap().unwrap();
        assert_eq!(st_reset.total_calls, 1);
        assert_eq!(st_reset.total_in, 10);

        // NaN cost and huge token counts do not violate SQLite STRICT NOT NULL or i64 overflow.
        let u_bad = Usage {
            input_tokens: u64::MAX,
            output_tokens: u64::MAX,
            reasoning_tokens: 0,
            total_tokens: u64::MAX,
            cost: Some(f64::NAN),
        };
        let turn = vec![Message {
            role: Role::User,
            parts: [Part::text("hi")].into_iter().collect(),
        }];
        db.sessions()
            .persist_turn_state(sess, None, Some(&turn), 4000, "m", &u_bad, 4000, 2300)
            .unwrap();
        let st_after = db.sessions().get_usage(sess, 2400).unwrap().unwrap();
        assert_eq!(st_after.total_calls, 2);
        assert!(st_after.last_cost.is_none());

        db.entries()
            .set(EntryKind::Alias, "empty", "   ", "u1", 10)
            .unwrap();
        db.entries()
            .set(EntryKind::Alias, "ok", "g", "u1", 10)
            .unwrap();
        assert_eq!(
            db.entries()
                .find_first_non_empty(EntryKind::Alias, &["empty", "missing", "ok"])
                .unwrap(),
            Some("ok")
        );
        assert!(db.entries().has_non_empty(EntryKind::Alias, "ok").unwrap());
        assert!(
            !db.entries()
                .has_non_empty(EntryKind::Alias, "empty")
                .unwrap()
        );
    }

    #[test]
    fn prefs_extra_typed_plugin_kv_and_ttl_purge() {
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        struct Note {
            title: String,
        }

        let db = Db::open_in_memory().unwrap();
        let sess = SessionKey {
            qq: "u1",
            group: "grp1",
        };
        db.prefs()
            .update("u1", "global", |p| {
                p.lang = Some(Locale::En);
                p.context_len = Some(10);
                p.set_extra("theme", serde_json::json!("dark"));
            })
            .unwrap();
        db.prefs()
            .update("u1", "grp1", |p| {
                p.context_enabled = Some(true);
                p.set_extra("model_hint", serde_json::json!("fast"));
            })
            .unwrap();
        let eff = db.prefs().effective(sess).unwrap();
        assert_eq!(eff.lang, Some(Locale::En));
        assert_eq!(eff.context_len, Some(10));
        assert_eq!(eff.context_enabled, Some(true));
        assert_eq!(eff.get_extra("theme"), Some(&serde_json::json!("dark")));
        assert_eq!(
            eff.get_extra("model_hint"),
            Some(&serde_json::json!("fast"))
        );

        let notes = db.namespace::<Note>("notes");
        notes
            .set(
                "grp1",
                "n1",
                &Note {
                    title: "persist".to_string(),
                },
                1000,
            )
            .unwrap();
        notes
            .set_with_ttl(
                "grp1",
                "n2",
                &Note {
                    title: "temp".to_string(),
                },
                1000,
                Some(1200),
            )
            .unwrap();
        assert_eq!(notes.list_scope("grp1", 1100).unwrap().len(), 2);
        let purged = db.purge_expired(1300).unwrap();
        assert_eq!(purged, 1);
        assert_eq!(notes.list_scope("grp1", 1300).unwrap().len(), 1);
    }

    #[test]
    fn wal_mode_and_schema_version_guards() {
        let dir = std::env::temp_dir().join(format!(
            "rb-wal-check-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let db_path = dir.join("rachibot.db");

        let (db1, r1) = Db::open_and_migrate(&db_path).unwrap();
        assert_eq!(r1.from_version, 0);
        assert_eq!(r1.to_version, LATEST_SCHEMA_VERSION);
        assert_eq!(r1.applied, LATEST_SCHEMA_VERSION as usize);
        assert_eq!(db1.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
        let auto_vacuum: i64 = db1
            .with_conn(|conn| {
                conn.pragma_query_value(None, "auto_vacuum", |r| r.get(0))
                    .map_err(sqlite_err("read auto_vacuum"))
            })
            .unwrap();
        assert_eq!(auto_vacuum, 2);

        db1.entries()
            .set(EntryKind::Alias, "g", "gemini/gemini-2.5-flash", "u1", 42)
            .unwrap();
        assert_eq!(
            db1.entries().get(EntryKind::Alias, "g").unwrap().as_deref(),
            Some("gemini/gemini-2.5-flash")
        );
        let st = db1.stats().unwrap();
        assert_eq!(st.entries, 1);
        assert_eq!(st.revisions, 1);
        assert!(st.page_count >= 1);
        drop(db1);

        let (db2, r2) = Db::open_and_migrate(&db_path).unwrap();
        assert_eq!(r2.from_version, LATEST_SCHEMA_VERSION);
        assert_eq!(r2.applied, 0);
        db2.with_conn(|conn| {
            conn.pragma_update(None, "user_version", 999)
                .map_err(sqlite_err("set future user_version"))
        })
        .unwrap();
        drop(db2);

        let err = Db::open_and_migrate(&db_path).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unavailable);
        assert!(err.user_message().contains("999"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v1_database_auto_migrates_to_v2_and_enables_incremental_auto_vacuum() {
        let dir = std::env::temp_dir().join(format!(
            "rb-v1-upgrade-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("legacy_v1.db");

        {
            let conn = Connection::open(&db_path).unwrap();
            // Simulate legacy v1 startup order (WAL before auto_vacuum -> auto_vacuum stays 0).
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA auto_vacuum = INCREMENTAL;",
            )
            .unwrap();
            conn.execute_batch(include_str!("schema.sql")).unwrap();
            conn.execute(
                "INSERT INTO entries (kind, name, value, updated_by, updated_at)
                 VALUES ('alias', 'g', 'gemini/gemini-2.5-flash', 'u1', 100)",
                [],
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
            let legacy_av: i64 = conn
                .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
                .unwrap();
            assert_eq!(legacy_av, 0);
        }

        let (db, report) = Db::open_and_migrate(&db_path).unwrap();
        assert_eq!(report.from_version, 1);
        assert_eq!(report.to_version, LATEST_SCHEMA_VERSION);
        assert_eq!(report.applied, 1);
        assert_eq!(
            db.entries().get(EntryKind::Alias, "g").unwrap().as_deref(),
            Some("gemini/gemini-2.5-flash")
        );

        let (av, jm, rev_sql, turn_sql): (i64, String, String, String) = db
            .with_conn(|conn| {
                let av: i64 = conn
                    .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
                    .map_err(sqlite_err("av"))?;
                let jm: String = conn
                    .pragma_query_value(None, "journal_mode", |r| r.get(0))
                    .map_err(sqlite_err("jm"))?;
                let rev_sql: String = conn
                    .query_row(
                        "SELECT sql FROM sqlite_master WHERE type='index' AND name='idx_entry_revisions_lookup'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(sqlite_err("rev idx"))?;
                let turn_sql: String = conn
                    .query_row(
                        "SELECT sql FROM sqlite_master WHERE type='index' AND name='idx_session_turns_session'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(sqlite_err("turn idx"))?;
                Ok((av, jm, rev_sql, turn_sql))
            })
            .unwrap();
        assert_eq!(av, 2);
        assert_eq!(jm.to_ascii_lowercase(), "wal");
        assert!(rev_sql.contains("(kind, name)"));
        assert!(!rev_sql.contains(", id)"));
        assert!(turn_sql.contains("(session_id)"));
        assert!(!turn_sql.contains(", id)"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn next_prefix_bound_handles_utf8_and_cjk_prefixes() {
        let db = Db::open_in_memory().unwrap();
        for (name, val) in [
            ("西游", "1"),
            ("西瓜", "2"),
            ("要事", "3"),
            ("便签", "4"),
            ("俗话说", "5"),
            ("a\u{007f}1", "6"),
            ("a\u{0080}", "7"),
        ] {
            db.entries()
                .set(EntryKind::Kv, name, val, "u1", 10)
                .unwrap();
            db.raw_namespace("notes")
                .set("s1", name, val, 10, None)
                .unwrap();
        }

        let xi = db.entries().list(EntryKind::Kv, "西", 10).unwrap();
        assert_eq!(xi.len(), 2);
        assert!(xi.iter().all(|e| e.name.starts_with('西')));
        assert_eq!(db.entries().count_prefix(EntryKind::Kv, "西").unwrap(), 2);

        let bian = db.entries().list(EntryKind::Kv, "便", 10).unwrap();
        assert_eq!(bian.len(), 1);
        assert_eq!(bian[0].name, "便签");

        let del_pref = db.entries().list(EntryKind::Kv, "a\u{007f}", 10).unwrap();
        assert_eq!(del_pref.len(), 1);
        assert_eq!(del_pref[0].name, "a\u{007f}1");

        let pkv = db
            .raw_namespace("notes")
            .list_prefix("s1", "西", 10, 10)
            .unwrap();
        assert_eq!(pkv.len(), 2);
        assert!(pkv.iter().all(|e| e.key.starts_with('西')));
    }

    #[test]
    fn open_and_migrate_memory_shares_writer_and_reader() {
        for mem_path in [Path::new(":memory:"), Path::new("")] {
            let (db, report) = Db::open_and_migrate(mem_path).unwrap();
            assert_eq!(report.to_version, LATEST_SCHEMA_VERSION);
            db.entries()
                .set(EntryKind::Alias, "g", "gemini/gemini-2.5-flash", "u1", 10)
                .unwrap();
            assert_eq!(
                db.entries().get(EntryKind::Alias, "g").unwrap().as_deref(),
                Some("gemini/gemini-2.5-flash")
            );
        }
    }
}
