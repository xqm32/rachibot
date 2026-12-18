//! Scoped user preferences with strongly typed hot columns and an extensible `extra` map.

use std::collections::BTreeMap;
use std::sync::Arc;

use rb_core::{DomainError, Locale, Result, SessionKey};
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::{Db, sqlite_err};

/// Scoped user preferences row (`user_prefs`).
///
/// Frequently read toggles use dedicated SQLite columns (`context_enabled`, `cheerio_enabled`,
/// `context_len`, `lang`), while plugin/future preferences store cleanly in `extra` without
/// needing extra schema columns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserPref {
    pub context_enabled: Option<bool>,
    pub cheerio_enabled: Option<bool>,
    pub context_len: Option<u8>,
    pub lang: Option<Locale>,
    pub extra: Option<Arc<BTreeMap<String, serde_json::Value>>>,
}

impl UserPref {
    /// Reads an extensible preference attribute by `key`.
    pub fn get_extra(&self, key: &str) -> Option<&serde_json::Value> {
        self.extra.as_deref()?.get(key)
    }

    /// Inserts or updates an extensible preference attribute (copy-on-write on `Arc`).
    pub fn set_extra(&mut self, key: impl Into<String>, value: serde_json::Value) {
        let map = Arc::make_mut(self.extra.get_or_insert_with(Default::default));
        map.insert(key.into(), value);
    }

    /// Removes an extensible preference attribute by `key`.
    pub fn remove_extra(&mut self, key: &str) -> Option<serde_json::Value> {
        let map_arc = self.extra.as_mut()?;
        let removed = Arc::make_mut(map_arc).remove(key);
        if map_arc.is_empty() {
            self.extra = None;
        }
        removed
    }

    /// Returns a merged view where `self` overrides `base` field-by-field.
    #[must_use]
    pub fn merge_over(&self, base: &Self) -> Self {
        let extra = match (&base.extra, &self.extra) {
            (None, None) => None,
            (Some(b), None) => Some(Arc::clone(b)),
            (None, Some(s)) => Some(Arc::clone(s)),
            (Some(b), Some(s)) => {
                let mut merged = (**b).clone();
                for (k, v) in s.iter() {
                    merged.insert(k.clone(), v.clone());
                }
                Some(Arc::new(merged))
            }
        };
        Self {
            context_enabled: self.context_enabled.or(base.context_enabled),
            cheerio_enabled: self.cheerio_enabled.or(base.cheerio_enabled),
            context_len: self.context_len.or(base.context_len),
            lang: self.lang.or(base.lang),
            extra,
        }
    }

    pub(crate) fn extra_json(&self) -> Result<String> {
        match &self.extra {
            Some(map) if !map.is_empty() => serde_json::to_string(map.as_ref()).map_err(|e| {
                DomainError::internal(format!("serialize user_prefs extra_json: {e}"))
            }),
            _ => Ok("{}".to_string()),
        }
    }
}

/// Typed repository view over `user_prefs` (zero-cost `Copy` wrapper).
#[derive(Debug, Clone, Copy)]
pub struct PrefsRepo<'a> {
    db: &'a Db,
}

impl<'a> PrefsRepo<'a> {
    pub(crate) const fn new(db: &'a Db) -> Self {
        Self { db }
    }

