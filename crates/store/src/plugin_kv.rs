//! Namespaced, transaction-safe extension storage (`plugin_kv`) with typed JSON ser/de
//! (`Namespace<'_, T>`) and optional per-key TTL backed by SQLite partial indexing.

use std::marker::PhantomData;

use rb_core::{DomainError, ErrorKind, Result};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{Db, next_prefix_bound, sqlite_err};

/// Raw entry returned from `plugin_kv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginEntry {
    pub key: String,
    pub value: String,
    pub updated_at: i64,
    pub expires_at: Option<i64>,
}

/// Raw string repository scoped to a single plugin/extension namespace (`ns`).
#[derive(Debug, Clone, Copy)]
pub struct RawNamespace<'a> {
    db: &'a Db,
    ns: &'static str,
}

impl<'a> RawNamespace<'a> {
    pub(crate) const fn new(db: &'a Db, ns: &'static str) -> Self {
        Self { db, ns }
    }

    pub const fn ns(&self) -> &'static str {
        self.ns
    }

    /// Reads a non-expired value for `(scope, key)`.
    pub fn get(&self, scope: &str, key: &str, now_unix: i64) -> Result<Option<String>> {
        self.db.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT value FROM plugin_kv
                     WHERE ns = ?1 AND scope = ?2 AND key = ?3
                       AND (expires_at IS NULL OR expires_at > ?4)",
                )
                .map_err(sqlite_err("prepare plugin_kv get"))?;
            stmt.query_row(params![self.ns, scope, key, now_unix], |row| row.get(0))
                .optional()
                .map_err(sqlite_err("plugin_kv get"))
        })
    }

    /// Upserts a value under `(scope, key)` with optional `expires_at` (`None` = persistent).
    pub fn set(
        &self,
        scope: &str,
        key: &str,
        value: &str,
        now_unix: i64,
        expires_at: Option<i64>,
    ) -> Result<()> {
        self.db.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "INSERT INTO plugin_kv (ns, scope, key, value, updated_at, expires_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(ns, scope, key) DO UPDATE SET
                       value      = excluded.value,
                       updated_at = excluded.updated_at,
                       expires_at = excluded.expires_at",
                )
                .map_err(sqlite_err("prepare plugin_kv set"))?;
            stmt.execute(params![self.ns, scope, key, value, now_unix, expires_at])
                .map_err(sqlite_err("plugin_kv set"))?;
            Ok(())
        })
    }

    /// Deletes a single key under `scope`, returning `true` if present.
    pub fn delete(&self, scope: &str, key: &str) -> Result<bool> {
        self.db.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached("DELETE FROM plugin_kv WHERE ns = ?1 AND scope = ?2 AND key = ?3")
                .map_err(sqlite_err("prepare plugin_kv delete"))?;
            let n = stmt
                .execute(params![self.ns, scope, key])
                .map_err(sqlite_err("plugin_kv delete"))?;
            Ok(n > 0)
        })
    }

    /// Deletes all keys under `scope` in this namespace, returning deleted row count.
    pub fn delete_scope(&self, scope: &str) -> Result<usize> {
        self.db.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached("DELETE FROM plugin_kv WHERE ns = ?1 AND scope = ?2")
                .map_err(sqlite_err("prepare plugin_kv delete_scope"))?;
            stmt.execute(params![self.ns, scope])
                .map_err(sqlite_err("plugin_kv delete_scope"))
        })
    }

    /// Lists non-expired entries under `scope` ordered by key ascending.
    pub fn list_scope(&self, scope: &str, now_unix: i64) -> Result<Vec<PluginEntry>> {
        self.list_prefix(scope, "", usize::MAX, now_unix)
    }

    /// Lists non-expired entries under `(scope, prefix)` ordered by key ascending up to `limit`.
    pub fn list_prefix(
        &self,
        scope: &str,
        prefix: &str,
        limit: usize,
        now_unix: i64,
    ) -> Result<Vec<PluginEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let capped = i64::try_from(limit).unwrap_or(i64::MAX);
        self.db.with_read_conn(|conn| {
            let mut out = Vec::new();
            let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<PluginEntry> {
                Ok(PluginEntry {
                    key: row.get(0)?,
                    value: row.get(1)?,
                    updated_at: row.get(2)?,
                    expires_at: row.get(3)?,
                })
            };
            if prefix.is_empty() {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT key, value, updated_at, expires_at
                         FROM plugin_kv
                         WHERE ns = ?1 AND scope = ?2
                           AND (expires_at IS NULL OR expires_at > ?3)
                         ORDER BY key ASC LIMIT ?4",
                    )
                    .map_err(sqlite_err("prepare plugin_kv list_scope"))?;
                let rows = stmt
                    .query_map(params![self.ns, scope, now_unix, capped], map_row)
                    .map_err(sqlite_err("query plugin_kv list_scope"))?;
                for r in rows {
                    out.push(r.map_err(sqlite_err("read plugin_kv row"))?);
                }
            } else if let Some(upper) = next_prefix_bound(prefix) {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT key, value, updated_at, expires_at
                         FROM plugin_kv
                         WHERE ns = ?1 AND scope = ?2 AND key >= ?3 AND key < ?4
                           AND (expires_at IS NULL OR expires_at > ?5)
                         ORDER BY key ASC LIMIT ?6",
                    )
                    .map_err(sqlite_err("prepare plugin_kv list_prefix"))?;
                let rows = stmt
                    .query_map(
                        params![self.ns, scope, prefix, upper, now_unix, capped],
                        map_row,
                    )
                    .map_err(sqlite_err("query plugin_kv list_prefix"))?;
                for r in rows {
                    out.push(r.map_err(sqlite_err("read plugin_kv row"))?);
                }
            } else {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT key, value, updated_at, expires_at
                         FROM plugin_kv
                         WHERE ns = ?1 AND scope = ?2 AND key >= ?3
                           AND (expires_at IS NULL OR expires_at > ?4)
                         ORDER BY key ASC LIMIT ?5",
                    )
                    .map_err(sqlite_err("prepare plugin_kv list_tail"))?;
                let rows = stmt
                    .query_map(params![self.ns, scope, prefix, now_unix, capped], map_row)
                    .map_err(sqlite_err("query plugin_kv list_tail"))?;
                for r in rows {
                    out.push(r.map_err(sqlite_err("read plugin_kv row"))?);
                }
            }
            Ok(out)
        })
    }

    /// Runs an atomic read/write closure over `scope` inside a single `BEGIN IMMEDIATE` transaction.
    pub fn with_scope_tx<R>(
        &self,
        scope: &str,
        now_unix: i64,
        f: impl FnOnce(&ScopeTx<'_, '_>) -> Result<R>,
    ) -> Result<R> {
        self.db.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sqlite_err("begin plugin_kv scope_tx"))?;
            let scope_tx = ScopeTx {
                tx: &tx,
                ns: self.ns,
                scope,
                now_unix,
            };
            let out = f(&scope_tx)?;
            tx.commit()
                .map_err(sqlite_err("commit plugin_kv scope_tx"))?;
            Ok(out)
        })
    }

    /// Atomically clears all existing keys under `scope` and inserts `(key, value)` inside one transaction.
    pub fn replace_scope_entry(
        &self,
        scope: &str,
        key: &str,
        value: &str,
        now_unix: i64,
        expires_at: Option<i64>,
    ) -> Result<()> {
        self.db.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sqlite_err("begin plugin_kv replace_scope_entry"))?;
            {
                let mut del_stmt = tx
                    .prepare_cached("DELETE FROM plugin_kv WHERE ns = ?1 AND scope = ?2")
                    .map_err(sqlite_err("prepare delete replace_scope_entry"))?;
                del_stmt
                    .execute(params![self.ns, scope])
                    .map_err(sqlite_err("delete replace_scope_entry"))?;
                let mut ins_stmt = tx
                    .prepare_cached(
                        "INSERT INTO plugin_kv (ns, scope, key, value, updated_at, expires_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    )
                    .map_err(sqlite_err("prepare insert replace_scope_entry"))?;
                ins_stmt
                    .execute(params![self.ns, scope, key, value, now_unix, expires_at])
                    .map_err(sqlite_err("insert replace_scope_entry"))?;
            }
            tx.commit()
                .map_err(sqlite_err("commit plugin_kv replace_scope_entry"))
        })
    }

    /// Atomically reads, mutates, and writes/deletes `(scope, key)` inside `BEGIN IMMEDIATE`.
    pub fn update_raw<R>(
        &self,
        scope: &str,
        key: &str,
        now_unix: i64,
        expires_at: Option<i64>,
        f: impl FnOnce(Option<&str>) -> Result<(Option<Option<String>>, R)>,
    ) -> Result<R> {
        self.db.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sqlite_err("begin plugin_kv update_raw"))?;
            let current: Option<String> = {
                let mut sel = tx
                    .prepare_cached(
                        "SELECT value FROM plugin_kv
                         WHERE ns = ?1 AND scope = ?2 AND key = ?3
                           AND (expires_at IS NULL OR expires_at > ?4)",
                    )
                    .map_err(sqlite_err("prepare select plugin_kv update_raw"))?;
                sel.query_row(params![self.ns, scope, key, now_unix], |row| row.get(0))
                    .optional()
                    .map_err(sqlite_err("select plugin_kv update_raw"))?
            };
            let (mutation, output) = f(current.as_deref())?;
            match mutation {
                Some(Some(next_val)) => {
                    let mut up = tx
                        .prepare_cached(
                            "INSERT INTO plugin_kv (ns, scope, key, value, updated_at, expires_at)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                             ON CONFLICT(ns, scope, key) DO UPDATE SET
                               value      = excluded.value,
                               updated_at = excluded.updated_at,
                               expires_at = excluded.expires_at",
                        )
                        .map_err(sqlite_err("prepare upsert plugin_kv update_raw"))?;
                    up.execute(params![self.ns, scope, key, next_val, now_unix, expires_at])
                        .map_err(sqlite_err("upsert plugin_kv update_raw"))?;
                }
                Some(None) => {
                    let mut del = tx
                        .prepare_cached(
                            "DELETE FROM plugin_kv WHERE ns = ?1 AND scope = ?2 AND key = ?3",
                        )
                        .map_err(sqlite_err("prepare delete plugin_kv update_raw"))?;
                    del.execute(params![self.ns, scope, key])
                        .map_err(sqlite_err("delete plugin_kv update_raw"))?;
                }
                None => {}
            }
            tx.commit()
                .map_err(sqlite_err("commit plugin_kv update_raw"))?;
            Ok(output)
        })
    }
}

