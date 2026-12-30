//! Zero-PII daily aggregate usage telemetry buffered in memory and flushed to SQLite `plugin_kv`.
//!
//! Only coarse static category labels (surface, provider backend, skill name, outcome) and
//! integer counts are stored — never user IDs, group IDs, prompts, URLs, or message bodies.

use std::collections::BTreeMap;

use parking_lot::Mutex;
use rb_core::Result;
use rb_core::time::format_utc_date;
use serde::{Deserialize, Serialize};

use crate::db::AsyncDb;

const TELEMETRY_NS: &str = "telemetry";
const TELEMETRY_SCOPE: &str = "_global";
const RETENTION_SECS: i64 = 35 * 86_400;
const MAX_WINDOW_DAYS: usize = 35;

/// Generic four-bucket aggregate counters (flat JSON schema preserved across rollups and summaries).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UsageCounters<K: Ord> {
    pub surfaces: BTreeMap<K, u64>,
    pub providers: BTreeMap<K, u64>,
    pub skills: BTreeMap<K, u64>,
    pub outcomes: BTreeMap<K, u64>,
}

impl<K: Ord> Default for UsageCounters<K> {
    fn default() -> Self {
        Self {
            surfaces: BTreeMap::new(),
            providers: BTreeMap::new(),
            skills: BTreeMap::new(),
            outcomes: BTreeMap::new(),
        }
    }
}

type UsageBuckets = UsageCounters<&'static str>;

/// Persisted daily aggregate counter bucket stored under `plugin_kv` namespace `"telemetry"`.
pub type DailyUsageRollup = UsageCounters<String>;

fn inc_static(map: &mut BTreeMap<&'static str, u64>, key: &'static str) {
    let slot = map.entry(key).or_insert(0);
    *slot = slot.saturating_add(1);
}

fn merge_map<K, S: Ord + ?Sized>(
    dst: &mut BTreeMap<K, u64>,
    src: &BTreeMap<impl std::borrow::Borrow<S>, u64>,
    to_owned: impl Fn(&S) -> K,
) where
    K: Ord + std::borrow::Borrow<S>,
{
    for (k, &v) in src {
        let key = k.borrow();
        if let Some(slot) = dst.get_mut(key) {
            *slot = slot.saturating_add(v);
        } else {
            dst.insert(to_owned(key), v);
        }
    }
}

impl UsageBuckets {
    fn is_empty(&self) -> bool {
        self.surfaces.is_empty()
            && self.providers.is_empty()
            && self.skills.is_empty()
            && self.outcomes.is_empty()
    }

