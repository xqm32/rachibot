//! Group quote bank (`quote`) persisted in `rb-store` `plugin_kv` (`ns = "quote"`).

use rb_core::i18n::LocaleTable;
use rb_core::media::{collapse_whitespace, random_usize, truncate_chars};
use rb_core::time::{format_shanghai_date, format_utc_iso8601, parse_flexible_utc_secs};
use rb_core::ui::DIVIDER;
use rb_core::{DomainError, Result};
use serde::{Deserialize, Serialize};

use crate::skills::{SkillContext, SkillOutcome};

struct QuoteText {
    add_syntax: &'static str,
    add_example: &'static str,
    saved: &'static str,
    rm_syntax: &'static str,
    not_found: &'static str,
    deleted: &'static str,
    empty: &'static str,
    no_match: &'static str,
}

static QUOTE_TEXT: LocaleTable<QuoteText> = LocaleTable {
    zh: &QuoteText {
        add_syntax: "/x quote add <语录文本>（或回复一条消息发 /x quote add）",
        add_example: "/x quote add 先跑通测试再重构",
        saved: "💬 已收录语录 #{id}：{preview}",
        rm_syntax: "/x quote rm <语录编号>",
        not_found: "未找到语录 #{id}",
        deleted: "🗑️ 已删除语录 #{id}",
        empty: "暂无语录，回复消息发送 /x quote 即可收录",
        no_match: "未找到包含该关键词的语录：{kw}",
    },
    en: &QuoteText {
        add_syntax: "/x quote add <text> (or reply to a message with /x quote add)",
        add_example: "/x quote add Ship early",
        saved: "💬 Saved quote #{id}: {preview}",
        rm_syntax: "/x quote rm <quote id>",
        not_found: "Quote not found: #{id}",
        deleted: "🗑️ Deleted quote #{id}",
        empty: "No quotes saved yet; reply to a message with /x quote to save one",
        no_match: "No quotes matching: {kw}",
    },
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct GroupQuote {
    id: i64,
    text: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    author: String,
    #[serde(rename = "addedBy", skip_serializing_if = "String::is_empty")]
    added_by: String,
    #[serde(rename = "addedAt", skip_serializing_if = "String::is_empty")]
    added_at: String,
}

async fn load_group_quotes(ctx: SkillContext<'_>, scope: &str) -> Result<Vec<GroupQuote>> {
    let scope_owned = scope.to_string();
    let now = ctx.now_unix;
    let entries = ctx
        .db()
        .read(move |db| {
            db.namespace::<GroupQuote>("quote")
                .raw()
                .list_scope(&scope_owned, now)
        })
        .await?;
    let mut quotes = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.key == "_seq" {
            continue;
        }
        let Ok(mut q) = serde_json::from_str::<GroupQuote>(&entry.value) else {
            continue;
        };
        if q.text.trim().is_empty() {
            continue;
        }
        if q.id == 0
            && let Ok(parsed) = entry.key.trim().parse::<i64>()
        {
            q.id = parsed;
        }
        quotes.push(q);
    }
    quotes.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.added_at.cmp(&b.added_at)));
    Ok(quotes)
}

fn format_single_quote(q: &GroupQuote) -> String {
    let who = if q.author.is_empty() {
        q.added_by.trim()
    } else {
        q.author.trim()
    };
    let date = parse_flexible_utc_secs(&q.added_at).map_or_else(
        || truncate_chars(&q.added_at, 10).to_string(),
        format_shanghai_date,
    );
    let prefix = if q.id > 0 {
        format!("#{} 💬 ", q.id)
    } else {
        "💬 ".to_string()
    };
    let show_who = !who.is_empty() && !who.bytes().all(|b| b.is_ascii_digit());
    if show_who {
        format!("{prefix}「{}」\n✍️ {who} · {date}", q.text)
    } else {
        format!("{prefix}「{}」\n📅 {date}", q.text)
    }
}

const MAX_QUOTE_CHARS: usize = 1000;

