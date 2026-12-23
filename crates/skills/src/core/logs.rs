//! Match log search and presigned download skills (`logs`, `log`).

use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use rb_core::time::{format_shanghai_datetime, format_utc_date, parse_flexible_utc_secs};
use rb_core::{ActionButton, DomainError, Result, json_struct, locale_text};

use crate::{SkillContext, SkillOutcome};

locale_text!(TEXT (LogsText) => {
    not_configured: {
        zh: "未配置日志对象存储（Logs S3）",
        en: "Logs S3 storage is not configured",
    },
    syntax: {
        zh: "/x logs <环境名>（可选 #all / #when:<日期> / #deck）",
        en: "/x logs <env> (optional #all / #when:<date> / #deck)",
    },
    footer: { zh: "\n\n💡 下载链接：/x log <序号>", en: "\n\n💡 Presign URL: /x log <index>" },
    draw_suffix: { zh: " · 🤝 平局", en: " · 🤝 Draw" },
    unfinished_suffix: { zh: " · ⏸️ 未完赛", en: " · ⏸️ Unfinished" },
    log_syntax: {
        zh: "/x log <序号>（需先用 /x logs <环境名> 获取列表）",
        en: "/x log <index> (run /x logs <env> first)",
    },
    invalid_env: {
        zh: "环境名仅支持字母、数字、点、横线和下划线（最长 64 字符）",
        en: "Environment name may only contain letters, digits, '.', '-', and '_' (max 64 chars)",
    },
    when_empty: {
        zh: "#when 日期不能为空（支持 YYYY-MM-DD 或 RFC3339）",
        en: "#when date cannot be empty (use YYYY-MM-DD or RFC3339)",
    },
    when_invalid: {
        zh: "无效的 #when 日期（支持 YYYY-MM-DD 或 RFC3339）",
        en: "Invalid #when date (use YYYY-MM-DD or RFC3339)",
    },
    not_found: {
        zh: "未找到环境 {env} 近两日的对局日志",
        en: "No logs found for environment {env} in the past 2 days",
    },
    no_cache: {
        zh: "当前没有缓存的日志列表，请先发 /x logs <环境名>",
        en: "No cached log list; run /x logs <env> first",
    },
    index_out_of_range: {
        zh: "日志序号 {idx} 超出范围（可选 1~{max}）",
        en: "Log index {idx} out of range (1-{max})",
    },
});

fn is_valid_logs_env(env: &str) -> bool {
    !env.is_empty()
        && env.len() <= 64
        && env != "."
        && env != ".."
        && env
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchOutcome {
    Winner(u64),
    Draw,
    Unfinished,
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum StatePhase {
    #[default]
    None,
    GameEnd,
    Other,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct StoreStateSummary {
    phase: StatePhase,
    winner: Option<u64>,
}

impl StoreStateSummary {
    const fn into_outcome(self) -> MatchOutcome {
        if let Some(who) = self.winner {
            MatchOutcome::Winner(who)
        } else {
            match self.phase {
                StatePhase::GameEnd => MatchOutcome::Draw,
                StatePhase::Other => MatchOutcome::Unfinished,
                StatePhase::None => MatchOutcome::Unknown,
            }
        }
    }
}

struct LenientPhase(StatePhase);

impl<'de> serde::Deserialize<'de> for LenientPhase {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = LenientPhase;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a game phase string or null")
            }

            fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E> {
                let phase = if v == "gameEnd" {
                    StatePhase::GameEnd
                } else if v.is_empty() {
                    StatePhase::None
                } else {
                    StatePhase::Other
                };
                Ok(LenientPhase(phase))
            }

            fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(LenientPhase(StatePhase::None))
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(LenientPhase(StatePhase::None))
            }

            fn visit_bool<E>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LenientPhase(StatePhase::None))
            }

            fn visit_i64<E>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LenientPhase(StatePhase::None))
            }

            fn visit_u64<E>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LenientPhase(StatePhase::None))
            }

            fn visit_f64<E>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LenientPhase(StatePhase::None))
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(LenientPhase(StatePhase::None))
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(LenientPhase(StatePhase::None))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

struct LenientU64(Option<u64>);

