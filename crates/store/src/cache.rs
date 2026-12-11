//! Scan-resistant S3-FIFO hot caches backed by `quick_cache` (`foldhash`, byte-weight budgets,
//! zero-allocation borrowed lookups, and built-in atomic hit/miss counters).

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use quick_cache::sync::Cache;
use quick_cache::{Equivalent, Weighter};
use serde::Serialize;

use crate::entries::EntryKind;
use crate::prefs::UserPref;

const ENTRY_CACHE_ESTIMATED_ITEMS: usize = 512;
const ENTRY_CACHE_WEIGHT_BYTES: u64 = 256 * 1024; // 256 KiB budget
const PREF_CACHE_ESTIMATED_ITEMS: usize = 256;
const PREF_CACHE_WEIGHT_BYTES: u64 = 64 * 1024; // 64 KiB budget

/// Three-state hot cache lookup outcome distinguishing cache misses from cached absent rows.
#[derive(Debug, Clone)]
pub(crate) enum CacheLookup<T> {
    Miss,
    Absent,
    Present(T),
}

/// Point-in-time snapshot of [`HotCaches`] performance counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CacheStatsSnapshot {
    pub entry_hits: u64,
    pub entry_misses: u64,
    pub pref_hits: u64,
    pub pref_misses: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EntryKey(EntryKind, Box<str>);

impl Hash for EntryKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
        self.1.hash(state);
    }
}

#[derive(Clone, Copy)]
struct EntryKeyRef<'a>(EntryKind, &'a str);

impl Hash for EntryKeyRef<'_> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
        self.1.hash(state);
    }
}

impl Equivalent<EntryKey> for EntryKeyRef<'_> {
    #[inline]
    fn equivalent(&self, key: &EntryKey) -> bool {
        self.0 == key.0 && self.1 == &*key.1
    }
}

#[derive(Debug, Clone, Default)]
struct EntryWeighter;

impl Weighter<EntryKey, Option<Arc<str>>> for EntryWeighter {
    #[inline]
    fn weight(&self, key: &EntryKey, val: &Option<Arc<str>>) -> u64 {
        let key_bytes = 64 + key.1.len() as u64;
        let val_bytes = val.as_ref().map_or(0, |s| s.len() as u64);
        key_bytes.saturating_add(val_bytes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PrefKey(Box<str>, Box<str>);

impl Hash for PrefKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
        self.1.hash(state);
    }
}

#[derive(Clone, Copy)]
struct PrefKeyRef<'a>(&'a str, &'a str);

impl Hash for PrefKeyRef<'_> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
        self.1.hash(state);
    }
}

impl Equivalent<PrefKey> for PrefKeyRef<'_> {
    #[inline]
    fn equivalent(&self, key: &PrefKey) -> bool {
        self.0 == &*key.0 && self.1 == &*key.1
    }
}

#[derive(Debug, Clone, Default)]
struct PrefWeighter;

impl Weighter<PrefKey, Option<UserPref>> for PrefWeighter {
    #[inline]
    fn weight(&self, key: &PrefKey, val: &Option<UserPref>) -> u64 {
        let base = 64 + (key.0.len() + key.1.len()) as u64;
        let extra = val
            .as_ref()
            .and_then(|p| p.extra.as_ref())
            .map_or(0, |m| (m.len() as u64) * 64);
        base.saturating_add(extra)
    }
}

pub(crate) struct HotCaches {
    entries: Cache<EntryKey, Option<Arc<str>>, EntryWeighter>,
    prefs: Cache<PrefKey, Option<UserPref>, PrefWeighter>,
}

impl std::fmt::Debug for HotCaches {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HotCaches")
            .field("entry_items", &self.entries.len())
            .field("entry_weight", &self.entries.weight())
            .field("pref_items", &self.prefs.len())
            .field("stats", &self.stats())
            .finish()
    }
}

impl Default for HotCaches {
    fn default() -> Self {
        Self {
            entries: Cache::with_weighter(
                ENTRY_CACHE_ESTIMATED_ITEMS,
                ENTRY_CACHE_WEIGHT_BYTES,
                EntryWeighter,
            ),
            prefs: Cache::with_weighter(
                PREF_CACHE_ESTIMATED_ITEMS,
                PREF_CACHE_WEIGHT_BYTES,
                PrefWeighter,
            ),
        }
    }
}

impl HotCaches {
    pub(crate) fn get_entry(&self, kind: EntryKind, name: &str) -> CacheLookup<Arc<str>> {
        match self.entries.get(&EntryKeyRef(kind, name)) {
            Some(Some(val)) => CacheLookup::Present(val),
            Some(None) => CacheLookup::Absent,
            None => CacheLookup::Miss,
        }
    }

    pub(crate) fn get_entries_batch(
        &self,
        kind: EntryKind,
        names: &[&str],
    ) -> (Vec<Option<Arc<str>>>, Vec<usize>) {
        let mut out = Vec::with_capacity(names.len());
        let mut missing = Vec::new();
        for (idx, &name) in names.iter().enumerate() {
            if let Some(hit) = self.entries.get(&EntryKeyRef(kind, name)) {
                out.push(hit);
            } else {
                out.push(None);
                missing.push(idx);
            }
        }
        (out, missing)
    }

    pub(crate) fn put_entry(&self, kind: EntryKind, name: &str, val: Option<Arc<str>>) {
        self.entries.insert(EntryKey(kind, Box::from(name)), val);
    }

    pub(crate) fn get_pref(&self, user_id: &str, scope: &str) -> CacheLookup<UserPref> {
        match self.prefs.get(&PrefKeyRef(user_id, scope)) {
            Some(Some(val)) => CacheLookup::Present(val),
            Some(None) => CacheLookup::Absent,
            None => CacheLookup::Miss,
        }
    }

    pub(crate) fn put_pref(&self, user_id: &str, scope: &str, val: Option<UserPref>) {
        self.prefs
            .insert(PrefKey(Box::from(user_id), Box::from(scope)), val);
    }

    pub(crate) fn clear_all(&self) {
        self.entries.clear();
        self.prefs.clear();
    }

    pub(crate) fn stats(&self) -> CacheStatsSnapshot {
        CacheStatsSnapshot {
            entry_hits: self.entries.hits(),
            entry_misses: self.entries.misses(),
            pref_hits: self.prefs.hits(),
            pref_misses: self.prefs.misses(),
        }
    }
}
