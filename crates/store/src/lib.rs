//! SQLite-native, DX-first embedded storage layer (`rb-store`).
//!
//! Built on `STRICT` + `WITHOUT ROWID` SQLite tables, WAL split reader/writer connections,
//! transactional `PRAGMA user_version` schema migrations, `quick_cache` S3-FIFO hot caches, and
//! zero-cost typed domain repositories (`db.entries()`, `db.prefs()`, `db.sessions()`, `db.namespace()`).

mod cache;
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
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

pub use cache::CacheStatsSnapshot;
use cache::HotCaches;
pub use entries::{
    EntriesRepo, Entry, EntryKind, EntryRevision, ResolvedChain, normalize_alias_name,
    parse_logical_key,
};
use migrate::run_schema_migrations;
pub use migrate::{ImportStats, LATEST_SCHEMA_VERSION, MigrationSnapshot, SchemaMigrationReport};
pub use plugin_kv::{KvMutation, Namespace, PluginEntry, RawNamespace};
pub use prefs::{PrefsRepo, UserPref};
pub use sessions::{SessionsRepo, UsageSummary};

#[derive(Debug, Clone)]
enum DbPool {
    Shared(Arc<Mutex<Connection>>),
    Split {
        reader: Arc<Mutex<Connection>>,
        writer: Arc<Mutex<Connection>>,
    },
}

/// Embedded SQLite repository handle with WAL reader/writer pooling, S3-FIFO caches, and typed sub-repos.
#[derive(Debug, Clone)]
pub struct Db {
    pool: DbPool,
    caches: Arc<HotCaches>,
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

/// Metadata repository view over `meta`.
#[derive(Debug, Clone, Copy)]
pub struct MetaRepo<'a> {
    db: &'a Db,
}

impl MetaRepo<'_> {
    /// Reads a metadata value from `meta`.
    pub fn get(&self, key: &str) -> Result<Option<String>> {
        self.db.with_read(|conn| {
            let mut stmt = conn
                .prepare_cached("SELECT value FROM meta WHERE key = ?1")
                .map_err(sqlite_err("prepare get meta"))?;
            stmt.query_row(params![key], |row| row.get(0))
                .optional()
                .map_err(sqlite_err("get meta"))
        })
    }

    /// Upserts a metadata key-value pair in `meta`.
    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        self.db.with_write(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                )
                .map_err(sqlite_err("prepare set meta"))?;
            stmt.execute(params![key, value])
                .map_err(sqlite_err("set meta"))?;
            Ok(())
        })
    }

    /// Deletes a metadata key from `meta`, returning `true` if it existed.
    pub fn delete(&self, key: &str) -> Result<bool> {
        self.db.with_write(|conn| {
            let mut stmt = conn
                .prepare_cached("DELETE FROM meta WHERE key = ?1")
                .map_err(sqlite_err("prepare delete meta"))?;
            let deleted = stmt
                .execute(params![key])
                .map_err(sqlite_err("delete meta"))?;
            Ok(deleted > 0)
        })
    }
}

impl Db {
    /// Opens (or creates) a SQLite WAL database at `path` and applies pending schema migrations.
    pub fn open(path: &Path) -> Result<Self> {
        let (db, _) = Self::open_and_migrate(path)?;
        Ok(db)
    }

    /// Opens (or creates) a SQLite WAL database at `path` with split reader/writer WAL connections,
    /// runs versioned schema migrations, and returns both [`Db`] and a [`SchemaMigrationReport`].
    pub fn open_and_migrate(path: &Path) -> Result<(Self, SchemaMigrationReport)> {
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
        let writer_flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut writer = Connection::open_with_flags(path, writer_flags)
            .map_err(sqlite_err("open sqlite writer connection"))?;
        writer
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA busy_timeout = 5000;
                 PRAGMA cache_size = -2000;
                 PRAGMA mmap_size = 0;
                 PRAGMA temp_store = FILE;
                 PRAGMA journal_size_limit = 4194304;
                 PRAGMA auto_vacuum = INCREMENTAL;
                 PRAGMA foreign_keys = ON;",
            )
            .map_err(sqlite_err("apply sqlite writer pragmas"))?;
        let report = run_schema_migrations(&mut writer)?;
        writer.set_prepared_statement_cache_capacity(64);

        let reader_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let reader = Connection::open_with_flags(path, reader_flags)
            .map_err(sqlite_err("open sqlite reader connection"))?;
        reader
            .execute_batch(
                "PRAGMA busy_timeout = 5000;
                 PRAGMA cache_size = -512;
                 PRAGMA mmap_size = 0;
                 PRAGMA temp_store = FILE;
                 PRAGMA query_only = ON;",
            )
            .map_err(sqlite_err("apply sqlite reader pragmas"))?;
        reader.set_prepared_statement_cache_capacity(64);