impl<'de> serde::Deserialize<'de> for LenientU64 {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = LenientU64;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an unsigned integer or null")
            }

            fn visit_u64<E>(self, v: u64) -> std::result::Result<Self::Value, E> {
                Ok(LenientU64(Some(v)))
            }

            fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E> {
                Ok(LenientU64(u64::try_from(v).ok()))
            }

            fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(LenientU64(None))
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(LenientU64(None))
            }

            fn visit_bool<E>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LenientU64(None))
            }

            fn visit_f64<E>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LenientU64(None))
            }

            fn visit_str<E>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LenientU64(None))
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(LenientU64(None))
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(LenientU64(None))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

struct LenientStoreIdx(Option<usize>);

impl<'de> serde::Deserialize<'de> for LenientStoreIdx {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = LenientStoreIdx;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a store index integer or null")
            }

            fn visit_u64<E>(self, v: u64) -> std::result::Result<Self::Value, E> {
                Ok(LenientStoreIdx(usize::try_from(v).ok()))
            }

            fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E> {
                Ok(LenientStoreIdx(usize::try_from(v).ok()))
            }

            fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(LenientStoreIdx(None))
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(LenientStoreIdx(None))
            }

            fn visit_bool<E>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LenientStoreIdx(None))
            }

            fn visit_f64<E>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LenientStoreIdx(None))
            }

            fn visit_str<E>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LenientStoreIdx(None))
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(LenientStoreIdx(None))
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(LenientStoreIdx(None))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

impl<'de> serde::Deserialize<'de> for StoreStateSummary {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = StoreStateSummary;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a store entry object, array, primitive, or null")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut summary = StoreStateSummary::default();
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    match key.as_ref() {
                        "phase" => {
                            summary.phase = map.next_value::<LenientPhase>()?.0;
                        }
                        "winner" => {
                            summary.winner = map.next_value::<LenientU64>()?.0;
                        }
                        _ => {
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(summary)
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(StoreStateSummary::default())
            }

            fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(StoreStateSummary::default())
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(StoreStateSummary::default())
            }

            fn visit_bool<E>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(StoreStateSummary::default())
            }

            fn visit_i64<E>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(StoreStateSummary::default())
            }

            fn visit_u64<E>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(StoreStateSummary::default())
            }

            fn visit_f64<E>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(StoreStateSummary::default())
            }

            fn visit_str<E>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(StoreStateSummary::default())
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct StateRefSummary {
    store_idx: Option<usize>,
    inline: StoreStateSummary,
}

impl<'de> serde::Deserialize<'de> for StateRefSummary {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = StateRefSummary;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a serialized state ref, object, array, primitive, or null")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut summary = StateRefSummary::default();
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    match key.as_ref() {
                        "$" => {
                            summary.store_idx = map.next_value::<LenientStoreIdx>()?.0;
                        }
                        "phase" => {
                            summary.inline.phase = map.next_value::<LenientPhase>()?.0;
                        }
                        "winner" => {
                            summary.inline.winner = map.next_value::<LenientU64>()?.0;
                        }
                        _ => {
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(summary)
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(StateRefSummary::default())
            }

            fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(StateRefSummary::default())
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(StateRefSummary::default())
            }

            fn visit_bool<E>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(StateRefSummary::default())
            }

            fn visit_i64<E>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(StateRefSummary::default())
            }

            fn visit_u64<E>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(StateRefSummary::default())
            }

            fn visit_f64<E>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(StateRefSummary::default())
            }

            fn visit_str<E>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(StateRefSummary::default())
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

fn deserialize_store_summaries<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<StoreStateSummary>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;

    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Vec<StoreStateSummary>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a store array or null")
        }

        fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut out = Vec::new();
            while let Some(item) = seq.next_element::<StoreStateSummary>()? {
                out.push(item);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_any(Visitor)
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct MatchLogEntrySummary {
    s: StateRefSummary,
}

fn deserialize_last_log_state<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<StateRefSummary>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct LastLogVisitor;

    impl<'de> serde::de::Visitor<'de> for LastLogVisitor {
        type Value = Option<StateRefSummary>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a log array or null")
        }

        fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut last = None;
            while let Some(entry) = seq.next_element::<Option<MatchLogEntrySummary>>()? {
                if let Some(entry) = entry {
                    last = Some(entry.s);
                }
            }
            Ok(last)
        }
    }

    deserializer.deserialize_any(LastLogVisitor)
}

