//! Scoped user preferences with strongly typed hot columns and an extensible `extra` map.

use std::collections::BTreeMap;
use std::sync::Arc;

use rb_core::{DomainError, Locale, Result, SessionKey};
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::cache::CacheLookup;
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

    /// Reads raw preference overrides for `(user_id, scope)` via O(1) hot cache + read-only WAL connection.
    pub fn get(&self, user_id: &str, scope: &str) -> Result<Option<UserPref>> {
        let scope = if scope.is_empty() { "global" } else { scope };
        match self.db.caches.get_pref(user_id, scope) {
            CacheLookup::Present(v) => return Ok(Some(v)),
            CacheLookup::Absent => return Ok(None),
            CacheLookup::Miss => {}
        }
        let pref = self.db.with_read(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT context_enabled, cheerio_enabled, context_len, lang, extra_json
                     FROM user_prefs WHERE user_id = ?1 AND scope = ?2",
                )
                .map_err(sqlite_err("prepare get user_pref"))?;
            stmt.query_row(params![user_id, scope], row_to_pref)
                .optional()
                .map_err(sqlite_err("get user_pref"))
        })?;
        self.db.caches.put_pref(user_id, scope, pref.clone());
        Ok(pref)
    }

    /// Loads effective preferences merging `session.group` override on top of `"global"`.
    pub fn effective(&self, session: SessionKey<'_>) -> Result<UserPref> {
        let global = self.get(session.qq, "global")?.unwrap_or_default();
        if session.group.is_empty() || session.group == "global" {
            return Ok(global);
        }
        let Some(scoped) = self.get(session.qq, session.group)? else {
            return Ok(global);
        };
        Ok(scoped.merge_over(&global))
    }

    /// Atomically updates `(user_id, scope)` preferences under `BEGIN IMMEDIATE` and refreshes cache.
    pub fn update(
        &self,
        user_id: &str,
        scope: &str,
        f: impl FnOnce(&mut UserPref),
    ) -> Result<UserPref> {
        let scope = if scope.is_empty() { "global" } else { scope };
        let updated = self.db.with_write(|conn| {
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
        })?;
        self.db
            .caches
            .put_pref(user_id, scope, Some(updated.clone()));
        Ok(updated)
    }

    /// Deletes preference overrides for `(user_id, scope)` and caches absence.
    pub fn reset(&self, user_id: &str, scope: &str) -> Result<()> {
        let scope = if scope.is_empty() { "global" } else { scope };
        self.db.with_write(|conn| {
            let mut stmt = conn
                .prepare_cached("DELETE FROM user_prefs WHERE user_id = ?1 AND scope = ?2")
                .map_err(sqlite_err("prepare reset user_prefs"))?;
            stmt.execute(params![user_id, scope])
                .map_err(sqlite_err("reset user_prefs"))?;
            Ok(())
        })?;
        self.db.caches.put_pref(user_id, scope, None);
        Ok(())
    }
}

fn row_to_pref(row: &rusqlite::Row<'_>) -> rusqlite::Result<UserPref> {
    let ctx_int: Option<i64> = row.get(0)?;
    let ch_int: Option<i64> = row.get(1)?;
    let len_int: Option<i64> = row.get(2)?;
    let lang_str: Option<String> = row.get(3)?;
    let extra_raw: String = row.get(4)?;
    let extra = if extra_raw.trim() == "{}" || extra_raw.trim().is_empty() {
        None
    } else {
        serde_json::from_str::<BTreeMap<String, serde_json::Value>>(&extra_raw)
            .ok()
            .filter(|m| !m.is_empty())
            .map(Arc::new)
    };
    Ok(UserPref {
        context_enabled: ctx_int.map(|v| v != 0),
        cheerio_enabled: ch_int.map(|v| v != 0),
        context_len: len_int.and_then(|v| u8::try_from(v).ok()),
        lang: lang_str.as_deref().and_then(Locale::parse),
        extra,
    })
}