/// Active `BEGIN IMMEDIATE` transaction handle scoped to `(ns, scope)`.
pub struct ScopeTx<'a, 'conn> {
    tx: &'a rusqlite::Transaction<'conn>,
    ns: &'static str,
    scope: &'a str,
    now_unix: i64,
}

impl ScopeTx<'_, '_> {
    pub fn list_scope(&self) -> Result<Vec<PluginEntry>> {
        let mut stmt = self
            .tx
            .prepare_cached(
                "SELECT key, value, updated_at, expires_at
                 FROM plugin_kv
                 WHERE ns = ?1 AND scope = ?2
                   AND (expires_at IS NULL OR expires_at > ?3)
                 ORDER BY key ASC",
            )
            .map_err(sqlite_err("prepare scope_tx list_scope"))?;
        let rows = stmt
            .query_map(params![self.ns, self.scope, self.now_unix], |row| {
                Ok(PluginEntry {
                    key: row.get(0)?,
                    value: row.get(1)?,
                    updated_at: row.get(2)?,
                    expires_at: row.get(3)?,
                })
            })
            .map_err(sqlite_err("query scope_tx list_scope"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(sqlite_err("read scope_tx row"))?);
        }
        Ok(out)
    }

    pub fn set(&self, key: &str, value: &str, expires_at: Option<i64>) -> Result<()> {
        let mut stmt = self
            .tx
            .prepare_cached(
                "INSERT INTO plugin_kv (ns, scope, key, value, updated_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(ns, scope, key) DO UPDATE SET
                   value      = excluded.value,
                   updated_at = excluded.updated_at,
                   expires_at = excluded.expires_at",
            )
            .map_err(sqlite_err("prepare scope_tx set"))?;
        stmt.execute(params![
            self.ns,
            self.scope,
            key,
            value,
            self.now_unix,
            expires_at
        ])
        .map_err(sqlite_err("scope_tx set"))?;
        Ok(())
    }

