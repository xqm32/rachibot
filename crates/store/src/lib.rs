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

use std::borrow::Borrow;
use std::collections::HashMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use rb_core::{DomainError, ErrorKind, Result, SessionKey};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

pub use entries::{
    EntriesRepo, Entry, EntryCounts, EntryKind, EntryRevision, MAX_REVISIONS_PER_KEY,
    RecentRevision, ResolvedChain, RollbackOutcome, normalize_alias_name, parse_logical_key,
};
use migrate::run_schema_migrations;
pub use migrate::{LATEST_SCHEMA_VERSION, SchemaMigrationReport};
pub use plugin_kv::{KvMutation, Namespace, PluginEntry, RawNamespace, ScopeTx};
pub use prefs::{PrefsRepo, UserPref};
pub use sessions::{SessionsRepo, UsageSummary};

const STMT_CACHE_CAPACITY: usize = 64;
const ENTRIES_CACHE_TTL: Duration = Duration::from_secs(30);
const ENTRIES_CACHE_MAX: usize = 512;
const OPTIMIZE_INTERVAL_SECS: i64 = 3600;

trait SessionLookupKey {
    fn as_pair(&self) -> (&str, &str);
}

impl PartialEq for dyn SessionLookupKey + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.as_pair() == other.as_pair()
    }
}

impl Eq for dyn SessionLookupKey + '_ {}

impl Hash for dyn SessionLookupKey + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_pair().hash(state);
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct OwnedSessionKey(String, String);

impl SessionLookupKey for OwnedSessionKey {
    fn as_pair(&self) -> (&str, &str) {
        (&self.0, &self.1)
    }
}

struct BorrowedSessionKey<'a>(&'a str, &'a str);

impl SessionLookupKey for BorrowedSessionKey<'_> {
    fn as_pair(&self) -> (&str, &str) {
        (self.0, self.1)
    }
}

impl<'a> Borrow<dyn SessionLookupKey + 'a> for OwnedSessionKey {
    fn borrow(&self) -> &(dyn SessionLookupKey + 'a) {
        self
    }
}

/// Tri-state coherent cache lookup result distinguishing a cache miss from a cached absence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheLookup<T> {
    Miss,
    Hit(Option<T>),
}

#[derive(Debug, Default)]
struct EntriesCache {
    buckets: [HashMap<String, (Option<String>, Instant)>; 4],
}

impl EntriesCache {
    fn get(&self, kind: EntryKind, name: &str, now: Instant) -> CacheLookup<&str> {
        let Some((val, expires_at)) = self.buckets[kind as usize].get(name) else {
            return CacheLookup::Miss;
        };
        if *expires_at > now {
            CacheLookup::Hit(val.as_deref())
        } else {
            CacheLookup::Miss
        }
    }

    fn insert(&mut self, kind: EntryKind, name: &str, value: Option<String>, now: Instant) {
        let total: usize = self.buckets.iter().map(HashMap::len).sum();
        if total >= ENTRIES_CACHE_MAX {
            for map in &mut self.buckets {
                map.retain(|_, (_, exp)| *exp > now);
            }
            let remaining: usize = self.buckets.iter().map(HashMap::len).sum();
            if remaining >= ENTRIES_CACHE_MAX {
                for map in &mut self.buckets {
                    map.retain(|_, (val, _)| val.is_some());
                }
                let after_neg: usize = self.buckets.iter().map(HashMap::len).sum();
                if after_neg >= ENTRIES_CACHE_MAX {
                    for map in &mut self.buckets {
                        let drop_n = map.len() / 2;
                        let keys: Vec<String> = map.keys().take(drop_n).cloned().collect();
                        for k in keys {
                            map.remove(&k);
                        }
                    }
                }
            }
        }
        let exp = now + ENTRIES_CACHE_TTL;
        let map = &mut self.buckets[kind as usize];
        if let Some(slot) = map.get_mut(name) {
            *slot = (value, exp);
        } else {
            map.insert(name.to_string(), (value, exp));
        }
    }

    fn remove(&mut self, kind: EntryKind, name: &str) {
        self.buckets[kind as usize].remove(name);
    }
}

#[derive(Debug)]
struct DbInner {
    // Declare `read_conn` before `conn` so Rust drops the reader handle before the writer handle.
    read_conn: Mutex<Option<Connection>>,
    conn: Mutex<Connection>,
    entries_cache: RwLock<EntriesCache>,
    entries_cache_gen: AtomicU64,
    clear_seq: AtomicU64,
    recent_clears: Mutex<HashMap<OwnedSessionKey, u64>>,
    last_optimize_unix: AtomicI64,
    is_memory: bool,
    read_only: bool,
    shutdown_done: AtomicBool,
}

