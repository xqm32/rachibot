//! Logical configuration entries (`entries`), typed revision history (`entry_revisions`),
//! index-backed prefix listing, and cycle-guarded model alias chain resolution.

use std::collections::HashSet;
use std::sync::Arc;

use rb_core::i18n::LocaleTable;
use rb_core::{DomainError, ErrorKind, Result};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::cache::CacheLookup;
use crate::{Db, next_prefix_bound, sqlite_err};

const MAX_REVISIONS_PER_ENTRY: i64 = 42;

struct EntriesText {
    missing_model: &'static str,
    max_depth: &'static str,
    not_found: &'static str,
    empty: &'static str,
    cycle: &'static str,
}

static TEXT: LocaleTable<EntriesText> = LocaleTable {
    zh: &EntriesText {
        missing_model: "未指定模型，请在消息开头加上 /别名 或 /provider/model\n示例：/x/g 你好",
        max_depth: "模型别名跳转层级过深（最多 {max} 层），请检查 /x set 配置",
        not_found: "未找到模型别名 {display}（调用链：{chain}），可用 /x set /{suffix} <provider/model> 设置，或发 /x list models 查看可用模型",
        empty: "模型别名 /{name} 的配置为空，请用 /x set 重新设置",
        cycle: "检测到模型别名循环引用：{chain}，请用 /x set 修改",
    },
    en: &EntriesText {
        missing_model: "No model specified. Prefix your message with /alias or /provider/model\nExample: /x/g hello",
        max_depth: "Model alias chain exceeded max depth ({max} hops); check your /x set aliases",
        not_found: "Model alias {display} not found (chain: {chain}); set it with /x set /{suffix} <provider/model> or run /x list models",
        empty: "Model alias /{name} is empty; reconfigure it with /x set",
        cycle: "Cycle detected in model aliases: {chain}; fix with /x set",
    },
};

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
        (EntryKind::Cfg, rest.trim_start_matches('$').to_string())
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

/// Resolved alias chain output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedChain {
    pub target_spec: String,
    pub chain: Vec<String>,
}

/// Typed repository view over `entries` and `entry_revisions` (zero-cost `Copy` wrapper).
#[derive(Debug, Clone, Copy)]
pub struct EntriesRepo<'a> {
    db: &'a Db,
}

impl<'a> EntriesRepo<'a> {
    pub(crate) const fn new(db: &'a Db) -> Self {
        Self { db }
    }

    /// Reads an entry value as a shared `Arc<str>` via O(1) hot cache and read-only WAL connection.
    pub fn get_arc(&self, kind: EntryKind, name: &str) -> Result<Option<Arc<str>>> {
        match self.db.caches.get_entry(kind, name) {
            CacheLookup::Present(v) => return Ok(Some(v)),
            CacheLookup::Absent => return Ok(None),
            CacheLookup::Miss => {}
        }
        let val = self.db.with_read(|conn| {
            let mut stmt = conn
                .prepare_cached("SELECT value FROM entries WHERE kind = ?1 AND name = ?2")
                .map_err(sqlite_err("prepare get entry"))?;
            stmt.query_row(params![kind.as_str(), name], |row| row.get::<_, String>(0))
                .optional()
                .map_err(sqlite_err("get entry"))
        })?;
        let arc_val: Option<Arc<str>> = val.map(Arc::from);
        self.db.caches.put_entry(kind, name, arc_val.clone());
        Ok(arc_val)
    }

    /// Reads a single entry value via O(1) hot cache + read-only WAL connection.
    pub fn get(&self, kind: EntryKind, name: &str) -> Result<Option<String>> {
        Ok(self.get_arc(kind, name)?.map(|v| v.as_ref().to_string()))
    }

    /// Reads multiple entries of `kind` in order, resolving hits from the O(1) hot cache without cloning.
    pub fn get_batch(&self, kind: EntryKind, names: &[&str]) -> Result<Vec<Option<Arc<str>>>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let (mut out, missing_indices) = self.db.caches.get_entries_batch(kind, names);

