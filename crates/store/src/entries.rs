//! Logical configuration entries (`entries`), typed revision history (`entry_revisions`),
//! index-backed prefix listing, and cycle-guarded model alias chain resolution.

use rb_core::{DomainError, ErrorKind, Result};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::{Db, next_prefix_bound, sqlite_err, to_u64};

rb_core::locale_text!(TEXT (EntriesText) => {
    max_depth: {
        zh: "模型别名跳转层级过深（最多 {max} 层），请检查 /x set 配置",
        en: "Model alias chain exceeded max depth ({max} hops); check your /x set aliases",
    },
    not_found: {
        zh: "未找到模型别名 {display}（调用链：{chain}），可用 /x set /{suffix} <provider/model> 设置，或发 /x models 查看可用模型",
        en: "Model alias {display} not found (chain: {chain}); set it with /x set /{suffix} <provider/model> or run /x models",
    },
    empty: {
        zh: "模型别名 /{name} 的配置为空，请用 /x set 重新设置",
        en: "Model alias /{name} is empty; reconfigure it with /x set",
    },
    cycle: {
        zh: "检测到模型别名循环引用：{chain}，请用 /x set 修改",
        en: "Cycle detected in model aliases: {chain}; fix with /x set",
    },
});

/// Closed logical domain of a user-managed configuration/KV entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Alias,
    Prompt,
    Cfg,
    Kv,
}

impl EntryKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Alias => "alias",
            Self::Prompt => "prompt",
            Self::Cfg => "cfg",
            Self::Kv => "kv",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "alias" => Some(Self::Alias),
            "prompt" => Some(Self::Prompt),
            "cfg" => Some(Self::Cfg),
            "kv" => Some(Self::Kv),
            _ => None,
        }
    }

    /// Formats a stored `(kind, name)` pair back into its logical key syntax.
    pub fn format_key(self, name: &str) -> String {
        match self {
            Self::Alias => format!("/{name}"),
            Self::Prompt => format!("#{name}"),
            Self::Cfg => format!("${name}"),
            Self::Kv => name.to_string(),
        }
    }
}

/// Normalizes an alias name (`""` or `"/"` -> `"default"`).
pub fn normalize_alias_name(alias: &str) -> String {
    let cleaned = alias.trim_start_matches('/');
    if cleaned.is_empty() {
        "default".to_string()
    } else {
        cleaned.to_string()
    }
}

/// Routes a logical key (`"/alias"`, `"#prompt"`, `"$cfg"`, or plain KV) into `(EntryKind, normalized_name)`.
pub fn parse_logical_key(raw: &str) -> (EntryKind, String) {
    if let Some(rest) = raw.strip_prefix('/') {
        (EntryKind::Alias, normalize_alias_name(rest))
    } else if let Some(rest) = raw.strip_prefix('#') {
        (EntryKind::Prompt, rest.to_string())
    } else if let Some(rest) = raw.strip_prefix('$') {
        (EntryKind::Cfg, rest.to_string())
    } else {
        (EntryKind::Kv, raw.to_string())
    }
}

/// Full persisted entry row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub kind: EntryKind,
    pub name: String,
    pub value: String,
    pub updated_by: String,
    pub updated_at: i64,
}

/// Immutable historical revision recorded for an entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryRevision {
    pub id: i64,
    pub value: String,
    pub updated_by: String,
    pub updated_at: i64,
}

/// Entry counts grouped by [`EntryKind`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct EntryCounts {
    pub alias: usize,
    pub prompt: usize,
    pub cfg: usize,
    pub kv: usize,
}

/// Cross-key recent revision row returned by [`EntriesRepo::recent_revisions`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentRevision {
    pub id: i64,
    pub kind: EntryKind,
    pub name: String,
    pub value: String,
    pub updated_by: String,
    pub updated_at: i64,
}

/// Resolved alias chain output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedChain {
    pub target_spec: String,
    pub chain: Vec<String>,
}

/// Maximum historical revisions retained per `(kind, name)` key on write.
pub const MAX_REVISIONS_PER_KEY: usize = 100;
const MAX_REVISIONS_QUERY_LIMIT: i64 = 500;

/// Outcome of an atomic [`EntriesRepo::rollback_revision`] operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RollbackOutcome {
    EmptyHistory,
    VersionNotFound {
        total: usize,
    },
    Applied {
        value: String,
        new_ver: usize,
        total: usize,
    },
}

/// Typed repository view over `entries` and `entry_revisions` (zero-cost `Copy` wrapper).
#[derive(Debug, Clone, Copy)]
pub struct EntriesRepo<'a> {
    db: &'a Db,
}

const SQL_GET_ENTRY: &str = "SELECT value FROM entries WHERE kind = ?1 AND name = ?2";
const SQL_REV_COUNT: &str = "SELECT COUNT(*) FROM entry_revisions WHERE kind = ?1 AND name = ?2";