fn deserialize_first_and_last_log_states<'de, D>(
    deserializer: D,
) -> std::result::Result<(Option<serde_json::Value>, Option<StateRefSummary>), D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct FirstLastLogVisitor;

    impl<'de> serde::de::Visitor<'de> for FirstLastLogVisitor {
        type Value = (Option<serde_json::Value>, Option<StateRefSummary>);

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a log array or null")
        }

        fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
            Ok((None, None))
        }

        fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
            Ok((None, None))
        }

        fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let first = seq
                .next_element::<Option<MatchLogEntryRef>>()?
                .flatten()
                .map(|entry| entry.s);
            let mut last = None;
            while let Some(entry) = seq.next_element::<Option<MatchLogEntrySummary>>()? {
                if let Some(entry) = entry {
                    last = Some(entry.s);
                }
            }
            Ok((first, last))
        }
    }

    deserializer.deserialize_any(FirstLastLogVisitor)
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct MatchLogDoc {
    m: MatchLogMeta,
    #[serde(deserialize_with = "deserialize_store_summaries")]
    store: Vec<StoreStateSummary>,
    #[serde(rename = "log", deserialize_with = "deserialize_last_log_state")]
    last_state: Option<StateRefSummary>,
}
#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct MatchLogDocWithState {
    m: MatchLogMeta,
    store: Vec<serde_json::Value>,
    #[serde(
        rename = "log",
        deserialize_with = "deserialize_first_and_last_log_states"
    )]
    log_bounds: (Option<serde_json::Value>, Option<StateRefSummary>),
}
json_struct! { struct MatchLogEntryRef { s: serde_json::Value } }
json_struct! {
    #[serde(rename_all = "camelCase")]
    struct MatchLogMeta {
        room_id: i64,
        players: Vec<MatchLogPlayer>,
        winner: Option<u64>,
    }
}
json_struct! { struct MatchLogPlayer { who: Option<u64>, name: String } }

fn resolve_summary_outcome(
    meta_winner: Option<u64>,
    store: &[StoreStateSummary],
    last_state: Option<StateRefSummary>,
) -> MatchOutcome {
    if let Some(who) = meta_winner {
        return MatchOutcome::Winner(who);
    }
    let Some(state_ref) = last_state else {
        return MatchOutcome::Unknown;
    };
    let summary = state_ref
        .store_idx
        .and_then(|idx| store.get(idx).copied())
        .unwrap_or(state_ref.inline);
    summary.into_outcome()
}

fn resolve_value_ref<'a>(
    store: &'a [serde_json::Value],
    mut val: &'a serde_json::Value,
) -> &'a serde_json::Value {
    for _ in 0..8 {
        let Some(idx) = val
            .as_object()
            .and_then(|obj| obj.get("$"))
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
        else {
            break;
        };
        let Some(next) = store.get(idx) else {
            break;
        };
        val = next;
    }
    val
}

fn summary_from_value(store: &[serde_json::Value], val: &serde_json::Value) -> StoreStateSummary {
    let resolved = resolve_value_ref(store, val);
    let Some(obj) = resolved.as_object() else {
        return StoreStateSummary::default();
    };
    let phase = match obj.get("phase").and_then(serde_json::Value::as_str) {
        Some("gameEnd") => StatePhase::GameEnd,
        Some(s) if !s.is_empty() => StatePhase::Other,
        _ => StatePhase::None,
    };
    let winner = obj.get("winner").and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
    });
    StoreStateSummary { phase, winner }
}

fn resolve_value_outcome(
    meta_winner: Option<u64>,
    store: &[serde_json::Value],
    first_state: Option<&serde_json::Value>,
    last_state: Option<StateRefSummary>,
) -> MatchOutcome {
    if let Some(who) = meta_winner {
        return MatchOutcome::Winner(who);
    }
    if let Some(s_ref) = last_state {
        if let Some(idx) = s_ref.store_idx
            && let Some(val) = store.get(idx)
        {
            return summary_from_value(store, val).into_outcome();
        }
        return s_ref.inline.into_outcome();
    }
    first_state.map_or(MatchOutcome::Unknown, |first| {
        summary_from_value(store, first).into_outcome()
    })
}

