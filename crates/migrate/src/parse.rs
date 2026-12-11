//! Legacy Redis `rb:v2:*` key routing and payload decoders.

use std::collections::HashMap;

use rb_core::MAX_HISTORY_TEXT_BYTES;
use rb_store::{EntryKind, EntryRevision, UsageSummary};

/// Parsed `rb:v2:*` Redis key target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedV2Key {
    Meta,
    Entry { kind: EntryKind, name: String },
    Audit { kind: EntryKind, name: String },
    Pref { qq: String, scope: String },
    Context { qq: String, grp: String },
    Usage { qq: String, grp: String },
    Todo { scope: String },
    Vote { scope: String },
    Quote { scope: String },
    Watch { qq: String },
    LogsCache { scope: String },
    Unknown(String),
}

/// Parses an `rb:v2:*` Redis key name into a typed [`ParsedV2Key`].
pub fn parse_v2_key(raw: &str) -> ParsedV2Key {
    let Some(rest) = raw.strip_prefix("rb:v2:") else {
        return ParsedV2Key::Unknown(raw.to_string());
    };
    if rest == "meta" {
        return ParsedV2Key::Meta;
    }
    for (prefix, kind) in [
        ("alias:", EntryKind::Alias),
        ("prompt:", EntryKind::Prompt),
        ("cfg:", EntryKind::Cfg),
        ("kv:", EntryKind::Kv),
    ] {
        if let Some(name) = rest.strip_prefix(prefix) {
            return if name.is_empty() {
                ParsedV2Key::Unknown(raw.to_string())
            } else {
                ParsedV2Key::Entry {
                    kind,
                    name: name.to_string(),
                }
            };
        }
    }
    if let Some(audit_rest) = rest.strip_prefix("audit:")
        && let Some((kind_str, name)) = audit_rest.split_once(':')
        && !name.is_empty()
        && let Some(kind) = EntryKind::parse(kind_str)
    {
        return ParsedV2Key::Audit {
            kind,
            name: name.to_string(),
        };
    }
    if let Some(pref_rest) = rest.strip_prefix("pref:")
        && let Some((qq, scope)) = pref_rest.split_once(':')
    {
        return ParsedV2Key::Pref {
            qq: qq.to_string(),
            scope: scope.to_string(),
        };
    }
    if let Some(ctx_rest) = rest.strip_prefix("ctx:")
        && let Some((qq, grp)) = ctx_rest.split_once(':')
    {
        return ParsedV2Key::Context {
            qq: qq.to_string(),
            grp: grp.to_string(),
        };
    }
    if let Some(usage_rest) = rest.strip_prefix("usage:")
        && let Some((qq, grp)) = usage_rest.split_once(':')
    {
        return ParsedV2Key::Usage {
            qq: qq.to_string(),
            grp: grp.to_string(),
        };
    }
    if let Some(scope) = rest.strip_prefix("todo:")
        && !scope.is_empty()
    {
        return ParsedV2Key::Todo {
            scope: scope.to_string(),
        };
    }
    if let Some(scope) = rest.strip_prefix("vote:")
        && !scope.is_empty()
    {
        return ParsedV2Key::Vote {
            scope: scope.to_string(),
        };
    }
    if let Some(scope) = rest.strip_prefix("quote:")
        && !scope.is_empty()
    {
        return ParsedV2Key::Quote {
            scope: scope.to_string(),
        };
    }
    if let Some(qq) = rest.strip_prefix("watch:")
        && !qq.is_empty()
    {
        return ParsedV2Key::Watch { qq: qq.to_string() };
    }
    if let Some(scope) = rest.strip_prefix("logs:")
        && !scope.is_empty()
    {
        return ParsedV2Key::LogsCache {
            scope: scope.to_string(),
        };
    }
    ParsedV2Key::Unknown(raw.to_string())
}