        if !missing_indices.is_empty() {
            let fetched = self.db.with_read(|conn| {
                let mut stmt = conn
                    .prepare_cached("SELECT value FROM entries WHERE kind = ?1 AND name = ?2")
                    .map_err(sqlite_err("prepare get_batch entries"))?;
                let mut res = Vec::with_capacity(missing_indices.len());
                for &idx in &missing_indices {
                    let val = stmt
                        .query_row(params![kind.as_str(), names[idx]], |row| {
                            row.get::<_, String>(0)
                        })
                        .optional()
                        .map_err(sqlite_err("query get_batch entries"))?;
                    res.push((idx, val));
                }
                Ok(res)
            })?;
            for (idx, val) in fetched {
                let arc_val: Option<Arc<str>> = val.map(Arc::from);
                self.db.caches.put_entry(kind, names[idx], arc_val.clone());
                out[idx] = arc_val;
            }
        }

        Ok(out)
    }

    /// Lists entries under `kind` matching optional name `prefix` using an index-backed range scan.
    pub fn list(&self, kind: EntryKind, prefix: &str, limit: usize) -> Result<Vec<Entry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let capped = i64::try_from(limit).unwrap_or(i64::MAX);
        self.db.with_read(|conn| {
            let mut out = Vec::new();
            let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Entry> {
                Ok(Entry {
                    kind,
                    name: row.get(0)?,
                    value: row.get(1)?,
                    updated_by: row.get(2)?,
                    updated_at: row.get(3)?,
                })
            };
            if prefix.is_empty() {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT name, value, updated_by, updated_at
                         FROM entries WHERE kind = ?1
                         ORDER BY name ASC LIMIT ?2",
                    )
                    .map_err(sqlite_err("prepare list entries"))?;
                let rows = stmt
                    .query_map(params![kind.as_str(), capped], map_row)
                    .map_err(sqlite_err("query list entries"))?;
                for r in rows {
                    out.push(r.map_err(sqlite_err("read entry row"))?);
                }
            } else if let Some(upper) = next_prefix_bound(prefix) {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT name, value, updated_by, updated_at
                         FROM entries
                         WHERE kind = ?1 AND name >= ?2 AND name < ?3
                         ORDER BY name ASC LIMIT ?4",
                    )
                    .map_err(sqlite_err("prepare list prefix entries"))?;
                let rows = stmt
                    .query_map(params![kind.as_str(), prefix, upper, capped], map_row)
                    .map_err(sqlite_err("query list prefix entries"))?;
                for r in rows {
                    out.push(r.map_err(sqlite_err("read entry row"))?);
                }
            } else {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT name, value, updated_by, updated_at
                         FROM entries
                         WHERE kind = ?1 AND name >= ?2
                         ORDER BY name ASC LIMIT ?3",
                    )
                    .map_err(sqlite_err("prepare list tail entries"))?;
                let rows = stmt
                    .query_map(params![kind.as_str(), prefix, capped], map_row)
                    .map_err(sqlite_err("query list tail entries"))?;
                for r in rows {
                    out.push(r.map_err(sqlite_err("read entry row"))?);
                }
            }
            Ok(out)
        })
    }

    /// Atomically upserts an entry and appends a typed revision (capped at 42 revisions per entry).
    pub fn set(
        &self,
        kind: EntryKind,
        name: &str,
        value: &str,
        updated_by: &str,
        now_unix: i64,
    ) -> Result<()> {
        self.db.with_write(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sqlite_err("begin entries::set"))?;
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
                         WHERE kind = ?1 AND name = ?2
                           AND id NOT IN (
                               SELECT id FROM entry_revisions
                               WHERE kind = ?1 AND name = ?2
                               ORDER BY id DESC
                               LIMIT ?3
                           )",
                    )
                    .map_err(sqlite_err("prepare trim entry_revisions"))?;
                trim_rev
                    .execute(params![kind.as_str(), name, MAX_REVISIONS_PER_ENTRY])
                    .map_err(sqlite_err("trim entry_revisions"))?;
            }
            tx.commit().map_err(sqlite_err("commit entries::set"))?;
            Ok(())
        })?;
        self.db.caches.put_entry(kind, name, Some(Arc::from(value)));
        Ok(())
    }

    /// Deletes an entry (returns `true` if deleted). Revision history stays intact unless manually cleared.
    pub fn delete(&self, kind: EntryKind, name: &str) -> Result<bool> {
        let deleted = self.db.with_write(|conn| {
            let mut stmt = conn
                .prepare_cached("DELETE FROM entries WHERE kind = ?1 AND name = ?2")
                .map_err(sqlite_err("prepare delete entry"))?;
            let count = stmt
                .execute(params![kind.as_str(), name])
                .map_err(sqlite_err("delete entry"))?;
            Ok(count > 0)
        })?;
        self.db.caches.put_entry(kind, name, None);
        Ok(deleted)
    }

    /// Returns typed revisions in chronological order (oldest -> newest, up to 42).
    pub fn revisions(&self, kind: EntryKind, name: &str) -> Result<Vec<EntryRevision>> {
        self.db.with_read(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT id, value, updated_by, updated_at
                     FROM entry_revisions
                     WHERE kind = ?1 AND name = ?2
                     ORDER BY id ASC",
                )
                .map_err(sqlite_err("prepare get entry_revisions"))?;
            let rows = stmt
                .query_map(params![kind.as_str(), name], |row| {
                    Ok(EntryRevision {
                        id: row.get(0)?,
                        value: row.get(1)?,
                        updated_by: row.get(2)?,
                        updated_at: row.get(3)?,
                    })
                })
                .map_err(sqlite_err("query entry_revisions"))?;
            let mut out = Vec::new();
            for item in rows {
                out.push(item.map_err(sqlite_err("read entry_revision row"))?);
            }
            Ok(out)
        })
    }

    /// Resolves alias chains up to `max_hops` (`42`), hitting the O(1) cache first and rejecting cycles.
    pub fn resolve_alias(&self, start: &[String], max_hops: usize) -> Result<ResolvedChain> {
        if start.is_empty() {
            return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                TEXT.get(loc).missing_model
            }));
        }

        let mut chain = start.to_vec();
        let mut name = chain
            .last()
            .map_or_else(|| "default".to_string(), |s| normalize_alias_name(s));
        let mut seen: HashSet<String> = chain.iter().map(|s| normalize_alias_name(s)).collect();

        while !name.contains('/') {
            if chain.len() > max_hops {
                return Err(DomainError::i18n_tpl(
                    ErrorKind::InvalidInput,
                    |loc| TEXT.get(loc).max_depth,
                    &[("max", &max_hops.to_string())],
                ));
            }
            let Some(raw_val) = self.get_arc(EntryKind::Alias, &name)? else {
                let last = chain.last().map_or("", String::as_str);
                let set_suffix = last.trim_start_matches('/');
                let display = if set_suffix.is_empty() { "/" } else { last };
                let chain_fmt = format_alias_chain(&chain);
                return Err(DomainError::i18n_tpl(
                    ErrorKind::NotFound,
                    |loc| TEXT.get(loc).not_found,
                    &[
                        ("display", display),
                        ("chain", &chain_fmt),
                        ("suffix", set_suffix),
                    ],
                ));
            };
            let trimmed = raw_val.trim();
            if trimmed.is_empty() {
                return Err(DomainError::i18n_tpl(
                    ErrorKind::InvalidInput,
                    |loc| TEXT.get(loc).empty,
                    &[("name", &name)],
                ));
            }
            let next = normalize_alias_name(trimmed);
            chain.push(next.clone());
            if !seen.insert(next.clone()) {
                let chain_fmt = format_alias_chain(&chain);
                return Err(DomainError::i18n_tpl(
                    ErrorKind::InvalidInput,
                    |loc| TEXT.get(loc).cycle,
                    &[("chain", &chain_fmt)],
                ));
            }
            name = next;
        }
        Ok(ResolvedChain {
            target_spec: name,
            chain,
        })
    }
}

/// Formats a resolved alias chain (`"/a -> /b -> /c"`).
pub fn format_alias_chain(chain: &[String]) -> String {
    chain
        .iter()
        .map(|s| format!("/{}", s.trim_start_matches('/')))
        .collect::<Vec<_>>()
        .join(" -> ")
}