impl DbInner {
    fn shutdown_inner(&self) -> Result<Option<(i64, i64, i64)>> {
        if self.shutdown_done.swap(true, Ordering::AcqRel) {
            return Ok(None);
        }
        // Release the read-only handle before WAL TRUNCATE so no reader snapshot blocks truncation.
        *self.read_conn.lock() = None;
        if self.is_memory || self.read_only {
            return Ok(None);
        }
        let guard = self.conn.lock();
        if let Err(err) = guard.execute_batch("PRAGMA optimize = 0x10012;") {
            tracing::warn!(error = %err, "sqlite PRAGMA optimize failed during shutdown");
        }
        // Cap busy wait during shutdown so an external reader cannot block exit past db_budget.
        let _ = guard.execute_batch("PRAGMA busy_timeout = 500;");
        match guard.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        }) {
            Ok((busy, log, checkpointed)) => {
                if busy != 0 {
                    tracing::warn!(
                        busy,
                        log,
                        checkpointed,
                        "sqlite wal_checkpoint(TRUNCATE) finished with busy frames"
                    );
                }
                Ok(Some((busy, log, checkpointed)))
            }
            Err(err) => {
                tracing::warn!(error = %err, "sqlite wal_checkpoint(TRUNCATE) failed during shutdown");
                Err(sqlite_err("wal_checkpoint(TRUNCATE)")(err))
            }
        }
    }
}

impl Drop for DbInner {
    fn drop(&mut self) {
        let _ = self.shutdown_inner();
    }
}