/// Extracted Redis key payload ready for snapshot planning.
///
/// `ttl_secs`: `None` = persistent (`-1`), `Some(0)` = already expired / missing (`-2` or `0`), `Some(n)` = remaining seconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationRecord {
    Meta(HashMap<String, String>),
    Entry {
        kind: EntryKind,
        name: String,
        value: String,
    },
    Audit {
        kind: EntryKind,
        name: String,
        items: Vec<String>,
    },
    Pref {
        qq: String,
        scope: String,
        fields: HashMap<String, String>,
    },
    Context {
        qq: String,
        grp: String,
        items: Vec<String>,
        ttl_secs: Option<i64>,
    },
    Usage {
        qq: String,
        grp: String,
        fields: HashMap<String, String>,
        ttl_secs: Option<i64>,
    },
    Todo {
        scope: String,
        board_json: String,
    },
    Vote {
        scope: String,
        fields: HashMap<String, String>,
        ttl_secs: Option<i64>,
    },
    Quote {
        scope: String,
        fields: HashMap<String, String>,
    },
    Watch {
        qq: String,
        symbols_json: String,
    },
    LogsCache {
        scope: String,
        value: String,
        ttl_secs: Option<i64>,
    },
    Unknown(String),
}

pub(crate) fn parse_bool_str(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

pub(crate) fn parse_u64_field(fields: &HashMap<String, String>, key: &str) -> u64 {
    fields
        .get(key)
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

pub(crate) fn parse_legacy_revision(raw: &str, fallback_ts: i64) -> EntryRevision {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) {
        let value = v
            .get("value")
            .and_then(|x| x.as_str())
            .map_or_else(|| raw.to_string(), str::to_string);
        let updated_by = v
            .get("updatedBy")
            .or_else(|| v.get("updated_by"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let updated_at = v
            .get("updatedAt")
            .or_else(|| v.get("updated_at"))
            .and_then(|x| {
                x.as_i64()
                    .or_else(|| x.as_str().and_then(rb_core::time::parse_flexible_utc_secs))
            })
            .unwrap_or(fallback_ts);
        return EntryRevision {
            id: 0,
            value,
            updated_by,
            updated_at,
        };
    }
    EntryRevision {
        id: 0,
        value: raw.to_string(),
        updated_by: String::new(),
        updated_at: fallback_ts,
    }
}

pub(crate) fn parse_legacy_usage(fields: &HashMap<String, String>, now_unix: i64) -> UsageSummary {
    let mut summary = UsageSummary {
        total_calls: parse_u64_field(fields, "total_calls"),
        total_in: parse_u64_field(fields, "total_in"),
        total_out: parse_u64_field(fields, "total_out"),
        updated_at: now_unix,
        ..Default::default()
    };
    if let Some(raw_last) = fields.get("last")
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(raw_last)
    {
        summary.last_model = v
            .get("modelId")
            .or_else(|| v.get("model"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        summary.last_in = v
            .get("inputTokens")
            .or_else(|| v.get("input_tokens"))
            .or_else(|| v.get("prompt_tokens"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        summary.last_out = v
            .get("outputTokens")
            .or_else(|| v.get("output_tokens"))
            .or_else(|| v.get("completion_tokens"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        summary.last_reasoning = v
            .get("reasoningTokens")
            .or_else(|| v.get("reasoning_tokens"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        summary.last_total = v
            .get("totalTokens")
            .or_else(|| v.get("total_tokens"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(summary.last_in + summary.last_out);
        summary.last_cost = v.get("cost").and_then(serde_json::Value::as_f64);
    }
    summary
}

pub(crate) fn sanitize_legacy_history_turn(
    raw_turn: &str,
) -> std::result::Result<Option<String>, serde_json::Error> {
    let msgs = serde_json::from_str::<Vec<rb_core::Message>>(raw_turn)?;
    let sanitized: Vec<rb_core::Message> = msgs
        .iter()
        .map(|m| m.sanitize_for_history(MAX_HISTORY_TEXT_BYTES))
        .collect();
    Ok(serde_json::to_string(&sanitized).ok())
}
