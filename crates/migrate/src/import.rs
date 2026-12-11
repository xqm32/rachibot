//! Snapshot planner and SQLite bulk importer for legacy Redis records.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use rb_core::{DomainError, Locale, Result};
use rb_store::{Db, Entry, EntryKind, ImportStats, MigrationSnapshot, UserPref};

use crate::MIGRATED_META_KEY;
use crate::parse::{
    MigrationRecord, parse_bool_str, parse_legacy_revision, parse_legacy_usage,
    sanitize_legacy_history_turn,
};

const CONTEXT_DEFAULT_TTL_SECS: i64 = 2 * 3600;
const USAGE_DEFAULT_TTL_SECS: i64 = 30 * 24 * 3600;
const VOTE_DEFAULT_TTL_SECS: i64 = 24 * 3600;
const LOGS_DEFAULT_TTL_SECS: i64 = 3600;
const MAX_CONTEXT_TURNS: usize = 42;
const MAX_AUDIT_ENTRIES: usize = 42;
const MAX_QUOTES: usize = 100;

/// Summary report produced by a dry-run or live migration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationReport {
    pub dry_run: bool,
    pub skip_ephemeral: bool,
    pub scanned: usize,
    pub migrated_keys: usize,
    pub skipped_keys: usize,
    pub by_category: BTreeMap<&'static str, usize>,
    pub unmatched: Vec<String>,
    pub warnings: Vec<String>,
    pub import_stats: Option<ImportStats>,
}

impl MigrationReport {
    /// Renders a concise summary report.
    pub fn format(&self) -> String {
        let mode = if self.dry_run {
            "Dry-Run (no SQLite writes)"
        } else {
            "Live Import"
        };
        let mut out = String::new();
        let _ = writeln!(out, "rachibot Redis (rb:v2:*) -> SQLite · {mode}");
        let _ = writeln!(out, "• Scanned keys: {}", self.scanned);
        let _ = writeln!(out, "• Migrated keys: {}", self.migrated_keys);
        let _ = writeln!(out, "• Skipped keys: {}", self.skipped_keys);
        if !self.by_category.is_empty() {
            let parts: Vec<String> = self
                .by_category
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            let _ = writeln!(out, "• Categories: {}", parts.join(", "));
        }
        if let Some(stats) = &self.import_stats {
            let _ = writeln!(
                out,
                "• SQLite rows written: meta={}, entries={}, revisions={}, prefs={}, session_turns={}, session_usage={}, plugin_kv={}",
                stats.meta,
                stats.entries,
                stats.revisions,
                stats.user_prefs,
                stats.session_turns,
                stats.session_usage,
                stats.plugin_kv
            );
        }
        for w in &self.warnings {
            let _ = writeln!(out, "WARN: {w}");
        }
        if !self.unmatched.is_empty() {
            let shown: Vec<&str> = self.unmatched.iter().take(20).map(String::as_str).collect();
            let _ = writeln!(
                out,
                "• Unmatched keys ({}): {}",
                self.unmatched.len(),
                shown.join(", ")
            );
        }
        out.trim_end().to_string()
    }
}