    pub fn delete(&self, key: &str) -> Result<bool> {
        let mut stmt = self
            .tx
            .prepare_cached("DELETE FROM plugin_kv WHERE ns = ?1 AND scope = ?2 AND key = ?3")
            .map_err(sqlite_err("prepare scope_tx delete"))?;
        let n = stmt
            .execute(params![self.ns, self.scope, key])
            .map_err(sqlite_err("scope_tx delete"))?;
        Ok(n > 0)
    }

    pub fn delete_scope(&self) -> Result<usize> {
        let mut stmt = self
            .tx
            .prepare_cached("DELETE FROM plugin_kv WHERE ns = ?1 AND scope = ?2")
            .map_err(sqlite_err("prepare scope_tx delete_scope"))?;
        stmt.execute(params![self.ns, self.scope])
            .map_err(sqlite_err("scope_tx delete_scope"))
    }
}

/// Write decision returned by [`Namespace::mutate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KvMutation<T> {
    /// Leave the stored row untouched without writing SQLite.
    Unchanged,
    /// Upsert the updated JSON value.
    Set(T),
    /// Delete the stored row.
    Delete,
}

/// Strongly typed, JSON-serialized view over a plugin namespace in `plugin_kv`.
#[derive(Debug)]
pub struct Namespace<'a, T> {
    raw: RawNamespace<'a>,
    _marker: PhantomData<fn() -> T>,
}