fn map_entry_row(kind: EntryKind, row: &rusqlite::Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry {
        kind,
        name: row.get(0)?,
        value: row.get(1)?,
        updated_by: row.get(2)?,
        updated_at: row.get(3)?,
    })
}

fn alias_not_found_err(chain: &[String]) -> DomainError {
    let last = chain.last().map_or("", String::as_str);
    let set_suffix = last.trim_start_matches('/');
    let display_buf;
    let display = if set_suffix.is_empty() {
        "/"
    } else {
        display_buf = format!("/{set_suffix}");
        display_buf.as_str()
    };
    let chain_fmt = format_alias_chain(chain);
    DomainError::i18n_tpl(
        ErrorKind::NotFound,
        |loc| TEXT.get(loc).not_found,
        &[
            ("display", display),
            ("chain", &chain_fmt),
            ("suffix", set_suffix),
        ],
    )
}

fn alias_empty_err(name: &str) -> DomainError {
    DomainError::i18n_tpl(
        ErrorKind::InvalidInput,
        |loc| TEXT.get(loc).empty,
        &[("name", name)],
    )
}

fn alias_cycle_err(chain: &[String]) -> DomainError {
    let chain_fmt = format_alias_chain(chain);
    DomainError::i18n_tpl(
        ErrorKind::InvalidInput,
        |loc| TEXT.get(loc).cycle,
        &[("chain", &chain_fmt)],
    )
}

fn alias_depth_err(max_hops: usize) -> DomainError {
    DomainError::i18n_tpl(
        ErrorKind::InvalidInput,
        |loc| TEXT.get(loc).max_depth,
        &[("max", &max_hops.to_string())],
    )
}

impl<'a> EntriesRepo<'a> {
    pub(crate) const fn new(db: &'a Db) -> Self {
        Self { db }
    }

    /// Reads an entry value from the coherent cache without touching SQLite when hot.
    pub fn get_cached(&self, kind: EntryKind, name: &str) -> crate::CacheLookup<String> {
        self.db.cached_entry(kind, name)
    }

    /// Reads multiple entries from the coherent cache only when every key is cached.
    pub fn get_batch_cached(&self, kind: EntryKind, names: &[&str]) -> Option<Vec<Option<String>>> {
        if names.is_empty() {
            return Some(Vec::new());
        }
        let mut out = Vec::with_capacity(names.len());
        for &name in names {
            match self.db.cached_entry(kind, name) {
                crate::CacheLookup::Hit(val) => out.push(val),
                crate::CacheLookup::Miss => return None,
            }
        }
        Some(out)
    }