async fn save_quote(
    ctx: SkillContext<'_>,
    txt: &QuoteText,
    scope: &str,
    quote_text: &str,
    from_reply: bool,
) -> Result<SkillOutcome> {
    let cleaned = truncate_chars(quote_text.trim(), MAX_QUOTE_CHARS);
    let single_line = collapse_whitespace(cleaned);
    let preview = truncate_chars(&single_line, 80).to_string();
    let scope_owned = scope.to_string();
    let now = ctx.now_unix;
    let q_text = cleaned.to_string();
    let author = if from_reply {
        ctx.inv.ref_author.trim().to_string()
    } else {
        String::new()
    };
    let added_by = ctx.sender_label().to_string();
    let seq = ctx
        .db()
        .write(move |db| {
            let ns = db.namespace::<GroupQuote>("quote");
            let seq = ns
                .raw()
                .update_raw(&scope_owned, "_seq", now, None, |cur| {
                    let next = cur
                        .and_then(|s| s.trim().parse::<i64>().ok())
                        .unwrap_or(0)
                        .saturating_add(1);
                    Ok((Some(Some(next.to_string())), next))
                })?;
            let q = GroupQuote {
                id: seq,
                text: q_text,
                author,
                added_by,
                added_at: format_utc_iso8601(now),
            };
            ns.set(&scope_owned, &format!("{seq:06}"), &q, now)?;
            Ok(seq)
        })
        .await?;

    let id_s = seq.to_string();
    ctx.reply(ctx.render(txt.saved, &[("id", &id_s), ("preview", &preview)]))
}