    /// Reads raw preference overrides for `(user_id, scope)` from SQLite.
    pub fn get(&self, user_id: &str, scope: &str) -> Result<Option<UserPref>> {
        let scope = if scope.is_empty() { "global" } else { scope };
        self.db.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT context_enabled, cheerio_enabled, context_len, lang, extra_json
                     FROM user_prefs WHERE user_id = ?1 AND scope = ?2",
                )
                .map_err(sqlite_err("prepare get user_pref"))?;
            stmt.query_row(params![user_id, scope], row_to_pref)
                .optional()
                .map_err(sqlite_err("get user_pref"))
        })
    }

    /// Loads effective preferences merging `session.group` override on top of `"global"` in one SQLite pass.
    pub fn effective(&self, session: SessionKey<'_>) -> Result<UserPref> {
        if session.group.is_empty() || session.group == "global" {
            return Ok(self.get(session.qq, "global")?.unwrap_or_default());
        }
        self.db.with_read_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT scope, context_enabled, cheerio_enabled, context_len, lang, extra_json
                     FROM user_prefs WHERE user_id = ?1 AND scope IN ('global', ?2)",
                )
                .map_err(sqlite_err("prepare effective user_pref"))?;
            let mut rows = stmt
                .query(params![session.qq, session.group])
                .map_err(sqlite_err("query effective user_pref"))?;
            let mut global: Option<UserPref> = None;
            let mut scoped: Option<UserPref> = None;
            while let Some(row) = rows
                .next()
                .map_err(sqlite_err("read effective user_pref row"))?
            {
                let scope = row
                    .get_ref(0)
                    .map_err(sqlite_err("read user_pref scope ref"))?
                    .as_str()
                    .map_err(|e| sqlite_err("decode user_pref scope")(e.into()))?;
                let is_global = scope == "global";
                let pref = row_to_pref_offset(row, 1).map_err(sqlite_err("decode user_pref"))?;
                if is_global {
                    global = Some(pref);
                } else {
                    scoped = Some(pref);
                }
            }
            Ok(match (global, scoped) {
                (Some(g), Some(s)) => s.merge_over(&g),
                (None, Some(s)) => s,
                (Some(g), None) => g,
                (None, None) => UserPref::default(),
            })
        })
    }

    /// Atomically updates `(user_id, scope)` preferences under `BEGIN IMMEDIATE`.
    pub fn update(
        &self,
        user_id: &str,
        scope: &str,
        f: impl FnOnce(&mut UserPref),
    ) -> Result<UserPref> {
        let scope = if scope.is_empty() { "global" } else { scope };
        self.db.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sqlite_err("begin update_pref"))?;
            let mut pref = {
                let mut select_stmt = tx
                    .prepare_cached(
                        "SELECT context_enabled, cheerio_enabled, context_len, lang, extra_json
                         FROM user_prefs WHERE user_id = ?1 AND scope = ?2",
                    )
                    .map_err(sqlite_err("prepare select update_pref"))?;
                select_stmt
                    .query_row(params![user_id, scope], row_to_pref)
                    .optional()
                    .map_err(sqlite_err("select update_pref"))?
                    .unwrap_or_default()
            };
            f(&mut pref);
            let extra_json = pref.extra_json()?;
            {
                let mut upsert_stmt = tx
                    .prepare_cached(
                        "INSERT INTO user_prefs (user_id, scope, context_enabled, cheerio_enabled, context_len, lang, extra_json)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                         ON CONFLICT(user_id, scope) DO UPDATE SET
                           context_enabled = excluded.context_enabled,
                           cheerio_enabled = excluded.cheerio_enabled,
                           context_len     = excluded.context_len,
                           lang            = excluded.lang,
                           extra_json      = excluded.extra_json",
                    )
                    .map_err(sqlite_err("prepare upsert user_prefs"))?;
                upsert_stmt
                    .execute(params![
                        user_id,
                        scope,
                        pref.context_enabled.map(i64::from),
                        pref.cheerio_enabled.map(i64::from),
                        pref.context_len.map(i64::from),
                        pref.lang.map(Locale::as_str),
                        extra_json,
                    ])
                    .map_err(sqlite_err("upsert user_prefs"))?;
            }
            tx.commit().map_err(sqlite_err("commit update_pref"))?;
            Ok(pref)
        })
    }

    /// Deletes preference overrides for `(user_id, scope)`.
    pub fn reset(&self, user_id: &str, scope: &str) -> Result<()> {
        let scope = if scope.is_empty() { "global" } else { scope };
        self.db.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached("DELETE FROM user_prefs WHERE user_id = ?1 AND scope = ?2")
                .map_err(sqlite_err("prepare reset user_prefs"))?;
            stmt.execute(params![user_id, scope])
                .map_err(sqlite_err("reset user_prefs"))?;
            Ok(())
        })
    }
}

fn row_to_pref(row: &rusqlite::Row<'_>) -> rusqlite::Result<UserPref> {
    row_to_pref_offset(row, 0)
}

fn row_to_pref_offset(row: &rusqlite::Row<'_>, offset: usize) -> rusqlite::Result<UserPref> {
    let ctx_int: Option<i64> = row.get(offset)?;
    let ch_int: Option<i64> = row.get(offset + 1)?;
    let len_int: Option<i64> = row.get(offset + 2)?;
    let lang = row
        .get_ref(offset + 3)?
        .as_str_or_null()?
        .and_then(Locale::parse);
    let extra_raw = row.get_ref(offset + 4)?.as_str()?;
    let extra_trimmed = extra_raw.trim();
    let extra = if extra_trimmed == "{}" || extra_trimmed.is_empty() {
        None
    } else {
        match serde_json::from_str::<BTreeMap<String, serde_json::Value>>(extra_trimmed) {
            Ok(m) if !m.is_empty() => Some(Arc::new(m)),
            Ok(_) => None,
            Err(err) => {
                tracing::warn!(%err, "ignoring corrupt user_prefs extra_json");
                None
            }
        }
    };
    Ok(UserPref {
        context_enabled: ctx_int.map(|v| v != 0),
        cheerio_enabled: ch_int.map(|v| v != 0),
        context_len: len_int.and_then(|v| u8::try_from(v).ok()),
        lang,
        extra,
    })
}

pub(crate) fn upsert_context_len_tx(
    conn: &rusqlite::Connection,
    user_id: &str,
    scope: &str,
    len: u8,
) -> Result<()> {
    let scope = if scope.is_empty() { "global" } else { scope };
    let mut stmt = conn
        .prepare_cached(
            "INSERT INTO user_prefs (user_id, scope, context_len, extra_json)
             VALUES (?1, ?2, ?3, '{}')
             ON CONFLICT(user_id, scope) DO UPDATE SET
               context_len = excluded.context_len",
        )
        .map_err(sqlite_err("prepare upsert_context_len"))?;
    stmt.execute(params![user_id, scope, i64::from(len)])
        .map_err(sqlite_err("upsert_context_len"))?;
    Ok(())
}