    fn merge_from(&mut self, other: &Self) {
        merge_map(&mut self.surfaces, &other.surfaces, |k: &&'static str| *k);
        merge_map(&mut self.providers, &other.providers, |k: &&'static str| *k);
        merge_map(&mut self.skills, &other.skills, |k: &&'static str| *k);
        merge_map(&mut self.outcomes, &other.outcomes, |k: &&'static str| *k);
    }
}

impl DailyUsageRollup {
    fn merge_buckets(&mut self, buckets: &UsageBuckets) {
        merge_map(&mut self.surfaces, &buckets.surfaces, str::to_owned);
        merge_map(&mut self.providers, &buckets.providers, str::to_owned);
        merge_map(&mut self.skills, &buckets.skills, str::to_owned);
        merge_map(&mut self.outcomes, &buckets.outcomes, str::to_owned);
    }

    fn merge_from(&mut self, other: &Self) {
        merge_map(&mut self.surfaces, &other.surfaces, str::to_owned);
        merge_map(&mut self.providers, &other.providers, str::to_owned);
        merge_map(&mut self.skills, &other.skills, str::to_owned);
        merge_map(&mut self.outcomes, &other.outcomes, str::to_owned);
    }
}

/// Aggregated multi-day telemetry summary combining persisted SQLite rows and unflushed deltas.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageSummary {
    pub days_recorded: usize,
    #[serde(flatten, default)]
    pub counters: UsageCounters<String>,
}

/// In-memory buffered counter sink flushed periodically to SQLite without hot-path DB writes.
#[derive(Debug, Default)]
pub struct UsageTelemetry {
    pending: Mutex<UsageBuckets>,
    io_lock: tokio::sync::Mutex<()>,
}

impl UsageTelemetry {
    /// Creates an empty telemetry buffer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Increments a request surface counter (e.g. `"http"`, `"telegram"`, `"discord"`, `"cli"`).
    pub fn record_surface(&self, surface: &'static str) {
        inc_static(&mut self.pending.lock().surfaces, surface);
    }

    /// Increments an AI provider backend counter (e.g. `"gemini"`, `"openrouter"`, `"deepseek"`).
    pub fn record_provider(&self, provider: &'static str) {
        inc_static(&mut self.pending.lock().providers, provider);
    }

    /// Increments a matched skill counter (e.g. `"help"`, `"todo"`, `"card_slash"`).
    pub fn record_skill(&self, skill: &'static str) {
        inc_static(&mut self.pending.lock().skills, skill);
    }

    /// Increments a turn outcome counter (e.g. `"ok"`, `"err"`, `"rate_limited"`, `"dedup"`).
    pub fn record_outcome(&self, outcome: &'static str) {
        inc_static(&mut self.pending.lock().outcomes, outcome);
    }

    /// Swaps out pending deltas and merges them into today's UTC rollup row in SQLite.
    ///
    /// Restores the delta back into memory if the SQLite write fails.
    pub async fn flush_to_db(&self, db: &AsyncDb, now_unix: i64) -> Result<()> {
        let _io = self.io_lock.lock().await;
        let delta = {
            let mut guard = self.pending.lock();
            if guard.is_empty() {
                return Ok(());
            }
            std::mem::take(&mut *guard)
        };
        let backup = delta.clone();
        let day_key = format_utc_date(now_unix);
        let expires_at = now_unix.saturating_add(RETENTION_SECS);
        let res = db
            .write(move |conn| {
                conn.namespace::<DailyUsageRollup>(TELEMETRY_NS).update(
                    TELEMETRY_SCOPE,
                    &day_key,
                    now_unix,
                    Some(expires_at),
                    |slot| {
                        let rollup = slot.get_or_insert_with(DailyUsageRollup::default);
                        rollup.merge_buckets(&delta);
                        Ok(())
                    },
                )
            })
            .await;
        if let Err(err) = res {
            self.pending.lock().merge_from(&backup);
            return Err(err);
        }
        Ok(())
    }

    /// Reads an aggregate summary over the trailing `days` UTC calendar days (clamped to `1..=35`),
    /// including any currently unflushed in-memory counters.
    pub async fn read_summary(
        &self,
        db: &AsyncDb,
        now_unix: i64,
        days: usize,
    ) -> Result<UsageSummary> {
        let _io = self.io_lock.lock().await;
        let window_days = days.clamp(1, MAX_WINDOW_DAYS);
        let back_days = i64::try_from(window_days.saturating_sub(1)).unwrap_or(0);
        let cutoff = format_utc_date(now_unix.saturating_sub(back_days.saturating_mul(86_400)));
        let today = format_utc_date(now_unix);

        let rows = db
            .read(move |conn| {
                conn.namespace::<DailyUsageRollup>(TELEMETRY_NS)
                    .list_scope(TELEMETRY_SCOPE, now_unix)
            })
            .await?;

        let mut summary = UsageSummary::default();
        let mut saw_today = false;
        for (day, rollup) in rows {
            if day < cutoff {
                continue;
            }
            if day == today {
                saw_today = true;
            }
            summary.days_recorded = summary.days_recorded.saturating_add(1);
            summary.counters.merge_from(&rollup);
        }

        let pending = self.pending.lock();
        if !pending.is_empty() {
            if !saw_today {
                summary.days_recorded = summary.days_recorded.saturating_add(1);
            }
            summary.counters.merge_buckets(&pending);
        }
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_store::Db;

    #[tokio::test]
    async fn flush_merges_rollups_skips_empty_and_filters_window() {
        let db = AsyncDb::new(Db::open_in_memory().unwrap());
        let tel = UsageTelemetry::new();
        let day_0 = 1_798_502_400; // 2026-12-29T00:00:00Z
        let day_old = day_0 - 32 * 86_400;

        // Empty flush writes no row.
        tel.flush_to_db(&db, day_0).await.unwrap();
        assert_eq!(db.read(Db::stats).await.unwrap().plugin_kv, 0);

        // Seed an old day outside the 30-day window.
        tel.record_surface("http");
        tel.record_skill("ping");
        tel.flush_to_db(&db, day_old).await.unwrap();

        // Two flushes on the same day merge cleanly.
        tel.record_surface("telegram");
        tel.record_provider("gemini");
        tel.record_skill("help");
        tel.record_outcome("ok");
        tel.flush_to_db(&db, day_0).await.unwrap();

        tel.record_surface("telegram");
        tel.record_skill("todo");
        tel.record_outcome("ok");
        tel.flush_to_db(&db, day_0 + 60).await.unwrap();

        // Unflushed in-memory delta is immediately visible in read_summary.
        tel.record_surface("discord");
        tel.record_outcome("rate_limited");

        let summary = tel.read_summary(&db, day_0 + 120, 30).await.unwrap();
        assert_eq!(summary.days_recorded, 1);
        assert_eq!(summary.counters.surfaces.get("http"), None);
        assert_eq!(summary.counters.surfaces.get("telegram"), Some(&2));
        assert_eq!(summary.counters.surfaces.get("discord"), Some(&1));
        assert_eq!(summary.counters.providers.get("gemini"), Some(&1));
        assert_eq!(summary.counters.skills.get("help"), Some(&1));
        assert_eq!(summary.counters.skills.get("todo"), Some(&1));
        assert_eq!(summary.counters.skills.get("ping"), None);
        assert_eq!(summary.counters.outcomes.get("ok"), Some(&2));
        assert_eq!(summary.counters.outcomes.get("rate_limited"), Some(&1));

        let json_val = serde_json::to_value(&summary).unwrap();
        assert_eq!(json_val["days_recorded"], 1);
        assert_eq!(json_val["surfaces"]["telegram"], 2);
        assert_eq!(json_val["providers"]["gemini"], 1);
        assert_eq!(json_val["skills"]["help"], 1);
        assert_eq!(json_val["outcomes"]["ok"], 2);

        let rollup_json = serde_json::to_value(DailyUsageRollup {
            surfaces: summary.counters.surfaces.clone(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(rollup_json["surfaces"]["discord"], 1);

        // Failing flush against a shut-down AsyncDb restores pending deltas intact.
        let closed_db = AsyncDb::new(Db::open_in_memory().unwrap());
        closed_db.shutdown().await;
        tel.record_skill("calc");
        assert!(tel.flush_to_db(&closed_db, day_0 + 120).await.is_err());

        let summary2 = tel.read_summary(&db, day_0 + 120, 30).await.unwrap();
        assert_eq!(summary2.counters.surfaces.get("discord"), Some(&1));
        assert_eq!(summary2.counters.outcomes.get("rate_limited"), Some(&1));
        assert_eq!(summary2.counters.skills.get("calc"), Some(&1));
    }
}
