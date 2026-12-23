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

fn deserialize_first_log_state<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct FirstLogVisitor;

    impl<'de> serde::de::Visitor<'de> for FirstLogVisitor {
        type Value = Option<serde_json::Value>;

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
            let first = seq.next_element::<Option<MatchLogEntryRef>>()?.flatten();
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(first.map(|entry| entry.s))
        }
    }

    deserializer.deserialize_any(FirstLogVisitor)
}

json_struct! { struct MatchLogDoc { m: MatchLogMeta } }
#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct MatchLogDocWithState {
    m: MatchLogMeta,
    store: Vec<serde_json::Value>,
    #[serde(rename = "log", deserialize_with = "deserialize_first_log_state")]
    first_state: Option<serde_json::Value>,
}
json_struct! { struct MatchLogEntryRef { s: serde_json::Value } }
json_struct! { #[serde(rename_all = "camelCase")] struct MatchLogMeta { room_id: i64, players: Vec<MatchLogPlayer> } }
json_struct! { struct MatchLogPlayer { who: Option<u64>, name: String } }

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
                                let names: Vec<&str> =
                                    doc.m.players.iter().map(|p| p.name.as_str()).collect();
                                let extracted = doc.first_state.as_ref().map_or_default(|s| {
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
                                let mut lines = vec![format!(
                                    "{}. {} 👉 {}\n⏱️ {} ({kib:.2} KiB)",
                                    idx + 1,
                                    doc.m.room_id,
                                    names.join(" 🆚 "),
                                    format_shanghai_datetime(ts),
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
                                let names: Vec<&str> =
                                    doc.m.players.iter().map(|p| p.name.as_str()).collect();
                                Ok(format!(
                                    "{}. {} 👉 {}\n⏱️ {} ({kib:.2} KiB)",
                                    idx + 1,
                                    doc.m.room_id,
                                    names.join(" 🆚 "),
                                    format_shanghai_datetime(ts),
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
            with_state.first_state.as_ref().unwrap(),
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
}