impl<T> Clone for Namespace<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Namespace<'_, T> {}

impl<'a, T: Serialize + DeserializeOwned> Namespace<'a, T> {
    pub(crate) const fn new(db: &'a Db, ns: &'static str) -> Self {
        Self {
            raw: RawNamespace::new(db, ns),
            _marker: PhantomData,
        }
    }

    pub const fn raw(&self) -> RawNamespace<'a> {
        self.raw
    }

    /// Reads and JSON-decodes a non-expired `T` at `(scope, key)`.
    pub fn get(&self, scope: &str, key: &str, now_unix: i64) -> Result<Option<T>> {
        let Some(raw) = self.raw.get(scope, key, now_unix)? else {
            return Ok(None);
        };
        serde_json::from_str(&raw)
            .map(Some)
            .map_err(|e| decode_err(self.raw.ns, &e))
    }

    /// Persists `value` without expiration.
    pub fn set(&self, scope: &str, key: &str, value: &T, now_unix: i64) -> Result<()> {
        self.set_with_ttl(scope, key, value, now_unix, None)
    }

    /// Persists `value` with an optional absolute `expires_at` Unix timestamp.
    pub fn set_with_ttl(
        &self,
        scope: &str,
        key: &str,
        value: &T,
        now_unix: i64,
        expires_at: Option<i64>,
    ) -> Result<()> {
        let json = serde_json::to_string(value).map_err(|e| encode_err(self.raw.ns, &e))?;
        self.raw.set(scope, key, &json, now_unix, expires_at)
    }

    /// Atomically reads and optionally mutates/skips writing `(scope, key)` inside `BEGIN IMMEDIATE`.
    pub fn mutate<R>(
        &self,
        scope: &str,
        key: &str,
        now_unix: i64,
        expires_at: Option<i64>,
        f: impl FnOnce(Option<T>) -> Result<(KvMutation<T>, R)>,
    ) -> Result<R> {
        let ns = self.raw.ns;
        self.raw
            .update_raw(scope, key, now_unix, expires_at, |raw| {
                let val: Option<T> = match raw {
                    Some(s) => Some(serde_json::from_str(s).map_err(|e| decode_err(ns, &e))?),
                    None => None,
                };
                let (action, out) = f(val)?;
                let encoded = match action {
                    KvMutation::Unchanged => None,
                    KvMutation::Set(next) => Some(Some(
                        serde_json::to_string(&next).map_err(|e| encode_err(ns, &e))?,
                    )),
                    KvMutation::Delete => Some(None),
                };
                Ok((encoded, out))
            })
    }

    /// Atomically reads, mutates (`Option<T>` -> `Option<T>` where `None` deletes), and returns `R`.
    pub fn update<R>(
        &self,
        scope: &str,
        key: &str,
        now_unix: i64,
        expires_at: Option<i64>,
        f: impl FnOnce(&mut Option<T>) -> Result<R>,
    ) -> Result<R> {
        let ns = self.raw.ns;
        self.raw
            .update_raw(scope, key, now_unix, expires_at, |raw| {
                let mut val: Option<T> = match raw {
                    Some(s) => Some(serde_json::from_str(s).map_err(|e| decode_err(ns, &e))?),
                    None => None,
                };
                let out = f(&mut val)?;
                let serialized = match val {
                    Some(ref inner) => {
                        Some(serde_json::to_string(inner).map_err(|e| encode_err(ns, &e))?)
                    }
                    None => None,
                };
                Ok((Some(serialized), out))
            })
    }

    /// Deletes a single entry under `scope`.
    pub fn delete(&self, scope: &str, key: &str) -> Result<bool> {
        self.raw.delete(scope, key)
    }

    /// Deletes all entries under `scope`, returning the number of removed rows.
    pub fn delete_scope(&self, scope: &str) -> Result<usize> {
        self.raw.delete_scope(scope)
    }

    /// Atomically clears `scope` and writes `(key, value)` encoded as JSON.
    pub fn replace_scope_entry(
        &self,
        scope: &str,
        key: &str,
        value: &T,
        now_unix: i64,
        expires_at: Option<i64>,
    ) -> Result<()> {
        let json = serde_json::to_string(value).map_err(|e| encode_err(self.raw.ns, &e))?;
        self.raw
            .replace_scope_entry(scope, key, &json, now_unix, expires_at)
    }

    /// Lists and JSON-decodes all non-expired `(key, value)` pairs under `scope`.
    pub fn list_scope(&self, scope: &str, now_unix: i64) -> Result<Vec<(String, T)>> {
        let rows = self.raw.list_scope(scope, now_unix)?;
        let mut out = Vec::with_capacity(rows.len());
        for entry in rows {
            let parsed =
                serde_json::from_str(&entry.value).map_err(|e| decode_err(self.raw.ns, &e))?;
            out.push((entry.key, parsed));
        }
        Ok(out)
    }
}

fn encode_err(ns: &str, err: &serde_json::Error) -> DomainError {
    DomainError::new(
        ErrorKind::Internal,
        format!("encode plugin_kv namespace {ns:?}: {err}"),
    )
}

fn decode_err(ns: &str, err: &serde_json::Error) -> DomainError {
    DomainError::new(
        ErrorKind::Unavailable,
        format!("decode plugin_kv namespace {ns:?}: {err}"),
    )
}