        Ok((
            Self {
                pool: DbPool::Split {
                    reader: Arc::new(Mutex::new(reader)),
                    writer: Arc::new(Mutex::new(writer)),
                },
                caches: Arc::new(HotCaches::default()),
            },
            report,
        ))
    }

    /// Opens an isolated in-memory SQLite database (for tests).
    pub fn open_in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory().map_err(sqlite_err("open in-memory sqlite"))?;
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA cache_size = -2000;
             PRAGMA mmap_size = 0;
             PRAGMA temp_store = FILE;
             PRAGMA foreign_keys = ON;",
        )
        .map_err(sqlite_err("apply in-memory sqlite pragmas"))?;
        let _report = run_schema_migrations(&mut conn)?;
        conn.set_prepared_statement_cache_capacity(64);
        Ok(Self {
            pool: DbPool::Shared(Arc::new(Mutex::new(conn))),
            caches: Arc::new(HotCaches::default()),
        })
    }

    pub(crate) fn with_read<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let lock = match &self.pool {
            DbPool::Shared(conn) => conn,
            DbPool::Split { reader, .. } => reader,
        };
        let mut guard = lock.lock();
        f(&mut guard)
    }

    pub(crate) fn with_write<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let lock = match &self.pool {
            DbPool::Shared(conn) => conn,
            DbPool::Split { writer, .. } => writer,
        };
        let mut guard = lock.lock();
        f(&mut guard)
    }

    /// Zero-cost repository for process/migration metadata (`meta`).
    pub const fn meta(&self) -> MetaRepo<'_> {
        MetaRepo { db: self }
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
        self.with_read(|conn| {
            conn.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .map_err(sqlite_err("read sqlite schema version"))
        })
    }

    /// Returns a point-in-time snapshot of S3-FIFO hot-cache hits and misses.
    pub fn cache_stats(&self) -> CacheStatsSnapshot {
        self.caches.stats()
    }

    /// Checks database readiness.
    pub fn ping(&self) -> Result<()> {
        self.with_read(|conn| {
            conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                .map_err(sqlite_err("sqlite ping"))?;
            Ok(())
        })
    }

    /// Returns table row counts and SQLite page/freelist metrics (useful for `rachibot doctor`).
    pub fn stats(&self) -> Result<DbStats> {
        self.with_read(|conn| {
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

    /// Purges expired rows across TTL tables and runs incremental vacuum, `optimize`,
    /// passive WAL checkpoint, and SQLite memory shrinking.
    pub fn purge_expired(&self, now_unix: i64) -> Result<usize> {
        self.with_write(|conn| {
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
            let _ = conn.execute_batch(
                "PRAGMA incremental_vacuum(64); PRAGMA optimize; PRAGMA wal_checkpoint(PASSIVE); PRAGMA shrink_memory;",
            );
            Ok(deleted)
        })
    }
}

pub(crate) fn sqlite_err(op: &'static str) -> impl FnOnce(rusqlite::Error) -> DomainError {
    move |err| DomainError::wrap(ErrorKind::Unavailable, format!("{op}: {err}"), err)
}

pub(crate) fn next_prefix_bound(prefix: &str) -> Option<String> {
    let mut bytes = prefix.as_bytes().to_vec();
    while let Some(last) = bytes.pop() {
        if last < u8::MAX {
            bytes.push(last + 1);
            return String::from_utf8(bytes).ok();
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
        assert_eq!(r1.applied, 1);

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
        assert_eq!(revs.len(), 42);
        assert_eq!(revs[0].value, "v8");
        assert_eq!(revs[0].updated_by, "u1");
        assert_eq!(revs[0].updated_at, 108);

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
    }

    #[test]
    fn prefs_extra_typed_plugin_kv_and_cache_stats() {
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

        // quick_cache tracks hits & misses
        assert_eq!(db.entries().get(EntryKind::Kv, "alpha").unwrap(), None);
        db.entries()
            .set(EntryKind::Kv, "alpha", "one", "u1", 10)
            .unwrap();
        assert_eq!(
            db.entries().get(EntryKind::Kv, "alpha").unwrap().as_deref(),
            Some("one")
        );
        let stats = db.cache_stats();
        assert!(stats.entry_hits >= 1);
        assert!(stats.entry_misses >= 1);
    }

    #[test]
    fn wal_split_reader_writer_and_schema_version_guards() {
        let dir = std::env::temp_dir().join(format!(
            "rb-wal-split-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let db_path = dir.join("rachibot.db");

        let (db1, r1) = Db::open_and_migrate(&db_path).unwrap();
        assert_eq!(r1.from_version, 0);
        assert_eq!(r1.to_version, LATEST_SCHEMA_VERSION);
        assert_eq!(r1.applied, 1);
        assert_eq!(db1.schema_version().unwrap(), LATEST_SCHEMA_VERSION);

        // Writer commits; read-only WAL connection reads it immediately
        db1.entries()
            .set(EntryKind::Alias, "g", "gemini/gemini-2.5-flash", "u1", 42)
            .unwrap();
        db1.caches.clear_all();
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
        db2.with_write(|conn| {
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
}