    /// Reads a single entry value using the coherent 30s cache backed by SQLite.
    pub fn get(&self, kind: EntryKind, name: &str) -> Result<Option<String>> {
        if let crate::CacheLookup::Hit(hit) = self.db.cached_entry(kind, name) {
            return Ok(hit);
        }
        let cache_gen = self.db.entries_cache_gen();
        let val = self.db.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(SQL_GET_ENTRY)
                .map_err(sqlite_err("prepare get entry"))?;
            stmt.query_row(params![kind.as_str(), name], |row| row.get::<_, String>(0))
                .optional()
                .map_err(sqlite_err("get entry"))
        })?;
        self.db
            .cache_entry_if_gen(cache_gen, kind, name, val.clone());
        Ok(val)
    }

    /// Checks whether a non-empty entry exists at `(kind, name)` without cloning the value on cache hit.
    pub fn has_non_empty(&self, kind: EntryKind, name: &str) -> Result<bool> {
        if let crate::CacheLookup::Hit(hit) = self.db.cached_entry(kind, name) {
            return Ok(hit.is_some_and(|v| !v.trim().is_empty()));
        }
        let cache_gen = self.db.entries_cache_gen();
        let val = self.db.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(SQL_GET_ENTRY)
                .map_err(sqlite_err("prepare has_non_empty entry"))?;
            stmt.query_row(params![kind.as_str(), name], |row| row.get::<_, String>(0))
                .optional()
                .map_err(sqlite_err("has_non_empty entry"))
        })?;
        let present = val.as_deref().is_some_and(|s| !s.trim().is_empty());
        self.db.cache_entry_if_gen(cache_gen, kind, name, val);
        Ok(present)
    }

    /// Returns the first name in `names` whose entry exists and is non-whitespace, populating cache on misses.
    pub fn find_first_non_empty<'n>(
        &self,
        kind: EntryKind,
        names: &[&'n str],
    ) -> Result<Option<&'n str>> {
        if names.is_empty() {
            return Ok(None);
        }
        let mut misses = Vec::new();
        let mut first_cached_hit: Option<&'n str> = None;
        for &name in names {
            match self.db.cached_entry(kind, name) {
                crate::CacheLookup::Hit(Some(v)) if !v.trim().is_empty() => {
                    if misses.is_empty() {
                        return Ok(Some(name));
                    }
                    first_cached_hit = Some(name);
                    break;
                }
                crate::CacheLookup::Hit(_) => {}
                crate::CacheLookup::Miss => misses.push(name),
            }
        }
        if misses.is_empty() {
            return Ok(first_cached_hit);
        }
        let cache_gen = self.db.entries_cache_gen();
        let mut fetched = Vec::with_capacity(misses.len());
        let found = self.db.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(SQL_GET_ENTRY)
                .map_err(sqlite_err("prepare find_first_non_empty entry"))?;
            for &name in &misses {
                let val = stmt
                    .query_row(params![kind.as_str(), name], |row| row.get::<_, String>(0))
                    .optional()
                    .map_err(sqlite_err("query find_first_non_empty entry"))?;
                let non_empty = val.as_deref().is_some_and(|s| !s.trim().is_empty());
                fetched.push((kind, name.to_string(), val));
                if non_empty {
                    return Ok(Some(name));
                }
            }
            Ok(None)
        })?;
        self.db.cache_entries_if_gen(cache_gen, fetched);
        Ok(found.or(first_cached_hit))
    }

    /// Reads multiple entries of `kind` in order using the coherent cache and one SQLite pass for misses.
    pub fn get_batch(&self, kind: EntryKind, names: &[&str]) -> Result<Vec<Option<String>>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(names.len());
        let mut misses = Vec::new();
        for (idx, &name) in names.iter().enumerate() {
            if let crate::CacheLookup::Hit(hit) = self.db.cached_entry(kind, name) {
                out.push(hit);
            } else {
                out.push(None);
                misses.push((idx, name));
            }
        }
        if misses.is_empty() {
            return Ok(out);
        }
        let cache_gen = self.db.entries_cache_gen();
        let fetched = self.db.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(SQL_GET_ENTRY)
                .map_err(sqlite_err("prepare get_batch entries"))?;
            let mut rows = Vec::with_capacity(misses.len());
            for &(idx, name) in &misses {
                let val = stmt
                    .query_row(params![kind.as_str(), name], |row| row.get::<_, String>(0))
                    .optional()
                    .map_err(sqlite_err("query get_batch entries"))?;
                rows.push((idx, name, val));
            }
            Ok(rows)
        })?;
        let mut to_cache = Vec::with_capacity(fetched.len());
        for (idx, name, val) in fetched {
            out[idx].clone_from(&val);
            to_cache.push((kind, name.to_string(), val));
        }
        self.db.cache_entries_if_gen(cache_gen, to_cache);
        Ok(out)
    }

    /// Lists entries under `kind` matching optional name `prefix` using an index-backed range scan.
    pub fn list(&self, kind: EntryKind, prefix: &str, limit: usize) -> Result<Vec<Entry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let capped = i64::try_from(limit).unwrap_or(i64::MAX);
        self.db.with_read_conn(|conn| {
            let (sql, upper) = if prefix.is_empty() {
                (
                    "SELECT name, value, updated_by, updated_at
                     FROM entries WHERE kind = ?1
                     ORDER BY name ASC LIMIT ?2",
                    None,
                )
            } else if let Some(upper) = next_prefix_bound(prefix) {
                (
                    "SELECT name, value, updated_by, updated_at
                     FROM entries
                     WHERE kind = ?1 AND name >= ?2 AND name < ?3
                     ORDER BY name ASC LIMIT ?4",
                    Some(upper),
                )
            } else {
                (
                    "SELECT name, value, updated_by, updated_at
                     FROM entries
                     WHERE kind = ?1 AND name >= ?2
                     ORDER BY name ASC LIMIT ?3",
                    None,
                )
            };
            let mut stmt = conn
                .prepare_cached(sql)
                .map_err(sqlite_err("prepare list entries"))?;
            let mapper = |r: &rusqlite::Row<'_>| map_entry_row(kind, r);
            let rows = if prefix.is_empty() {
                stmt.query_map(params![kind.as_str(), capped], mapper)
            } else if let Some(upper) = upper {
                stmt.query_map(params![kind.as_str(), prefix, upper, capped], mapper)
            } else {
                stmt.query_map(params![kind.as_str(), prefix, capped], mapper)
            }
            .map_err(sqlite_err("query list entries"))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(sqlite_err("read entry row"))?);
            }
            Ok(out)
        })
    }

    /// Returns entry counts grouped by [`EntryKind`] in a single aggregate scan.
    pub fn count_by_kind(&self) -> Result<EntryCounts> {
        self.db.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare_cached("SELECT kind, COUNT(*) FROM entries GROUP BY kind")
                .map_err(sqlite_err("prepare count entries by kind"))?;
            let mut rows = stmt
                .query([])
                .map_err(sqlite_err("query count entries by kind"))?;
            let mut counts = EntryCounts::default();
            while let Some(row) = rows
                .next()
                .map_err(sqlite_err("read count entries by kind"))?
            {
                let kind_raw = row
                    .get_ref(0)
                    .map_err(sqlite_err("read entry kind ref"))?
                    .as_str()
                    .map_err(|e| sqlite_err("decode entry kind")(e.into()))?;
                let kind = EntryKind::parse(kind_raw);
                let n = usize::try_from(to_u64(
                    row.get::<_, i64>(1)
                        .map_err(sqlite_err("read entry count"))?,
                ))
                .unwrap_or(usize::MAX);
                match kind {
                    Some(EntryKind::Alias) => counts.alias = n,
                    Some(EntryKind::Prompt) => counts.prompt = n,
                    Some(EntryKind::Cfg) => counts.cfg = n,
                    Some(EntryKind::Kv) => counts.kv = n,
                    None => {}
                }
            }
            Ok(counts)
        })
    }

    /// Counts entries under `kind` matching optional name `prefix` using an index-backed range scan.
    pub fn count_prefix(&self, kind: EntryKind, prefix: &str) -> Result<usize> {
        self.db.with_read_conn(|conn| {
            let (sql, upper) = if prefix.is_empty() {
                ("SELECT COUNT(*) FROM entries WHERE kind = ?1", None)
            } else if let Some(upper) = next_prefix_bound(prefix) {
                (
                    "SELECT COUNT(*) FROM entries WHERE kind = ?1 AND name >= ?2 AND name < ?3",
                    Some(upper),
                )
            } else {
                (
                    "SELECT COUNT(*) FROM entries WHERE kind = ?1 AND name >= ?2",
                    None,
                )
            };
            let mut stmt = conn
                .prepare_cached(sql)
                .map_err(sqlite_err("prepare count entries"))?;
            let cnt: i64 = if prefix.is_empty() {
                stmt.query_row(params![kind.as_str()], |row| row.get(0))
            } else if let Some(upper) = upper {
                stmt.query_row(params![kind.as_str(), prefix, upper], |row| row.get(0))
            } else {
                stmt.query_row(params![kind.as_str(), prefix], |row| row.get(0))
            }
            .map_err(sqlite_err("count entries"))?;
            Ok(usize::try_from(to_u64(cnt)).unwrap_or(usize::MAX))
        })
    }

    /// Atomically upserts an entry, appends an immutable revision, retains newest 100 revisions per key,
    /// and invalidates the coherent cache strictly after commit.
    pub fn set(
        &self,
        kind: EntryKind,
        name: &str,
        value: &str,
        updated_by: &str,
        now_unix: i64,
    ) -> Result<()> {
        const MAX_ENTRY_KEY_BYTES: usize = 256;
        const MAX_ENTRY_VALUE_BYTES: usize = 64 * 1024;
        if name.len() > MAX_ENTRY_KEY_BYTES {
            return Err(rb_core::DomainError::bad_input(format!(
                "entry key exceeds {MAX_ENTRY_KEY_BYTES} bytes limit"
            )));
        }
        if value.len() > MAX_ENTRY_VALUE_BYTES {
            return Err(rb_core::DomainError::bad_input(format!(
                "entry value exceeds {MAX_ENTRY_VALUE_BYTES} bytes limit"
            )));
        }
        self.db.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sqlite_err("begin entries::set"))?;
            upsert_and_insert_revision_tx(&tx, kind, name, value, updated_by, now_unix)?;
            tx.commit().map_err(sqlite_err("commit entries::set"))?;
            Ok(())
        })?;
        self.db.invalidate_entry(kind, name);
        Ok(())
    }

    /// Atomically resolves 1-based revision `version_1based` and applies it as a new revision.
    pub fn rollback_revision(
        &self,
        kind: EntryKind,
        name: &str,
        version_1based: usize,
        updated_by: &str,
        now_unix: i64,
    ) -> Result<RollbackOutcome> {
        let outcome = self.db.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sqlite_err("begin rollback_revision"))?;
            let total_i64: i64 = {
                let mut cnt_stmt = tx
                    .prepare_cached(SQL_REV_COUNT)
                    .map_err(sqlite_err("prepare rollback revision_count"))?;
                cnt_stmt
                    .query_row(params![kind.as_str(), name], |row| row.get(0))
                    .map_err(sqlite_err("query rollback revision_count"))?
            };
            let total = usize::try_from(to_u64(total_i64)).unwrap_or(usize::MAX);
            if total == 0 {
                return Ok(RollbackOutcome::EmptyHistory);
            }
            if version_1based == 0 || version_1based > total {
                return Ok(RollbackOutcome::VersionNotFound { total });
            }
            let offset = i64::try_from(version_1based - 1).unwrap_or(i64::MAX);
            let value_opt: Option<String> = {
                let mut rev_stmt = tx
                    .prepare_cached(
                        "SELECT value
                         FROM entry_revisions
                         WHERE kind = ?1 AND name = ?2
                         ORDER BY id ASC
                         LIMIT 1 OFFSET ?3",
                    )
                    .map_err(sqlite_err("prepare rollback revision_at"))?;
                rev_stmt
                    .query_row(params![kind.as_str(), name, offset], |row| row.get(0))
                    .optional()
                    .map_err(sqlite_err("query rollback revision_at"))?
            };
            let Some(value) = value_opt else {
                return Ok(RollbackOutcome::VersionNotFound { total });
            };
            upsert_and_insert_revision_tx(&tx, kind, name, &value, updated_by, now_unix)?;
            tx.commit()
                .map_err(sqlite_err("commit rollback_revision"))?;
            let new_ver = total.saturating_add(1).min(MAX_REVISIONS_PER_KEY);
            Ok(RollbackOutcome::Applied {
                value,
                new_ver,
                total: new_ver,
            })
        })?;
        if matches!(outcome, RollbackOutcome::Applied { .. }) {
            self.db.invalidate_entry(kind, name);
        }
        Ok(outcome)
    }

    /// Atomically rolls back `(kind, name)` to a specific immutable revision `rev_id`,
    /// avoiding 1-based version drift when concurrent edits trim older revisions.
    pub fn rollback_revision_by_id(
        &self,
        kind: EntryKind,
        name: &str,
        rev_id: i64,
        updated_by: &str,
        now_unix: i64,
    ) -> Result<RollbackOutcome> {
        let outcome = self.db.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sqlite_err("begin rollback_revision_by_id"))?;
            let value_opt: Option<String> = {
                let mut rev_stmt = tx
                    .prepare_cached(
                        "SELECT value
                         FROM entry_revisions
                         WHERE kind = ?1 AND name = ?2 AND id = ?3",
                    )
                    .map_err(sqlite_err("prepare rollback_revision_by_id lookup"))?;
                rev_stmt
                    .query_row(params![kind.as_str(), name, rev_id], |row| row.get(0))
                    .optional()
                    .map_err(sqlite_err("query rollback_revision_by_id lookup"))?
            };
            let Some(value) = value_opt else {
                let total_i64: i64 = {
                    let mut cnt_stmt = tx
                        .prepare_cached(SQL_REV_COUNT)
                        .map_err(sqlite_err("prepare rollback_revision_by_id count"))?;
                    cnt_stmt
                        .query_row(params![kind.as_str(), name], |row| row.get(0))
                        .map_err(sqlite_err("query rollback_revision_by_id count"))?
                };
                let total = usize::try_from(to_u64(total_i64)).unwrap_or(usize::MAX);
                return if total == 0 {
                    Ok(RollbackOutcome::EmptyHistory)
                } else {
                    Ok(RollbackOutcome::VersionNotFound { total })
                };
            };
            upsert_and_insert_revision_tx(&tx, kind, name, &value, updated_by, now_unix)?;
            let new_total_i64: i64 = {
                let mut cnt_stmt = tx
                    .prepare_cached(SQL_REV_COUNT)
                    .map_err(sqlite_err("prepare rollback_revision_by_id post-count"))?;
                cnt_stmt
                    .query_row(params![kind.as_str(), name], |row| row.get(0))
                    .map_err(sqlite_err("query rollback_revision_by_id post-count"))?
            };
            tx.commit()
                .map_err(sqlite_err("commit rollback_revision_by_id"))?;
            let new_ver = usize::try_from(to_u64(new_total_i64)).unwrap_or(MAX_REVISIONS_PER_KEY);
            Ok(RollbackOutcome::Applied {
                value,
                new_ver,
                total: new_ver,
            })
        })?;
        if matches!(outcome, RollbackOutcome::Applied { .. }) {
            self.db.invalidate_entry(kind, name);
        }
        Ok(outcome)
    }

    /// Deletes an entry (returns `true` if deleted) and invalidates cache strictly after commit.
    pub fn delete(&self, kind: EntryKind, name: &str) -> Result<bool> {
        let deleted = self.db.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached("DELETE FROM entries WHERE kind = ?1 AND name = ?2")
                .map_err(sqlite_err("prepare delete entry"))?;
            let count = stmt
                .execute(params![kind.as_str(), name])
                .map_err(sqlite_err("delete entry"))?;
            Ok(count > 0)
        })?;
        if deleted {
            self.db.invalidate_entry(kind, name);
        }
        Ok(deleted)
    }

    /// Returns up to 500 typed revisions in chronological order (oldest -> newest).
    pub fn revisions(&self, kind: EntryKind, name: &str) -> Result<Vec<EntryRevision>> {
        let mut out = self.db.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT id, value, updated_by, updated_at
                     FROM entry_revisions
                     WHERE kind = ?1 AND name = ?2
                     ORDER BY id DESC
                     LIMIT ?3",
                )
                .map_err(sqlite_err("prepare get entry_revisions"))?;
            let rows = stmt
                .query_map(
                    params![kind.as_str(), name, MAX_REVISIONS_QUERY_LIMIT],
                    |row| {
                        Ok(EntryRevision {
                            id: row.get(0)?,
                            value: row.get(1)?,
                            updated_by: row.get(2)?,
                            updated_at: row.get(3)?,
                        })
                    },
                )
                .map_err(sqlite_err("query entry_revisions"))?;
            let mut out = Vec::new();
            for item in rows {
                out.push(item.map_err(sqlite_err("read entry_revision row"))?);
            }
            Ok(out)
        })?;
        out.reverse();
        Ok(out)
    }

    /// Counts recorded revisions for `(kind, name)` using `idx_entry_revisions_lookup`.
    pub fn revision_count(&self, kind: EntryKind, name: &str) -> Result<usize> {
        self.db.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(SQL_REV_COUNT)
                .map_err(sqlite_err("prepare revision_count"))?;
            let cnt: i64 = stmt
                .query_row(params![kind.as_str(), name], |row| row.get(0))
                .map_err(sqlite_err("query revision_count"))?;
            Ok(usize::try_from(to_u64(cnt)).unwrap_or(usize::MAX))
        })
    }

    /// Returns up to `limit` newest revisions for `(kind, name)` in reverse chronological order (newest -> oldest).
    pub fn latest_revisions(
        &self,
        kind: EntryKind,
        name: &str,
        limit: usize,
    ) -> Result<Vec<EntryRevision>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let capped = i64::try_from(limit).unwrap_or(i64::MAX);
        self.db.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT id, value, updated_by, updated_at
                     FROM entry_revisions
                     WHERE kind = ?1 AND name = ?2
                     ORDER BY id DESC
                     LIMIT ?3",
                )
                .map_err(sqlite_err("prepare latest_revisions"))?;
            let rows = stmt
                .query_map(params![kind.as_str(), name, capped], |row| {
                    Ok(EntryRevision {
                        id: row.get(0)?,
                        value: row.get(1)?,
                        updated_by: row.get(2)?,
                        updated_at: row.get(3)?,
                    })
                })
                .map_err(sqlite_err("query latest_revisions"))?;
            let mut out = Vec::new();
            for item in rows {
                out.push(item.map_err(sqlite_err("read latest_revision row"))?);
            }
            Ok(out)
        })
    }

    /// Returns `(total_count, latest_revisions)` from a single consistent read snapshot.
    pub fn latest_revisions_snapshot(
        &self,
        kind: EntryKind,
        name: &str,
        limit: usize,
    ) -> Result<(usize, Vec<EntryRevision>)> {
        let capped = i64::try_from(limit).unwrap_or(i64::MAX);
        self.db.with_read_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Deferred)
                .map_err(sqlite_err("begin latest_revisions_snapshot"))?;
            let total_i64: i64 = {
                let mut cnt_stmt = tx
                    .prepare_cached(SQL_REV_COUNT)
                    .map_err(sqlite_err("prepare latest_revisions_snapshot count"))?;
                cnt_stmt
                    .query_row(params![kind.as_str(), name], |row| row.get(0))
                    .map_err(sqlite_err("query latest_revisions_snapshot count"))?
            };
            let total = usize::try_from(to_u64(total_i64)).unwrap_or(usize::MAX);
            let out = if limit == 0 || total == 0 {
                Vec::new()
            } else {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT id, value, updated_by, updated_at
                         FROM entry_revisions
                         WHERE kind = ?1 AND name = ?2
                         ORDER BY id DESC
                         LIMIT ?3",
                    )
                    .map_err(sqlite_err("prepare latest_revisions_snapshot list"))?;
                let rows = stmt
                    .query_map(params![kind.as_str(), name, capped], |row| {
                        Ok(EntryRevision {
                            id: row.get(0)?,
                            value: row.get(1)?,
                            updated_by: row.get(2)?,
                            updated_at: row.get(3)?,
                        })
                    })
                    .map_err(sqlite_err("query latest_revisions_snapshot list"))?;
                let mut list = Vec::new();
                for item in rows {
                    list.push(item.map_err(sqlite_err("read latest_revisions_snapshot row"))?);
                }
                list
            };
            let _ = tx.commit();
            Ok((total, out))
        })
    }

    /// Fetches the 1-based chronological revision (`1` = oldest, `total` = newest).
    pub fn revision_at(
        &self,
        kind: EntryKind,
        name: &str,
        version_1based: usize,
    ) -> Result<Option<EntryRevision>> {
        if version_1based == 0 {
            return Ok(None);
        }
        let offset = i64::try_from(version_1based - 1).unwrap_or(i64::MAX);
        self.db.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT id, value, updated_by, updated_at
                     FROM entry_revisions
                     WHERE kind = ?1 AND name = ?2
                     ORDER BY id ASC
                     LIMIT 1 OFFSET ?3",
                )
                .map_err(sqlite_err("prepare revision_at"))?;
            stmt.query_row(params![kind.as_str(), name, offset], |row| {
                Ok(EntryRevision {
                    id: row.get(0)?,
                    value: row.get(1)?,
                    updated_by: row.get(2)?,
                    updated_at: row.get(3)?,
                })
            })
            .optional()
            .map_err(sqlite_err("query revision_at"))
        })
    }

    /// Fetches `(total_count, revision_at)` from a single consistent read snapshot.
    pub fn revision_snapshot_at(
        &self,
        kind: EntryKind,
        name: &str,
        version_1based: usize,
    ) -> Result<(usize, Option<EntryRevision>)> {
        self.db.with_read_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Deferred)
                .map_err(sqlite_err("begin revision_snapshot_at"))?;
            let total_i64: i64 = {
                let mut cnt_stmt = tx
                    .prepare_cached(SQL_REV_COUNT)
                    .map_err(sqlite_err("prepare revision_snapshot_at count"))?;
                cnt_stmt
                    .query_row(params![kind.as_str(), name], |row| row.get(0))
                    .map_err(sqlite_err("query revision_snapshot_at count"))?
            };
            let total = usize::try_from(to_u64(total_i64)).unwrap_or(usize::MAX);
            let rev = if version_1based == 0 || version_1based > total {
                None
            } else {
                let offset = i64::try_from(version_1based - 1).unwrap_or(i64::MAX);
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT id, value, updated_by, updated_at
                         FROM entry_revisions
                         WHERE kind = ?1 AND name = ?2
                         ORDER BY id ASC
                         LIMIT 1 OFFSET ?3",
                    )
                    .map_err(sqlite_err("prepare revision_snapshot_at get"))?;
                stmt.query_row(params![kind.as_str(), name, offset], |row| {
                    Ok(EntryRevision {
                        id: row.get(0)?,
                        value: row.get(1)?,
                        updated_by: row.get(2)?,
                        updated_at: row.get(3)?,
                    })
                })
                .optional()
                .map_err(sqlite_err("query revision_snapshot_at get"))?
            };
            let _ = tx.commit();
            Ok((total, rev))
        })
    }

    /// Returns up to `limit` most recent revisions across all keys (newest -> oldest).
    pub fn recent_revisions(&self, limit: usize) -> Result<Vec<RecentRevision>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let capped = i64::try_from(limit).unwrap_or(i64::MAX);
        self.db.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT id, kind, name, value, updated_by, updated_at
                     FROM entry_revisions
                     ORDER BY id DESC
                     LIMIT ?1",
                )
                .map_err(sqlite_err("prepare recent_revisions"))?;
            let mut rows = stmt
                .query(params![capped])
                .map_err(sqlite_err("query recent_revisions"))?;
            let mut out = Vec::new();
            while let Some(row) = rows
                .next()
                .map_err(sqlite_err("read recent_revision row"))?
            {
                let kind_raw = row
                    .get_ref(1)
                    .map_err(sqlite_err("read recent_revision kind ref"))?
                    .as_str()
                    .map_err(|e| sqlite_err("decode recent_revision kind")(e.into()))?;
                let Some(kind) = EntryKind::parse(kind_raw) else {
                    continue;
                };
                out.push(RecentRevision {
                    id: row.get(0).map_err(sqlite_err("read recent_revision id"))?,
                    kind,
                    name: row
                        .get(2)
                        .map_err(sqlite_err("read recent_revision name"))?,
                    value: row
                        .get(3)
                        .map_err(sqlite_err("read recent_revision value"))?,
                    updated_by: row
                        .get(4)
                        .map_err(sqlite_err("read recent_revision updated_by"))?,
                    updated_at: row
                        .get(5)
                        .map_err(sqlite_err("read recent_revision updated_at"))?,
                });
            }
            Ok(out)
        })
    }

    /// Resolves an alias chain purely from the coherent cache or direct `provider/model` spec.
    /// Returns `None` if any alias hop is absent from cache.
    pub fn resolve_alias_cached(
        &self,
        start: &str,
        max_hops: usize,
    ) -> Option<Result<ResolvedChain>> {
        walk_alias_chain(start, max_hops, |name| {
            match self.db.cached_entry(EntryKind::Alias, name) {
                crate::CacheLookup::Hit(val) => Some(Ok(val)),
                crate::CacheLookup::Miss => None,
            }
        })
    }

    /// Resolves alias chains up to `max_hops` (`42`), short-circuiting direct `provider/model` specs
    /// and coherent cache hits before falling back to a SQLite read snapshot.
    pub fn resolve_alias(&self, start: &str, max_hops: usize) -> Result<ResolvedChain> {
        if let Some(hit) = self.resolve_alias_cached(start, max_hops) {
            return hit;
        }

        let cache_gen = self.db.entries_cache_gen();
        let mut fetched_hops = Vec::new();
        let result = self.db.with_read_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Deferred)
                .map_err(sqlite_err("begin read snapshot for resolve_alias"))?;
            let resolved = {
                let mut stmt = tx
                    .prepare_cached("SELECT value FROM entries WHERE kind = 'alias' AND name = ?1")
                    .map_err(sqlite_err("prepare resolve_alias"))?;
                let walked = walk_alias_chain(start, max_hops, |name| {
                    let res = stmt
                        .query_row(params![name], |row| row.get::<_, String>(0))
                        .optional()
                        .map_err(sqlite_err("query resolve_alias"));
                    if let Ok(ref raw_val) = res {
                        fetched_hops.push((EntryKind::Alias, name.to_string(), raw_val.clone()));
                    }
                    Some(res)
                });
                walked.unwrap_or_else(|| Err(alias_not_found_err(&[start.to_string()])))?
            };
            let _ = tx.commit();
            Ok(resolved)
        });
        self.db.cache_entries_if_gen(cache_gen, fetched_hops);
        result
    }
}