pub(crate) async fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&QUOTE_TEXT);
    let scope = ctx.group_scope();
    let (sub, tail) = ctx.split_arg();
    let sub_lower = sub.to_ascii_lowercase();

    if ctx.arg().trim().is_empty() && !ctx.inv.ref_text.trim().is_empty() {
        return save_quote(ctx, txt, &scope, ctx.inv.ref_text.trim(), true).await;
    }

    match sub_lower.as_str() {
        "add" => {
            let from_reply = tail.trim().is_empty();
            let quote_text = if from_reply {
                ctx.inv.ref_text.trim()
            } else {
                tail.trim()
            };
            if quote_text.is_empty() {
                return Err(ctx.usage(txt.add_syntax, txt.add_example));
            }
            return save_quote(ctx, txt, &scope, quote_text, from_reply).await;
        }
        "rm" | "del" | "remove" => {
            let id_str = tail.trim().trim_start_matches('#');
            let Ok(id) = id_str.parse::<i64>() else {
                return Err(ctx.usage(txt.rm_syntax, "/x quote rm 3"));
            };
            let scope_owned = scope.clone();
            let deleted = ctx
                .db()
                .write(move |db| {
                    let ns = db.namespace::<GroupQuote>("quote");
                    Ok(ns.delete(&scope_owned, &format!("{id:06}"))?
                        || ns.delete(&scope_owned, &id.to_string())?)
                })
                .await?;
            let id_s = id.to_string();
            if !deleted {
                return Err(ctx.not_found(txt.not_found, &[("id", &id_s)]));
            }
            return ctx.reply(ctx.render(txt.deleted, &[("id", &id_s)]));
        }
        _ => {}
    }

    let is_list = matches!(sub_lower.as_str(), "list" | "ls") && tail.trim().is_empty();
    let is_random =
        matches!(sub_lower.as_str(), "random" | "rand" | "随机") && tail.trim().is_empty();

    if !sub_lower.is_empty() && !is_list && !is_random && ctx.arg().split_whitespace().count() > 2 {
        return Ok(SkillOutcome::Pass);
    }

    let quotes = load_group_quotes(ctx, &scope).await?;
    if quotes.is_empty() {
        return Err(DomainError::not_found(txt.empty));
    }

    if ctx.has_tag("raw") && (ctx.arg().trim().is_empty() || is_list) {
        let raw_json = serde_json::to_value(&quotes)
            .map_err(|e| DomainError::internal(format!("encode quotes json: {e}")))?;
        return ctx.reply_json(raw_json);
    }

    if is_list {
        let start = quotes.len().saturating_sub(10);
        let lines: Vec<String> = quotes[start..]
            .iter()
            .rev()
            .map(format_single_quote)
            .collect();
        let sep = format!("\n{DIVIDER}\n");
        return ctx.reply(lines.join(&sep));
    }

    if is_random || ctx.arg().trim().is_empty() {
        let idx = random_usize(quotes.len());
        return ctx.reply(format_single_quote(&quotes[idx]));
    }

    let kw = ctx.arg().trim();
    let lower_kw = kw.to_ascii_lowercase();
    let matched: Vec<String> = quotes
        .iter()
        .rev()
        .filter(|q| q.text.to_ascii_lowercase().contains(&lower_kw))
        .take(5)
        .map(format_single_quote)
        .collect();
    if matched.is_empty() {
        return Err(ctx.not_found(txt.no_match, &[("kw", kw)]));
    }
    let sep = format!("\n{DIVIDER}\n");
    ctx.reply(matched.join(&sep))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rb_core::Request;
    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;

    use super::*;
    use crate::skills::dispatch_message;
    use crate::testing::test_runtime;

    #[tokio::test]
    async fn saves_more_than_100_quotes_without_pruning() {
        let rt = test_runtime();
        for i in 1..=105 {
            let inv = parse(Request {
                qq: "u1".to_string(),
                group: "g_quotes".to_string(),
                msg: format!("quote add classic #{i}"),
                ..Default::default()
            })
            .unwrap();
            dispatch_message(&rt, &inv, &inv.msg, Locale::En, 1_700_000_000 + i)
                .await
                .unwrap();
        }
        let inv = parse(Request {
            qq: "u1".to_string(),
            group: "g_quotes".to_string(),
            msg: "#raw quote list".to_string(),
            ..Default::default()
        })
        .unwrap();
        let out = dispatch_message(&rt, &inv, &inv.msg, Locale::En, 1_700_000_200)
            .await
            .unwrap();
        match out {
            SkillOutcome::Reply(rb_core::Reply::Json(val)) => {
                let arr = val.as_array().unwrap();
                assert_eq!(arr.len(), 105);
                assert_eq!(arr[0]["id"], 1);
                assert_eq!(arr[104]["id"], 105);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[tokio::test]
    async fn explicit_quote_add_does_not_inherit_reply_author() {
        let rt = test_runtime();
        let explicit = parse(Request {
            qq: "u1".to_string(),
            group: "g_attr".to_string(),
            msg: "quote add custom wisdom".to_string(),
            ref_text: "original reply".to_string(),
            ref_author: "Alice".to_string(),
            ..Default::default()
        })
        .unwrap();
        dispatch_message(&rt, &explicit, &explicit.msg, Locale::En, 100)
            .await
            .unwrap();

        let from_reply = parse(Request {
            qq: "u1".to_string(),
            group: "g_attr".to_string(),
            msg: "quote add".to_string(),
            ref_text: "quoted wisdom".to_string(),
            ref_author: "Alice".to_string(),
            ..Default::default()
        })
        .unwrap();
        dispatch_message(&rt, &from_reply, &from_reply.msg, Locale::En, 101)
            .await
            .unwrap();

        let list_inv = parse(Request {
            qq: "u1".to_string(),
            group: "g_attr".to_string(),
            msg: "#raw quote list".to_string(),
            ..Default::default()
        })
        .unwrap();
        let out = dispatch_message(&rt, &list_inv, &list_inv.msg, Locale::En, 102)
            .await
            .unwrap();
        match out {
            SkillOutcome::Reply(rb_core::Reply::Json(val)) => {
                let arr = val.as_array().unwrap();
                assert_eq!(arr.len(), 2);
                assert_eq!(arr[0]["text"], "custom wisdom");
                assert_eq!(arr[0]["author"], serde_json::Value::Null);
                assert_eq!(arr[1]["text"], "quoted wisdom");
                assert_eq!(arr[1]["author"], "Alice");
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[tokio::test]
    async fn quote_prose_starting_with_list_or_random_does_not_misfire() {
        let rt = test_runtime();
        for txt_item in ["unrelated alpha", "random rust tip"] {
            let save_inv = parse(Request {
                qq: "u1".to_string(),
                group: "g_sub_edge".to_string(),
                msg: format!("quote add {txt_item}"),
                ..Default::default()
            })
            .unwrap();
            dispatch_message(&rt, &save_inv, &save_inv.msg, Locale::En, 200)
                .await
                .unwrap();
        }

        let prose_inv = parse(Request {
            qq: "u1".to_string(),
            group: "g_sub_edge".to_string(),
            msg: "quote list of famous books".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            dispatch_message(&rt, &prose_inv, &prose_inv.msg, Locale::En, 201)
                .await
                .unwrap(),
            SkillOutcome::Pass
        );

        let search_inv = parse(Request {
            qq: "u1".to_string(),
            group: "g_sub_edge".to_string(),
            msg: "quote random rust".to_string(),
            ..Default::default()
        })
        .unwrap();
        match dispatch_message(&rt, &search_inv, &search_inv.msg, Locale::En, 202)
            .await
            .unwrap()
        {
            SkillOutcome::Reply(rb_core::Reply::Text { text, .. }) => {
                assert!(text.contains("random rust tip"), "got {text:?}");
                assert!(!text.contains("unrelated alpha"), "got {text:?}");
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
}