/// Embedded SQLite repository handle with WAL writer + read-only connections and typed sub-repos.
#[derive(Debug, Clone)]
pub struct Db {
    inner: Arc<DbInner>,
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

fn open_read_only_conn(path: &Path) -> Result<Connection> {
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
    read_conn.set_prepared_statement_cache_capacity(STMT_CACHE_CAPACITY);
    Ok(read_conn)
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
        conn.pragma_update(None, "busy_timeout", 5000)
            .map_err(sqlite_err("set sqlite busy_timeout"))?;

        let page_count: i64 = conn
            .pragma_query_value(None, "page_count", |row| row.get(0))
            .map_err(sqlite_err("read initial page_count"))?;
        if page_count == 0 {
            conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")
                .map_err(sqlite_err("set initial auto_vacuum"))?;
        }

        let jm: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .map_err(sqlite_err("read sqlite journal_mode"))?;
        let jm = if jm.eq_ignore_ascii_case("wal") {
            jm
        } else {
            conn.query_row("PRAGMA journal_mode = WAL", [], |row| {
                row.get::<_, String>(0)
            })
            .map_err(sqlite_err("enable sqlite WAL mode"))?
        };
        if !jm.eq_ignore_ascii_case("wal") {
            return Err(DomainError::unavailable(format!(
                "sqlite journal_mode remained {jm:?} instead of WAL"
            )));
        }

        conn.execute_batch(
            "PRAGMA synchronous = NORMAL;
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
        let _ = conn.execute_batch("PRAGMA optimize = 0x10012;");
        conn.set_prepared_statement_cache_capacity(STMT_CACHE_CAPACITY);

        let read_conn = open_read_only_conn(path)?;
        let opened_at = rb_core::time::now_unix_secs();

        Ok((
            Self {
                inner: Arc::new(DbInner {
                    read_conn: Mutex::new(Some(read_conn)),
                    conn: Mutex::new(conn),
                    entries_cache: RwLock::new(EntriesCache::default()),
                    entries_cache_gen: AtomicU64::new(0),
                    clear_seq: AtomicU64::new(0),
                    recent_clears: Mutex::new(HashMap::new()),
                    last_optimize_unix: AtomicI64::new(opened_at),
                    is_memory: false,
                    read_only: false,
                    shutdown_done: AtomicBool::new(false),
                }),
            },
            report,
        ))
    }

    /// Opens an existing SQLite database strictly read-only without creating files or mutating schemas.
    /// Returns `Ok(None)` when the database file does not exist.
    pub fn open_read_only(path: &Path) -> Result<Option<Self>> {
        if path.as_os_str().is_empty() || path == Path::new(":memory:") {
            return Ok(None);
        }
        match fs::metadata(path) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(DomainError::wrap(
                    ErrorKind::Unavailable,
                    format!("stat sqlite database {}: {e}", path.display()),
                    e,
                ));
            }
        }
        let read_conn = open_read_only_conn(path)?;
        Ok(Some(Self {
            inner: Arc::new(DbInner {
                read_conn: Mutex::new(None),
                conn: Mutex::new(read_conn),
                entries_cache: RwLock::new(EntriesCache::default()),
                entries_cache_gen: AtomicU64::new(0),
                clear_seq: AtomicU64::new(0),
                recent_clears: Mutex::new(HashMap::new()),
                last_optimize_unix: AtomicI64::new(0),
                is_memory: false,
                read_only: true,
                shutdown_done: AtomicBool::new(false),
            }),
        }))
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
        conn.set_prepared_statement_cache_capacity(STMT_CACHE_CAPACITY);
        Ok((
            Self {
                inner: Arc::new(DbInner {
                    read_conn: Mutex::new(None),
                    conn: Mutex::new(conn),
                    entries_cache: RwLock::new(EntriesCache::default()),
                    entries_cache_gen: AtomicU64::new(0),
                    clear_seq: AtomicU64::new(0),
                    recent_clears: Mutex::new(HashMap::new()),
                    last_optimize_unix: AtomicI64::new(0),
                    is_memory: true,
                    read_only: false,
                    shutdown_done: AtomicBool::new(false),
                }),
            },
            report,
        ))
    }

    /// Opens an isolated in-memory SQLite database (for tests).
    pub fn open_in_memory() -> Result<Self> {
        let (db, _) = Self::open_in_memory_and_migrate()?;
        Ok(db)
    }

    /// Runs `PRAGMA optimize = 0x10012` and `PRAGMA wal_checkpoint(TRUNCATE)` once on graceful shutdown.
    pub fn shutdown(&self) {
        let _ = self.inner.shutdown_inner();
    }

    /// Runs graceful shutdown and returns `(busy, log, checkpointed)` WAL frames when executed on a file-backed DB.
    pub fn shutdown_checked(&self) -> Result<Option<(i64, i64, i64)>> {
        self.inner.shutdown_inner()
    }

    pub(crate) fn entries_cache_gen(&self) -> u64 {
        self.inner.entries_cache_gen.load(Ordering::Acquire)
    }

    pub(crate) fn cached_entry(&self, kind: EntryKind, name: &str) -> CacheLookup<String> {
        let guard = self.inner.entries_cache.read();
        match guard.get(kind, name, Instant::now()) {
            CacheLookup::Hit(opt) => CacheLookup::Hit(opt.map(str::to_string)),
            CacheLookup::Miss => CacheLookup::Miss,
        }
    }

    pub(crate) fn cache_entry_if_gen(
        &self,
        expected_gen: u64,
        kind: EntryKind,
        name: &str,
        value: Option<String>,
    ) {
        if self.inner.entries_cache_gen.load(Ordering::Acquire) != expected_gen {
            return;
        }
        let mut guard = self.inner.entries_cache.write();
        if self.inner.entries_cache_gen.load(Ordering::Acquire) != expected_gen {
            return;
        }
        guard.insert(kind, name, value, Instant::now());
    }

    pub(crate) fn cache_entries_if_gen(
        &self,
        expected_gen: u64,
        entries: Vec<(EntryKind, String, Option<String>)>,
    ) {
        if entries.is_empty()
            || self.inner.entries_cache_gen.load(Ordering::Acquire) != expected_gen
        {
            return;
        }
        let mut guard = self.inner.entries_cache.write();
        if self.inner.entries_cache_gen.load(Ordering::Acquire) != expected_gen {
            return;
        }
        let now = Instant::now();
        for (kind, name, value) in entries {
            guard.insert(kind, &name, value, now);
        }
    }

    pub(crate) fn invalidate_entry(&self, kind: EntryKind, name: &str) {
        self.inner.entries_cache_gen.fetch_add(1, Ordering::AcqRel);
        self.inner.entries_cache.write().remove(kind, name);
    }

    pub(crate) fn record_clear_fence(&self, session: SessionKey<'_>) -> u64 {
        let seq = self.inner.clear_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let mut map = self.inner.recent_clears.lock();
        if map.len() >= 4096 {
            let cutoff = seq.saturating_sub(2048);
            map.retain(|_, v| *v > cutoff);
        }
        map.insert(
            OwnedSessionKey(session.qq.to_string(), session.group.to_string()),
            seq,
        );
        seq
    }

    pub(crate) fn current_clear_epoch(&self, session: SessionKey<'_>) -> u64 {
        if self.inner.clear_seq.load(Ordering::Acquire) == 0 {
            return 0;
        }
        let key = BorrowedSessionKey(session.qq, session.group);
        self.inner
            .recent_clears
            .lock()
            .get(&key as &dyn SessionLookupKey)
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn with_conn<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut guard = self.inner.conn.lock();
        f(&mut guard)
    }

    pub(crate) fn with_read_conn<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        let mut read_guard = self.inner.read_conn.lock();
        if let Some(conn) = read_guard.as_mut() {
            return f(conn);
        }
        drop(read_guard);
        let mut guard = self.inner.conn.lock();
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

    /// Checks database readiness by verifying `sqlite_master` is readable.
    pub fn ping(&self) -> Result<()> {
        self.with_read_conn(|conn| {
            conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(sqlite_err("sqlite ping"))?;
            Ok(())
        })
    }

    /// Runs `PRAGMA quick_check` to verify B-tree and index integrity.
    pub fn quick_check(&self) -> Result<()> {
        self.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare("PRAGMA quick_check")
                .map_err(sqlite_err("prepare sqlite quick_check"))?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(sqlite_err("run sqlite quick_check"))?;
            let mut issues = Vec::new();
            for row in rows {
                let line = row.map_err(sqlite_err("read sqlite quick_check row"))?;
                if line != "ok" {
                    issues.push(line);
                }
            }
            if issues.is_empty() {
                Ok(())
            } else {
                Err(DomainError::unavailable(format!(
                    "sqlite quick_check failed: {}",
                    issues.join("; ")
                )))
            }
        })
    }

    /// Returns table row counts and SQLite page/freelist metrics (useful for `rachibot doctor`).
    pub fn stats(&self) -> Result<DbStats> {
        self.with_read_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Deferred)
                .map_err(sqlite_err("begin read snapshot for db stats"))?;
            let stats = {
                let (
                    entries,
                    revisions,
                    user_prefs,
                    sessions,
                    session_turns,
                    session_usage,
                    plugin_kv,
                ) = tx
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

                let page_size = tx
                    .pragma_query_value(None, "page_size", |r| r.get::<_, i64>(0))
                    .map(to_u64)
                    .map_err(sqlite_err("read page_size"))?;
                let page_count = tx
                    .pragma_query_value(None, "page_count", |r| r.get::<_, i64>(0))
                    .map(to_u64)
                    .map_err(sqlite_err("read page_count"))?;
                let freelist_count = tx
                    .pragma_query_value(None, "freelist_count", |r| r.get::<_, i64>(0))
                    .map(to_u64)
                    .map_err(sqlite_err("read freelist_count"))?;

                DbStats {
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
                }
            };
            let _ = tx.commit();
            Ok(stats)
        })
    }

    /// Read-only probe reporting whether TTL expiry, revision trimming, or hourly optimize work is due.
    pub fn has_expired_work(&self, now_unix: i64) -> Result<bool> {
        let (has_sess, has_usage, has_kv, has_excess_revisions) = self.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT
                        EXISTS(SELECT 1 FROM sessions WHERE expires_at <= ?1),
                        EXISTS(SELECT 1 FROM session_usage WHERE expires_at <= ?1),
                        EXISTS(SELECT 1 FROM plugin_kv WHERE expires_at IS NOT NULL AND expires_at <= ?1),
                        EXISTS(SELECT 1 FROM entry_revisions LIMIT 1 OFFSET 5000)",
                )
                .map_err(sqlite_err("prepare check expired rows"))?;
            stmt.query_row(params![now_unix], |row| {
                Ok((
                    row.get::<_, bool>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            })
            .map_err(sqlite_err("check expired rows"))
        })?;
        let last_opt = self.inner.last_optimize_unix.load(Ordering::Relaxed);
        let run_optimize = now_unix.saturating_sub(last_opt) >= OPTIMIZE_INTERVAL_SECS;
        Ok(has_sess || has_usage || has_kv || has_excess_revisions || run_optimize)
    }

    /// Runs a single bounded purge/maintenance step so callers can release `write_gate` between chunks.
    /// Returns `(deleted_expired, has_more)`.
    pub fn purge_expired_step(&self, now_unix: i64) -> Result<(usize, bool)> {
        const SESSION_BATCH_SIZE: usize = 100;
        const BATCH_SIZE: usize = 500;
        const MAX_GLOBAL_REVISIONS: i64 = 5_000;
        const FREELIST_VACUUM_THRESHOLD: i64 = 32;

        let last_opt = self.inner.last_optimize_unix.load(Ordering::Relaxed);
        let run_optimize = now_unix.saturating_sub(last_opt) >= OPTIMIZE_INTERVAL_SECS;
        let (deleted_expired, trimmed_revs, has_more) = self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sqlite_err("begin purge_expired step"))?;
            let n_sess = {
                let mut stmt = tx
                    .prepare_cached(
                        "DELETE FROM sessions WHERE id IN (SELECT id FROM sessions WHERE expires_at <= ?1 LIMIT 100)",
                    )
                    .map_err(sqlite_err("prepare purge sessions step"))?;
                stmt.execute(params![now_unix])
                    .map_err(sqlite_err("purge sessions step"))?
            };
            let n_usage = {
                let mut stmt = tx
                    .prepare_cached(
                        "DELETE FROM session_usage WHERE (user_id, group_id) IN (SELECT user_id, group_id FROM session_usage WHERE expires_at <= ?1 LIMIT 500)",
                    )
                    .map_err(sqlite_err("prepare purge session_usage step"))?;
                stmt.execute(params![now_unix])
                    .map_err(sqlite_err("purge session_usage step"))?
            };
            let n_kv = {
                let mut stmt = tx
                    .prepare_cached(
                        "DELETE FROM plugin_kv WHERE (ns, scope, key) IN (SELECT ns, scope, key FROM plugin_kv WHERE expires_at IS NOT NULL AND expires_at <= ?1 LIMIT 500)",
                    )
                    .map_err(sqlite_err("prepare purge plugin_kv step"))?;
                stmt.execute(params![now_unix])
                    .map_err(sqlite_err("purge plugin_kv step"))?
            };
            let cutoff: Option<i64> = {
                let mut q = tx
                    .prepare_cached(
                        "SELECT id FROM entry_revisions ORDER BY id DESC LIMIT 1 OFFSET ?1",
                    )
                    .map_err(sqlite_err("prepare cutoff entry_revisions"))?;
                q.query_row(params![MAX_GLOBAL_REVISIONS], |r| r.get(0))
                    .optional()
                    .map_err(sqlite_err("query cutoff entry_revisions"))?
            };
            let n_revs = if let Some(cutoff_id) = cutoff {
                let mut del = tx
                    .prepare_cached(
                        "DELETE FROM entry_revisions
                         WHERE id IN (
                             SELECT id FROM entry_revisions WHERE id <= ?1 ORDER BY id ASC LIMIT 500
                         )",
                    )
                    .map_err(sqlite_err("prepare trim global entry_revisions"))?;
                del.execute(params![cutoff_id])
                    .map_err(sqlite_err("trim global entry_revisions"))?
            } else {
                0
            };
            tx.commit()
                .map_err(sqlite_err("commit purge_expired step"))?;
            let more = n_sess >= SESSION_BATCH_SIZE
                || n_usage >= BATCH_SIZE
                || n_kv >= BATCH_SIZE
                || n_revs >= BATCH_SIZE;
            Ok((n_sess + n_usage + n_kv, n_revs, more))
        })?;

        let did_delete = deleted_expired > 0 || trimmed_revs > 0;
        if (did_delete || run_optimize) && !has_more {
            let _ = self.with_conn(|conn| {
                let freelist: i64 = conn
                    .pragma_query_value(None, "freelist_count", |r| r.get(0))
                    .unwrap_or(0);
                if freelist > FREELIST_VACUUM_THRESHOLD {
                    let _ = conn.execute_batch("PRAGMA incremental_vacuum(64);");
                }
                if run_optimize {
                    let _ = conn.execute_batch("PRAGMA optimize = 0x10012;");
                    self.inner
                        .last_optimize_unix
                        .store(now_unix, Ordering::Relaxed);
                }
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                Ok(())
            });
        }

        Ok((deleted_expired, has_more))
    }

    /// Purges expired rows across TTL tables in bounded chunks without taking a write lock when idle.
    pub fn purge_expired(&self, now_unix: i64) -> Result<usize> {
        if !self.has_expired_work(now_unix)? {
            return Ok(0);
        }
        let mut total = 0usize;
        loop {
            let (deleted, has_more) = self.purge_expired_step(now_unix)?;
            total += deleted;
            if !has_more {
                break;
            }
        }
        Ok(total)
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

        let (latest_total, latest) = entries
            .latest_revisions_snapshot(EntryKind::Kv, "k", 5)
            .unwrap();
        assert_eq!(latest_total, 50);
        assert_eq!(latest.len(), 5);
        assert_eq!(latest[0].value, "v49");
        assert_eq!(latest[4].value, "v45");

        assert_eq!(
            entries.revision_snapshot_at(EntryKind::Kv, "k", 0).unwrap(),
            (50, None)
        );
        let (t1, r1) = entries.revision_snapshot_at(EntryKind::Kv, "k", 1).unwrap();
        assert_eq!(t1, 50);
        assert_eq!(r1.unwrap().value, "v0");
        let (t50, r50) = entries
            .revision_snapshot_at(EntryKind::Kv, "k", 50)
            .unwrap();
        assert_eq!(t50, 50);
        assert_eq!(r50.unwrap().value, "v49");
        assert_eq!(
            entries
                .revision_snapshot_at(EntryKind::Kv, "k", 51)
                .unwrap(),
            (50, None)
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

        let resolved = entries.resolve_alias("fast", 42).unwrap();
        assert_eq!(resolved.target_spec, "gemini/gemini-2.5-flash");
        assert_eq!(resolved.chain, vec!["fast", "g", "gemini/gemini-2.5-flash"]);

        entries
            .set(EntryKind::Alias, "loop_a", "loop_b", "u1", 4)
            .unwrap();
        entries
            .set(EntryKind::Alias, "loop_b", "loop_a", "u1", 5)
            .unwrap();
        let err = entries.resolve_alias("loop_a", 42).unwrap_err();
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
                    Part::file("https://example.com/a.png", "image/png"),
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
        let serialized = crate::SessionsRepo::prepare_turn_json(&turn).unwrap();
        let epoch = db.sessions().clear_epoch(sess);
        assert!(
            db.sessions()
                .persist_turn_state_json_guarded(
                    sess,
                    epoch,
                    None,
                    serialized.as_deref(),
                    4000,
                    "m",
                    &u_bad,
                    4000,
                    2300,
                )
                .unwrap()
        );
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

        let cold_db = Db::open_in_memory().unwrap();
        cold_db
            .entries()
            .set(EntryKind::Alias, "fast", "openai/gpt-4o-mini", "u1", 10)
            .unwrap();
        cold_db
            .entries()
            .set(
                EntryKind::Alias,
                "default",
                "google/gemini-2.5-flash",
                "u1",
                10,
            )
            .unwrap();
        assert_eq!(
            cold_db
                .entries()
                .resolve_alias("/fast", 42)
                .unwrap()
                .target_spec,
            "openai/gpt-4o-mini"
        );
        assert_eq!(
            cold_db
                .entries()
                .resolve_alias("/", 42)
                .unwrap()
                .target_spec,
            "google/gemini-2.5-flash"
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

    struct TempDirGuard(std::path::PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("{prefix}-{nanos}-{id}"));
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn wal_mode_and_schema_version_guards() {
        let dir = TempDirGuard::new("rb-wal-check");
        let db_path = dir.path().join("rachibot.db");

        let (db1, r1) = Db::open_and_migrate(&db_path).unwrap();
        assert_eq!(r1.from_version, 0);
        assert_eq!(r1.to_version, LATEST_SCHEMA_VERSION);
        assert_eq!(r1.applied, LATEST_SCHEMA_VERSION as usize);
        assert_eq!(db1.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
        db1.ping().unwrap();
        db1.quick_check().unwrap();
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
    }

    #[test]
    fn v1_database_auto_migrates_to_v2_and_enables_incremental_auto_vacuum() {
        let dir = TempDirGuard::new("rb-v1-upgrade");
        fs::create_dir_all(dir.path()).unwrap();
        let db_path = dir.path().join("legacy_v1.db");

        {
            let conn = Connection::open(&db_path).unwrap();
            // Simulate legacy v1 startup order (WAL before auto_vacuum -> auto_vacuum stays 0).
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA auto_vacuum = INCREMENTAL;",
            )
            .unwrap();
            conn.execute_batch(include_str!("schema.sql")).unwrap();
            // Simulate actual legacy v1 indexes (with trailing id column) replaced by v2.
            conn.execute_batch(
                "DROP INDEX IF EXISTS idx_entry_revisions_lookup;
                 CREATE INDEX idx_entry_revisions_lookup ON entry_revisions(kind, name, id);
                 DROP INDEX IF EXISTS idx_session_turns_session;
                 CREATE INDEX idx_session_turns_session ON session_turns(session_id, id);",
            )
            .unwrap();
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

    #[test]
    fn read_only_shutdown_clear_fence_revision_caps_and_chunked_purge() {
        let dir = TempDirGuard::new("rb-hardening");
        let db_path = dir.path().join("test.db");

        assert!(Db::open_read_only(&db_path).unwrap().is_none());

        let db = Db::open(&db_path).unwrap();
        let ro = Db::open_read_only(&db_path).unwrap().unwrap();
        assert_eq!(ro.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
        assert!(ro.entries().set(EntryKind::Kv, "k", "v", "u1", 1).is_err());
        ro.shutdown();
        drop(ro);

        // Clear-fence blocks stale turn resurrection while preserving usage telemetry.
        let sess = SessionKey {
            qq: "u1",
            group: "g1",
        };
        let epoch0 = db.sessions().clear_epoch(sess);
        let msg_json = SessionsRepo::prepare_turn_json(&[Message {
            role: Role::User,
            parts: std::iter::once(Part::Text(Arc::from("hi"))).collect(),
        }])
        .unwrap();
        assert!(db.sessions().clear_context(sess).is_ok());
        let saved = db
            .sessions()
            .persist_turn_state_json_guarded(
                sess,
                epoch0,
                Some(12),
                msg_json.as_deref(),
                9_999,
                "openrouter/test",
                &Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    reasoning_tokens: 0,
                    total_tokens: 15,
                    cost: Some(0.01),
                },
                9_999,
                100,
            )
            .unwrap();
        assert!(!saved);
        assert_eq!(db.sessions().load_context(sess, 10, 100).unwrap(), []);
        assert_eq!(
            db.sessions()
                .get_usage(sess, 100)
                .unwrap()
                .unwrap()
                .total_calls,
            1
        );

        // Per-key revision trim caps at MAX_REVISIONS_PER_KEY (100) and rollback works atomically.
        for i in 1..=105 {
            db.entries()
                .set(EntryKind::Kv, "hist", &format!("v{i}"), "u1", i64::from(i))
                .unwrap();
        }
        assert_eq!(
            db.entries().revision_count(EntryKind::Kv, "hist").unwrap(),
            MAX_REVISIONS_PER_KEY
        );
        let rb = db
            .entries()
            .rollback_revision(EntryKind::Kv, "hist", 1, "u1", 200)
            .unwrap();
        assert_eq!(
            rb,
            RollbackOutcome::Applied {
                value: "v6".to_string(),
                new_ver: MAX_REVISIONS_PER_KEY,
                total: MAX_REVISIONS_PER_KEY,
            }
        );

        // Chunked purge_expired handles >500 expired rows cleanly.
        let pkv = db.raw_namespace("chunk_test");
        for i in 0..650 {
            pkv.set("s", &format!("k{i}"), "val", 10, Some(20)).unwrap();
        }
        assert_eq!(db.purge_expired(25).unwrap(), 650);
        assert_eq!(pkv.list_scope("s", 25).unwrap(), []);

        db.shutdown();
        db.shutdown(); // Idempotent second call
        drop(db);
    }

    #[test]
    fn entries_cache_ttl_negative_hit_eviction_and_gen_invalidation() {
        let mut cache = EntriesCache::default();
        let t0 = Instant::now();
        assert_eq!(
            cache.get(EntryKind::Alias, "missing", t0),
            CacheLookup::Miss
        );

        // Negative-hit caching distinguishes known absence from miss.
        cache.insert(EntryKind::Alias, "missing", None, t0);
        assert_eq!(
            cache.get(EntryKind::Alias, "missing", t0),
            CacheLookup::Hit(None)
        );
        assert_eq!(
            cache.get(EntryKind::Alias, "missing", t0 + ENTRIES_CACHE_TTL),
            CacheLookup::Miss
        );

        // Value hit expires exactly at TTL boundary.
        cache.insert(EntryKind::Kv, "k", Some("v".to_string()), t0);
        assert_eq!(
            cache.get(
                EntryKind::Kv,
                "k",
                (t0 + ENTRIES_CACHE_TTL)
                    .checked_sub(Duration::from_millis(1))
                    .unwrap()
            ),
            CacheLookup::Hit(Some("v"))
        );
        assert_eq!(
            cache.get(EntryKind::Kv, "k", t0 + ENTRIES_CACHE_TTL),
            CacheLookup::Miss
        );

        // Eviction drops half when full of live entries.
        let mut full = EntriesCache::default();
        for i in 0..ENTRIES_CACHE_MAX {
            full.insert(EntryKind::Kv, &format!("k{i}"), Some("x".to_string()), t0);
        }
        full.insert(EntryKind::Kv, "overflow", Some("y".to_string()), t0);
        let total: usize = full.buckets.iter().map(HashMap::len).sum();
        assert!(total <= ENTRIES_CACHE_MAX);
        assert_eq!(
            full.get(EntryKind::Kv, "overflow", t0),
            CacheLookup::Hit(Some("y"))
        );

        // Stale generation write is rejected after invalidation.
        let db = Db::open_in_memory().unwrap();
        let gen0 = db.entries_cache_gen();
        db.invalidate_entry(EntryKind::Alias, "fast");
        db.cache_entry_if_gen(gen0, EntryKind::Alias, "fast", Some("stale".to_string()));
        assert_eq!(db.cached_entry(EntryKind::Alias, "fast"), CacheLookup::Miss);
    }

    #[test]
    fn entries_cache_evicts_negative_entries_before_positive() {
        let mut cache = EntriesCache::default();
        let t0 = Instant::now();
        for i in 0..ENTRIES_CACHE_MAX {
            let val = if i % 2 == 0 {
                None
            } else {
                Some("pos".to_string())
            };
            cache.insert(EntryKind::Kv, &format!("k{i}"), val, t0);
        }
        cache.insert(EntryKind::Kv, "new_pos", Some("yes".to_string()), t0);
        assert_eq!(
            cache.get(EntryKind::Kv, "k1", t0),
            CacheLookup::Hit(Some("pos"))
        );
        assert_eq!(cache.get(EntryKind::Kv, "k0", t0), CacheLookup::Miss);
        assert_eq!(
            cache.get(EntryKind::Kv, "new_pos", t0),
            CacheLookup::Hit(Some("yes"))
        );
    }

    #[test]
    fn find_first_non_empty_preserves_candidate_priority_across_cache_miss() {
        let db = Db::open_in_memory().unwrap();
        db.entries()
            .set(EntryKind::Prompt, "first", "v1", "u1", 10)
            .unwrap();
        db.entries()
            .set(EntryKind::Prompt, "second", "v2", "u1", 10)
            .unwrap();
        // Warm cache for both keys.
        assert_eq!(
            db.entries().get(EntryKind::Prompt, "first").unwrap(),
            Some("v1".to_string())
        );
        assert_eq!(
            db.entries().get(EntryKind::Prompt, "second").unwrap(),
            Some("v2".to_string())
        );
        // Updating "first" invalidates only "first"; "second" stays warm in cache.
        db.entries()
            .set(EntryKind::Prompt, "first", "v1-updated", "u1", 20)
            .unwrap();
        assert_eq!(
            db.entries()
                .find_first_non_empty(EntryKind::Prompt, &["first", "second"])
                .unwrap(),
            Some("first")
        );
    }

    #[test]
    fn rollback_revision_by_id_and_snapshots() {
        let db = Db::open_in_memory().unwrap();
        db.entries()
            .set(EntryKind::Kv, "cfg", "v1", "u1", 10)
            .unwrap();
        db.entries()
            .set(EntryKind::Kv, "cfg", "v2", "u1", 20)
            .unwrap();
        let (total, latest) = db
            .entries()
            .latest_revisions_snapshot(EntryKind::Kv, "cfg", 5)
            .unwrap();
        assert_eq!(total, 2);
        assert_eq!(latest.len(), 2);
        let old_id = latest[1].id;
        assert_eq!(latest[1].value, "v1");

        let (snap_total, rev1) = db
            .entries()
            .revision_snapshot_at(EntryKind::Kv, "cfg", 1)
            .unwrap();
        assert_eq!(snap_total, 2);
        assert_eq!(rev1.unwrap().id, old_id);

        let applied = db
            .entries()
            .rollback_revision_by_id(EntryKind::Kv, "cfg", old_id, "admin", 30)
            .unwrap();
        assert_eq!(
            applied,
            RollbackOutcome::Applied {
                value: "v1".to_string(),
                new_ver: 3,
                total: 3,
            }
        );
        assert_eq!(
            db.entries().get(EntryKind::Kv, "cfg").unwrap().as_deref(),
            Some("v1")
        );
        let missing = db
            .entries()
            .rollback_revision_by_id(EntryKind::Kv, "cfg", 999_999, "admin", 40)
            .unwrap();
        assert_eq!(missing, RollbackOutcome::VersionNotFound { total: 3 });
    }
}