fn walk_alias_chain(
    start: &str,
    max_hops: usize,
    mut lookup: impl FnMut(&str) -> Option<Result<Option<String>>>,
) -> Option<Result<ResolvedChain>> {
    let mut name = normalize_alias_name(start);
    if name.contains('/') {
        return Some(Ok(ResolvedChain {
            target_spec: name,
            chain: vec![start.to_string()],
        }));
    }
    let mut chain = vec![start.to_string()];
    while !name.contains('/') {
        if chain.len() > max_hops {
            return Some(Err(alias_depth_err(max_hops)));
        }
        let raw_val = match lookup(&name)? {
            Ok(v) => v,
            Err(err) => return Some(Err(err)),
        };
        let Some(raw_val) = raw_val else {
            return Some(Err(alias_not_found_err(&chain)));
        };
        let trimmed = raw_val.trim();
        if trimmed.is_empty() {
            return Some(Err(alias_empty_err(&name)));
        }
        let next = normalize_alias_name(trimmed);
        let cycle = chain.iter().any(|c| normalize_alias_name(c) == next);
        chain.push(next.clone());
        if cycle {
            return Some(Err(alias_cycle_err(&chain)));
        }
        name = next;
    }
    Some(Ok(ResolvedChain {
        target_spec: name,
        chain,
    }))
}