/// Converts extracted Redis records into a [`MigrationSnapshot`] and [`MigrationReport`],
/// moving owned strings directly to minimize peak RSS.
pub fn build_snapshot(
    records: Vec<MigrationRecord>,
    now_unix: i64,
    skip_ephemeral: bool,
) -> (MigrationSnapshot, MigrationReport) {
    let mut snap = MigrationSnapshot::default();
    let mut report = MigrationReport {
        skip_ephemeral,
        scanned: records.len(),
        ..Default::default()
    };

    for rec in records {
        match rec {
            MigrationRecord::Meta(fields) => {
                if fields.is_empty() {
                    report.skipped_keys += 1;
                    continue;
                }
                let mut pairs: Vec<(String, String)> = fields.into_iter().collect();
                pairs.sort_by(|a, b| a.0.cmp(&b.0));
                snap.meta.extend(pairs);
                bump(&mut report, "meta");
            }
            MigrationRecord::Entry { kind, name, value } => {
                if kind == EntryKind::Cfg && name == "lol" {
                    report.warnings.push(
                        "Legacy rb:v2:cfg:lol migrated; prefer LOL_API_TOKEN env var".to_string(),
                    );
                }
                snap.entries.push(Entry {
                    kind,
                    name,
                    value,
                    updated_by: "migrate".to_string(),
                    updated_at: now_unix,
                });
                bump(&mut report, kind.as_str());
            }
            MigrationRecord::Audit {
                kind,
                name,
                mut items,
            } => {
                if items.is_empty() {
                    report.skipped_keys += 1;
                    continue;
                }
                let start = items.len().saturating_sub(MAX_AUDIT_ENTRIES);
                for item in items.drain(start..) {
                    snap.revisions.push((
                        kind,
                        name.clone(),
                        parse_legacy_revision(&item, now_unix),
                    ));
                }
                bump(&mut report, "audit");
            }
            MigrationRecord::Pref { qq, scope, fields } => {
                if fields.is_empty() {
                    report.skipped_keys += 1;
                    continue;
                }
                let mut pref = UserPref {
                    context_enabled: fields.get("context").and_then(|v| parse_bool_str(v)),
                    cheerio_enabled: fields.get("cheerio").and_then(|v| parse_bool_str(v)),
                    context_len: fields
                        .get("length")
                        .and_then(|v| v.trim().parse::<u8>().ok())
                        .filter(|&n| n <= 42),
                    lang: fields.get("lang").and_then(|v| Locale::parse(v)),
                    extra: None,
                };
                let mut extra_pairs: Vec<(String, String)> = fields
                    .into_iter()
                    .filter(|(k, _)| {
                        !matches!(k.as_str(), "context" | "cheerio" | "length" | "lang")
                    })
                    .collect();
                extra_pairs.sort_by(|a, b| a.0.cmp(&b.0));
                for (k, v) in extra_pairs {
                    pref.set_extra(k, serde_json::Value::String(v));
                }
                snap.user_prefs.push((qq, scope, pref));
                bump(&mut report, "pref");
            }
            MigrationRecord::Context {
                qq,
                grp,
                mut items,
                ttl_secs,
            } => {
                if skip_ephemeral || ttl_secs == Some(0) || items.is_empty() {
                    report.skipped_keys += 1;
                    continue;
                }
                let ttl = ttl_secs
                    .filter(|&t| t > 0)
                    .unwrap_or(CONTEXT_DEFAULT_TTL_SECS);
                let expires_at = now_unix.saturating_add(ttl);
                let start = items.len().saturating_sub(MAX_CONTEXT_TURNS);
                let mut kept = 0usize;
                for raw_turn in items.drain(start..) {
                    match sanitize_legacy_history_turn(&raw_turn) {
                        Ok(Some(encoded)) => {
                            snap.session_turns
                                .push((qq.clone(), grp.clone(), encoded, expires_at));
                            kept += 1;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            report.warnings.push(format!(
                                "Skipped corrupt context turn in rb:v2:ctx:{qq}:{grp}: {err}"
                            ));
                        }
                    }
                }
                if kept > 0 {
                    bump(&mut report, "context");
                } else {
                    report.skipped_keys += 1;
                }
            }
            MigrationRecord::Usage {
                qq,
                grp,
                fields,
                ttl_secs,
            } => {
                if ttl_secs == Some(0) || fields.is_empty() {
                    report.skipped_keys += 1;
                    continue;
                }
                let ttl = ttl_secs
                    .filter(|&t| t > 0)
                    .unwrap_or(USAGE_DEFAULT_TTL_SECS);
                let summary = parse_legacy_usage(&fields, now_unix);
                snap.session_usage
                    .push((qq, grp, summary, now_unix.saturating_add(ttl)));
                bump(&mut report, "usage");
            }
            MigrationRecord::Todo { scope, board_json } => {
                snap.plugin_kv.push((
                    "todo".to_string(),
                    scope,
                    "board".to_string(),
                    board_json,
                    now_unix,
                    None,
                ));
                bump(&mut report, "todo");
            }
            MigrationRecord::Vote {
                scope,
                mut fields,
                ttl_secs,
            } => {
                if ttl_secs == Some(0) || fields.is_empty() {
                    report.skipped_keys += 1;
                    continue;
                }
                let Some(meta_json) = fields.remove("_meta") else {
                    report.skipped_keys += 1;
                    report
                        .warnings
                        .push(format!("Vote rb:v2:vote:{scope} missing _meta; skipped"));
                    continue;
                };
                let exp =
                    Some(now_unix.saturating_add(
                        ttl_secs.filter(|&t| t > 0).unwrap_or(VOTE_DEFAULT_TTL_SECS),
                    ));
                snap.plugin_kv.push((
                    "vote".to_string(),
                    scope.clone(),
                    "meta".to_string(),
                    meta_json,
                    now_unix,
                    exp,
                ));
                let mut ballot_pairs: Vec<(String, String)> = fields
                    .into_iter()
                    .filter_map(|(k, v)| k.strip_prefix("v:").map(|qq| (qq.to_string(), v)))
                    .collect();
                ballot_pairs.sort_by(|a, b| a.0.cmp(&b.0));
                for (qq, choice) in ballot_pairs {
                    snap.plugin_kv.push((
                        "vote".to_string(),
                        scope.clone(),
                        format!("ballot:{qq}"),
                        choice,
                        now_unix,
                        exp,
                    ));
                }
                bump(&mut report, "vote");
            }
            MigrationRecord::Quote { scope, fields } => {
                if fields.is_empty() {
                    report.skipped_keys += 1;
                    continue;
                }
                let explicit_seq = fields
                    .get("_seq")
                    .and_then(|s| s.trim().parse::<i64>().ok())
                    .unwrap_or(0);
                let mut entries: Vec<(i64, String)> = fields
                    .into_iter()
                    .filter_map(|(k, v)| {
                        if k == "_seq" {
                            return None;
                        }
                        k.trim().parse::<i64>().ok().map(|id| (id, v))
                    })
                    .collect();
                entries.sort_by_key(|(seq, _)| *seq);
                if entries.len() > MAX_QUOTES {
                    entries.drain(..entries.len() - MAX_QUOTES);
                }
                let max_id = entries.last().map_or(0, |(seq, _)| *seq);
                let next_seq = explicit_seq.max(max_id);
                if next_seq == 0 && entries.is_empty() {
                    report.skipped_keys += 1;
                    continue;
                }
                snap.plugin_kv.push((
                    "quote".to_string(),
                    scope.clone(),
                    "_seq".to_string(),
                    next_seq.to_string(),
                    now_unix,
                    None,
                ));
                for (seq, payload) in entries {
                    snap.plugin_kv.push((
                        "quote".to_string(),
                        scope.clone(),
                        format!("{seq:06}"),
                        payload,
                        now_unix,
                        None,
                    ));
                }
                bump(&mut report, "quote");
            }
            MigrationRecord::Watch { qq, symbols_json } => {
                snap.plugin_kv.push((
                    "watch".to_string(),
                    qq,
                    "symbols".to_string(),
                    symbols_json,
                    now_unix,
                    None,
                ));
                bump(&mut report, "watch");
            }
            MigrationRecord::LogsCache {
                scope,
                value,
                ttl_secs,
            } => {
                if skip_ephemeral || ttl_secs == Some(0) {
                    report.skipped_keys += 1;
                    continue;
                }
                let ttl = ttl_secs.filter(|&t| t > 0).unwrap_or(LOGS_DEFAULT_TTL_SECS);
                snap.plugin_kv.push((
                    "logs".to_string(),
                    scope,
                    "latest".to_string(),
                    value,
                    now_unix,
                    Some(now_unix.saturating_add(ttl)),
                ));
                bump(&mut report, "logs");
            }
            MigrationRecord::Unknown(raw_key) => {
                report.skipped_keys += 1;
                report.unmatched.push(raw_key);
            }
        }
    }

    (snap, report)
}

/// Plans and optionally executes a migration into `db`.
pub fn run_migration(
    db: Option<&Db>,
    records: Vec<MigrationRecord>,
    dry_run: bool,
    skip_ephemeral: bool,
    now_unix: i64,
) -> Result<MigrationReport> {
    let (mut snap, mut report) = build_snapshot(records, now_unix, skip_ephemeral);
    report.dry_run = dry_run;
    if !dry_run {
        let Some(target_db) = db else {
            return Err(DomainError::internal(
                "target SQLite database is required for live migration",
            ));
        };
        snap.meta
            .push((MIGRATED_META_KEY.to_string(), now_unix.to_string()));
        let stats = target_db.import_snapshot(&snap)?;
        report.import_stats = Some(stats);
    }
    Ok(report)
}

fn bump(report: &mut MigrationReport, cat: &'static str) {
    report.migrated_keys += 1;
    *report.by_category.entry(cat).or_insert(0) += 1;
}