fn format_match_header(
    idx: usize,
    room_id: i64,
    players: &[MatchLogPlayer],
    outcome: MatchOutcome,
    ts: i64,
    kib: f64,
    txt: &LogsText,
) -> String {
    let any_explicit_who = players.iter().any(|p| p.who.is_some());
    let mut matchup = players
        .iter()
        .enumerate()
        .map(|(p_idx, p)| {
            let is_winner = match outcome {
                MatchOutcome::Winner(w) => match p.who {
                    Some(who) => who == w,
                    None => !any_explicit_who && u64::try_from(p_idx).ok() == Some(w),
                },
                MatchOutcome::Draw | MatchOutcome::Unfinished | MatchOutcome::Unknown => false,
            };
            if is_winner {
                if p.name.is_empty() {
                    "🏆".to_string()
                } else {
                    format!("🏆 {}", p.name)
                }
            } else {
                p.name.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" 🆚 ");
    match outcome {
        MatchOutcome::Draw => matchup.push_str(txt.draw_suffix),
        MatchOutcome::Unfinished => matchup.push_str(txt.unfinished_suffix),
        MatchOutcome::Winner(_) | MatchOutcome::Unknown => {}
    }
    format!(
        "{}. {} 👉 {matchup}\n⏱️ {} ({kib:.2} KiB)",
        idx + 1,
        room_id,
        format_shanghai_datetime(ts),
    )
}

fn parse_logs_when(ctx: SkillContext<'_>, txt: &LogsText) -> Result<i64> {
    if !ctx.has_tag("when") {
        return Ok(ctx.now_unix);
    }
    let trimmed = ctx.tag("when").map_or("", str::trim);
    if trimmed.is_empty() {
        return Err(DomainError::bad_input(txt.when_empty));
    }
    parse_flexible_utc_secs(trimmed).ok_or_else(|| DomainError::bad_input(txt.when_invalid))
}

pub(crate) async fn run_logs(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let trimmed_arg = ctx.arg().trim();
    if trimmed_arg.parse::<usize>().is_ok() {
        return run_log_item(ctx).await;
    }
    if trimmed_arg.split_whitespace().count() > 1 {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&TEXT);
    if !ctx.rt.logs_s3.configured() {
        return Err(DomainError::unavailable(txt.not_configured));
    }
    let (env, _) = ctx.split_arg();
    if env.is_empty() {
        return Err(ctx.usage(txt.syntax, "/x logs prod"));
    }
    if !is_valid_logs_env(env) {
        return Err(DomainError::bad_input(txt.invalid_env));
    }
    ctx.require_admin_if_configured()?;

    let base_ts = parse_logs_when(ctx, txt)?;
    let today_prefix = format!("{env}/logs/{}/", format_utc_date(base_ts));
    let yest_prefix = format!(
        "{env}/logs/{}/",
        format_utc_date(base_ts.saturating_sub(86_400))
    );
    let (today_objs, yest_objs) = tokio::try_join!(
        ctx.rt.logs_s3.list(&today_prefix),
        ctx.rt.logs_s3.list(&yest_prefix)
    )?;
    let mut all_logs: Vec<(rb_infra::clients::ObjectInfo, i64)> = today_objs
        .into_iter()
        .chain(yest_objs)
        .filter_map(|obj| Some((parse_flexible_utc_secs(&obj.last_modified)?, obj)))
        .map(|(ts, obj)| (obj, ts))
        .collect();
    if all_logs.is_empty() {
        return Err(ctx.not_found(txt.not_found, &[("env", env)]));
    }
    all_logs.sort_by_key(|a| std::cmp::Reverse(a.1));
    all_logs.truncate(if ctx.has_tag("all") { 50 } else { 5 });

    let keys: Vec<String> = all_logs.iter().map(|(o, _)| o.key.clone()).collect();
    let (scope, now) = (ctx.group_scope(), ctx.now_unix);
    ctx.db()
        .write(move |db| {
            db.namespace::<Vec<String>>("logs").set_with_ttl(
                &scope,
                "latest",
                &keys,
                now,
                Some(now.saturating_add(3600)),
            )
        })
        .await?;

    let show_decks = crate::gaming::tcg_deck::wants_decks(ctx);
    let catalog = if show_decks {
        Some(crate::gaming::tcg_deck::load_catalog(ctx).await)
    } else {
        None
    };

    let results: Vec<(usize, String, i64, i64, Result<String>)> =
        stream::iter(all_logs.into_iter().enumerate())
            .map(|(idx, (obj, ts))| {
                let catalog = catalog.as_ref().map(std::sync::Arc::clone);
                async move {
                    #[allow(clippy::cast_precision_loss, reason = "KiB size display formatting")]
                    let kib = (obj.size as f64) / 1024.0;
                    let key = obj.key;
                    let res = if let Some(catalog) = catalog {
                        match ctx.rt.logs_s3.get_json::<MatchLogDocWithState>(&key).await {
                            Ok(doc) => {
                                let (first_state, last_state) = doc.log_bounds;
                                let outcome = resolve_value_outcome(
                                    doc.m.winner,
                                    &doc.store,
                                    first_state.as_ref(),
                                    last_state,
                                );
                                let extracted = first_state.as_ref().map_or_default(|s| {
                                    crate::gaming::tcg_deck::extract_log_decks(&doc.store, s)
                                });
                                let player_decks: Vec<(
                                    &str,
                                    Option<&crate::gaming::tcg_deck::RawDeck>,
                                )> = doc
                                    .m
                                    .players
                                    .iter()
                                    .enumerate()
                                    .map(|(p_idx, p)| {
                                        let deck = p
                                            .who
                                            .and_then(|who| {
                                                extracted
                                                    .iter()
                                                    .find(|(w, _)| *w == Some(who))
                                                    .map(|(_, d)| d)
                                            })
                                            .or_else(|| extracted.get(p_idx).map(|(_, d)| d));
                                        (p.name.as_str(), deck)
                                    })
                                    .collect();
                                let mut lines = vec![format_match_header(
                                    idx,
                                    doc.m.room_id,
                                    &doc.m.players,
                                    outcome,
                                    ts,
                                    kib,
                                    txt,
                                )];
                                crate::gaming::tcg_deck::append_player_decks(
                                    &mut lines,
                                    &player_decks,
                                    &catalog,
                                    ctx.locale,
                                );
                                Ok(lines.join("\n"))
                            }
                            Err(err) => Err(err),
                        }
                    } else {
                        match ctx.rt.logs_s3.get_json::<MatchLogDoc>(&key).await {
                            Ok(doc) => {
                                let outcome = resolve_summary_outcome(
                                    doc.m.winner,
                                    &doc.store,
                                    doc.last_state,
                                );
                                Ok(format_match_header(
                                    idx,
                                    doc.m.room_id,
                                    &doc.m.players,
                                    outcome,
                                    ts,
                                    kib,
                                    txt,
                                ))
                            }
                            Err(err) => Err(err),
                        }
                    };
                    (idx, key, ts, obj.size, res)
                }
            })
            .buffer_unordered(if show_decks { 2 } else { 6 })
            .collect()
            .await;

    let mut any_ok = false;
    let mut first_err: Option<DomainError> = None;
    let mut indexed_rows = Vec::with_capacity(results.len());
    for (idx, key, ts, size, res) in results {
        match res {
            Ok(row) => {
                any_ok = true;
                indexed_rows.push((idx, row));
            }
            Err(err) => {
                tracing::warn!(key = %key, error = %err, "failed to load match log row");
                if first_err.is_none() {
                    first_err = Some(err);
                }
                let base = key.rsplit('/').next().unwrap_or(&key);
                #[allow(clippy::cast_precision_loss, reason = "KiB size display formatting")]
                let kib = (size as f64) / 1024.0;
                indexed_rows.push((
                    idx,
                    format!(
                        "{}. {base} ⚠️\n⏱️ {} ({kib:.2} KiB)",
                        idx + 1,
                        format_shanghai_datetime(ts),
                    ),
                ));
            }
        }
    }
    if !any_ok && let Some(err) = first_err {
        return Err(err);
    }
    indexed_rows.sort_by_key(|(idx, _)| *idx);
    let count = indexed_rows.len();
    let mut body = indexed_rows
        .into_iter()
        .map(|(_, s)| s)
        .collect::<Vec<_>>()
        .join("\n\n");
    if !ctx.surface().supports_buttons() || count > 10 {
        body.push_str(txt.footer);
    }
    let btn_items: Vec<ActionButton> = (1..=count.min(10))
        .map(|i| ActionButton {
            label: format!("📥 #{i}"),
            data: format!("log:{i}"),
        })
        .collect();
    ctx.reply_buttons(body, rb_core::ui::pack_button_rows(btn_items, 5))
}

pub(crate) async fn run_log_item(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let (raw_idx, tail) = ctx.split_arg();
    if !tail.trim().is_empty() || (!raw_idx.is_empty() && raw_idx.parse::<usize>().is_err()) {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&TEXT);
    if !ctx.rt.logs_s3.configured() {
        return Err(DomainError::unavailable(txt.not_configured));
    }
    let Ok(idx) = raw_idx.parse::<usize>() else {
        return Err(ctx.usage(txt.log_syntax, "/x log 1"));
    };
    ctx.require_admin_if_configured()?;

    let (scope, now) = (ctx.group_scope(), ctx.now_unix);
    let Some(keys) = ctx
        .db()
        .read(move |db| {
            db.namespace::<Vec<String>>("logs")
                .get(&scope, "latest", now)
        })
        .await?
    else {
        return Err(ctx.not_found(txt.no_cache, &[]));
    };
    if idx == 0 || idx > keys.len() {
        return Err(DomainError::not_found(ctx.render_fmt(
            txt.index_out_of_range,
            &[("idx", &idx), ("max", &keys.len())],
        )));
    }
    ctx.reply(
        ctx.rt
            .logs_s3
            .presign_get(&keys[idx - 1], Duration::from_hours(1))?,
    )
}

#[cfg(test)]
mod tests {
    use rb_core::Request;
    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;

    use super::*;
    use crate::dispatch_message;

    #[tokio::test]
    async fn logs_when_validation_and_dto_decoding() {
        let rt = crate::context::test_rt();
        let log_math = parse(Request {
            msg: "log 2 of 8".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            dispatch_message(
                &rt,
                &log_math,
                &rb_store::UserPref::default(),
                &log_math.msg,
                Locale::En,
                rt.started_at
            )
            .await
            .unwrap(),
            SkillOutcome::Pass
        );

        let inv = parse(Request {
            msg: "#WHEN logs prod".to_string(),
            ..Default::default()
        })
        .unwrap();
        let ctx = SkillContext::for_test(&rt, &inv, "logs", "prod", Locale::En, 1_700_000_000);
        let err = parse_logs_when(ctx, ctx.text(&TEXT)).unwrap_err();
        assert_eq!(err.kind(), rb_core::ErrorKind::InvalidInput);
        assert_eq!(err.render(Locale::En), TEXT.en.when_empty);

        let doc: MatchLogDoc = serde_json::from_str(
            r#"{"m":{"roomId":7,"players":[{"name":null},{"name":"Alice"}]}}"#,
        )
        .unwrap();
        assert_eq!(
            (
                doc.m.room_id,
                doc.m.players.len(),
                doc.m.players[0].name.as_str(),
                doc.m.players[1].name.as_str()
            ),
            (7, 2, "", "Alice")
        );
        let null_doc: MatchLogDoc =
            serde_json::from_str(r#"{"m":{"roomId":null,"players":null}}"#).unwrap();
        assert_eq!((null_doc.m.room_id, null_doc.m.players.len()), (0, 0));

        let with_state: MatchLogDocWithState = serde_json::from_str(
            r#"{
                "m": {"roomId": 99, "players": [{"who": 1, "name": "Bob"}, {"who": 0, "name": "Alice"}]},
                "store": [
                    {"players": [{"$": 1}, {"$": 2}]},
                    {"who": 0, "characters": [{"definition": {"id": 1101}}], "initialPile": [{"id": 300001}]},
                    {"who": 1, "characters": [{"definition": {"id": 1203}}], "initialPile": [{"id": 300002}]}
                ],
                "log": [{"s": {"$": 0}}, {"s": {"ignored": true}, "extra": [1, 2, 3]}]
            }"#,
        )
        .unwrap();
        let extracted = crate::gaming::tcg_deck::extract_log_decks(
            &with_state.store,
            with_state.log_bounds.0.as_ref().unwrap(),
        );
        let find_by_who = |who: Option<u64>| {
            who.and_then(|w| extracted.iter().find(|(ew, _)| *ew == Some(w)))
                .map(|(_, d)| d)
                .unwrap()
        };
        assert_eq!(with_state.m.players[0].name, "Bob");
        assert_eq!(
            find_by_who(with_state.m.players[0].who).characters,
            vec![1203]
        );
        assert_eq!(
            find_by_who(with_state.m.players[0].who).cards,
            vec![300_002]
        );
        assert_eq!(with_state.m.players[1].name, "Alice");
        assert_eq!(
            find_by_who(with_state.m.players[1].who).characters,
            vec![1101]
        );
        assert_eq!(
            find_by_who(with_state.m.players[1].who).cards,
            vec![300_001]
        );
    }

    #[test]
    fn logs_outcome_decoding_and_header_formatting() {
        // 1. Lightweight streaming path: winner=0 with reordered players marks Alice (who=0), not Bob.
        let win0_doc: MatchLogDoc = serde_json::from_str(
            r#"{
                "m": {"roomId": 42, "players": [{"who": 1, "name": "Bob"}, {"who": 0, "name": "Alice"}]},
                "store": [
                    [{"x": 1}, null],
                    {"phase": "action", "winner": null},
                    {"phase": "gameEnd", "winner": 0}
                ],
                "log": [{"s": {"$": 1}}, {"s": {"$": 2}}]
            }"#,
        )
        .unwrap();
        let outcome =
            resolve_summary_outcome(win0_doc.m.winner, &win0_doc.store, win0_doc.last_state);
        assert_eq!(outcome, MatchOutcome::Winner(0));
        let hdr_zh = format_match_header(
            0,
            win0_doc.m.room_id,
            &win0_doc.m.players,
            outcome,
            1_700_000_000,
            12.34,
            TEXT.get(Locale::Zh),
        );
        assert!(hdr_zh.starts_with("1. 42 👉 Bob 🆚 🏆 Alice\n"), "{hdr_zh}");

        // 2. Draw (phase=gameEnd, winner=null) in both locales.
        let draw_doc: MatchLogDoc = serde_json::from_str(
            r#"{
                "m": {"roomId": 7, "players": [{"who": 0, "name": "Alice"}, {"who": 1, "name": "Bob"}]},
                "store": [{"phase": "gameEnd", "winner": null}],
                "log": [{"s": {"$": 0}}]
            }"#,
        )
        .unwrap();
        let draw_outcome =
            resolve_summary_outcome(draw_doc.m.winner, &draw_doc.store, draw_doc.last_state);
        assert_eq!(draw_outcome, MatchOutcome::Draw);
        assert!(
            format_match_header(
                0,
                draw_doc.m.room_id,
                &draw_doc.m.players,
                draw_outcome,
                1_700_000_000,
                1.0,
                TEXT.get(Locale::Zh),
            )
            .starts_with("1. 7 👉 Alice 🆚 Bob · 🤝 平局\n")
        );
        assert!(
            format_match_header(
                0,
                draw_doc.m.room_id,
                &draw_doc.m.players,
                draw_outcome,
                1_700_000_000,
                1.0,
                TEXT.get(Locale::En),
            )
            .starts_with("1. 7 👉 Alice 🆚 Bob · 🤝 Draw\n")
        );

        // 3. Unfinished (phase=action, winner=null) in both locales + mixed store types.
        let unf_doc: MatchLogDoc = serde_json::from_str(
            r#"{
                "m": {"roomId": 8, "players": [{"who": 0, "name": "Alice"}, {"who": 1, "name": "Bob"}]},
                "store": [null, 123, "str", true, [1, {"nested": true}], {"phase": "action", "winner": null}],
                "log": [{"s": {"$": 5}}]
            }"#,
        )
        .unwrap();
        let unf_outcome =
            resolve_summary_outcome(unf_doc.m.winner, &unf_doc.store, unf_doc.last_state);
        assert_eq!(unf_outcome, MatchOutcome::Unfinished);
        assert!(
            format_match_header(
                0,
                unf_doc.m.room_id,
                &unf_doc.m.players,
                unf_outcome,
                1_700_000_000,
                2.5,
                TEXT.get(Locale::Zh),
            )
            .starts_with("1. 8 👉 Alice 🆚 Bob · ⏸️ 未完赛\n")
        );
        assert!(
            format_match_header(
                0,
                unf_doc.m.room_id,
                &unf_doc.m.players,
                unf_outcome,
                1_700_000_000,
                2.5,
                TEXT.get(Locale::En),
            )
            .starts_with("1. 8 👉 Alice 🆚 Bob · ⏸️ Unfinished\n")
        );

        // 4. Single-entry log on MatchLogDocWithState (#deck path) falls back to first_state.
        let single_entry: MatchLogDocWithState = serde_json::from_str(
            r#"{
                "m": {"roomId": 9, "players": [{"who": 0, "name": "Alice"}, {"who": 1, "name": "Bob"}]},
                "store": [{"phase": "gameEnd", "winner": 1, "players": []}],
                "log": [{"s": {"$": 0}}]
            }"#,
        )
        .unwrap();
        assert!(single_entry.log_bounds.1.is_none());
        let single_outcome = resolve_value_outcome(
            single_entry.m.winner,
            &single_entry.store,
            single_entry.log_bounds.0.as_ref(),
            single_entry.log_bounds.1,
        );
        assert_eq!(single_outcome, MatchOutcome::Winner(1));
        assert!(
            format_match_header(
                0,
                single_entry.m.room_id,
                &single_entry.m.players,
                single_outcome,
                1_700_000_000,
                3.0,
                TEXT.get(Locale::En),
            )
            .starts_with("1. 9 👉 Alice 🆚 🏆 Bob\n")
        );

        // 5. Missing/empty log yields Unknown without extra suffix.
        let empty_doc: MatchLogDoc = serde_json::from_str(
            r#"{"m": {"roomId": 10, "players": [{"name": "Alice"}, {"name": "Bob"}]}}"#,
        )
        .unwrap();
        let empty_outcome =
            resolve_summary_outcome(empty_doc.m.winner, &empty_doc.store, empty_doc.last_state);
        assert_eq!(empty_outcome, MatchOutcome::Unknown);
        assert!(
            format_match_header(
                0,
                empty_doc.m.room_id,
                &empty_doc.m.players,
                empty_outcome,
                1_700_000_000,
                0.5,
                TEXT.get(Locale::Zh),
            )
            .starts_with("1. 10 👉 Alice 🆚 Bob\n")
        );

        // 6. Optional metadata winner fallback takes precedence when present.
        let meta_doc: MatchLogDoc = serde_json::from_str(
            r#"{"m": {"roomId": 11, "winner": 0, "players": [{"name": "Alice"}, {"name": "Bob"}]}}"#,
        )
        .unwrap();
        let meta_outcome =
            resolve_summary_outcome(meta_doc.m.winner, &meta_doc.store, meta_doc.last_state);
        assert_eq!(meta_outcome, MatchOutcome::Winner(0));
        assert!(
            format_match_header(
                0,
                meta_doc.m.room_id,
                &meta_doc.m.players,
                meta_outcome,
                1_700_000_000,
                0.5,
                TEXT.get(Locale::En),
            )
            .starts_with("1. 11 👉 🏆 Alice 🆚 Bob\n")
        );

        // 7. Partial who metadata must not fall back to array index for a player lacking who.
        let partial_who = vec![
            MatchLogPlayer {
                who: Some(1),
                name: "Bob".to_string(),
            },
            MatchLogPlayer {
                who: None,
                name: "Unknown".to_string(),
            },
        ];
        assert!(
            format_match_header(
                0,
                12,
                &partial_who,
                MatchOutcome::Winner(1),
                1_700_000_000,
                0.5,
                TEXT.get(Locale::En),
            )
            .starts_with("1. 12 👉 🏆 Bob 🆚 Unknown\n")
        );

        // 8. Multi-entry #deck path reads last_state without needing serde_json::Value for tail entries.
        let multi_deck: MatchLogDocWithState = serde_json::from_str(
            r#"{
                "m": {"roomId": 13, "players": [{"who": 0, "name": "Alice"}, {"who": 1, "name": "Bob"}]},
                "store": [
                    {"phase": "initHands", "winner": null},
                    {"phase": "gameEnd", "winner": 0}
                ],
                "log": [{"s": {"$": 0}}, {"s": {"$": 1}}]
            }"#,
        )
        .unwrap();
        assert_eq!(
            resolve_value_outcome(
                multi_deck.m.winner,
                &multi_deck.store,
                multi_deck.log_bounds.0.as_ref(),
                multi_deck.log_bounds.1,
            ),
            MatchOutcome::Winner(0)
        );
    }
}