fn upsert_and_insert_revision_tx(
    tx: &rusqlite::Transaction<'_>,
    kind: EntryKind,
    name: &str,
    value: &str,
    updated_by: &str,
    now_unix: i64,
) -> Result<()> {
    {
        let mut upsert = tx
            .prepare_cached(
                "INSERT INTO entries (kind, name, value, updated_by, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(kind, name) DO UPDATE SET
                   value      = excluded.value,
                   updated_by = excluded.updated_by,
                   updated_at = excluded.updated_at",
            )
            .map_err(sqlite_err("prepare upsert entry"))?;
        upsert
            .execute(params![kind.as_str(), name, value, updated_by, now_unix])
            .map_err(sqlite_err("upsert entry"))?;

        let mut insert_rev = tx
            .prepare_cached(
                "INSERT INTO entry_revisions (kind, name, value, updated_by, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .map_err(sqlite_err("prepare insert entry_revision"))?;
        insert_rev
            .execute(params![kind.as_str(), name, value, updated_by, now_unix])
            .map_err(sqlite_err("insert entry_revision"))?;

        let mut trim_rev = tx
            .prepare_cached(
                "DELETE FROM entry_revisions
                 WHERE kind = ?1 AND name = ?2 AND id <= (
                     SELECT id FROM entry_revisions
                     WHERE kind = ?1 AND name = ?2
                     ORDER BY id DESC
                     LIMIT 1 OFFSET ?3
                 )",
            )
            .map_err(sqlite_err("prepare trim entry_revisions"))?;
        trim_rev
            .execute(params![
                kind.as_str(),
                name,
                i64::try_from(MAX_REVISIONS_PER_KEY).unwrap_or(100)
            ])
            .map_err(sqlite_err("trim entry_revisions"))?;
    }
    Ok(())
}

/// Formats a resolved alias chain (`"/a -> /b -> /c"`).
pub fn format_alias_chain(chain: &[String]) -> String {
    chain
        .iter()
        .map(|s| format!("/{}", s.trim_start_matches('/')))
        .collect::<Vec<_>>()
        .join(" -> ")
}
