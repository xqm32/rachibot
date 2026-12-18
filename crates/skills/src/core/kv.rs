//! Persistent alias/prompt/config KV skills (`set`, `get`, `ls`, `del`) and re-exported `history`.

use rb_core::media::{collapse_whitespace, split_first_word, truncate_chars};
use rb_core::{Result, locale_text};
use rb_store::{EntryKind, parse_logical_key};

pub(crate) use super::history::run_history;
use crate::{SkillContext, SkillOutcome};

const ENGLISH_STOPWORDS: &[&str] = &[
    "a", "an", "the", "me", "my", "you", "your", "our", "it", "this", "that", "these", "those",
    "is", "are", "was", "were", "be", "to", "of", "for", "in", "on", "at", "up", "out", "off",
    "back", "down", "into", "from", "with", "about", "aside", "some", "more", "all", "rid",
    "ready", "started",
];

pub(super) const REDACTED_VALUE: &str = "[REDACTED]";

pub(super) fn is_english_stopword(word: &str) -> bool {
    ENGLISH_STOPWORDS
        .iter()
        .any(|sw| word.eq_ignore_ascii_case(sw))
}

pub(super) fn parse_non_empty_key(raw: &str) -> Option<(EntryKind, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (kind, normalized_name) = parse_logical_key(trimmed);
    (kind == EntryKind::Alias || !normalized_name.is_empty()).then_some((kind, normalized_name))
}

pub(super) fn format_rev_value(
    kind: EntryKind,
    value: &str,
    preview_chars: Option<usize>,
) -> String {
    if kind == EntryKind::Cfg {
        return REDACTED_VALUE.to_string();
    }
    if let Some(max) = preview_chars {
        truncate_chars(&collapse_whitespace(value), max).to_string()
    } else {
        value.to_string()
    }
}

locale_text!(pub(super) TEXT (KvText) => {
    set_usage: {
        zh: "/x set <键名> <内容>（或回复消息发 /x set <键名>）",
        en: "/x set <key> <value> (or reply to a message with /x set <key>)",
    },
    get_usage: {
        zh: "/x get <键名>（或回复键名）",
        en: "/x get <key> (or reply to a key)",
    },
    key_not_found: { zh: "未找到键 {key}", en: "Key {key} not found" },
    del_usage: {
        zh: "/x del <键名>（或回复键名）",
        en: "/x del <key> (or reply to a key)",
    },
    del_done: { zh: "🗑️ 已删除 {key}", en: "🗑️ Deleted {key}" },
    ls_overview: {
        zh: "📦 已保存配置概览\n• /别名：{aliases} 条\n• #预设标签：{prompts} 条\n• $配置项：{cfgs} 条（值已脱敏）\n• 普通键值：{kvs} 条\n\n查看明细：/x ls / · /x ls # · /x ls $ · /x ls kv · 支持前缀 /x ls /g",
        en: "📦 Stored entries overview\n• /aliases: {aliases}\n• #prompts: {prompts}\n• $configs: {cfgs} (values redacted)\n• kv items: {kvs}\n\nInspect: /x ls / · /x ls # · /x ls $ · /x ls kv · prefix /x ls /g",
    },
    ls_empty: { zh: "📭 未找到匹配的配置项", en: "📭 No matching entries found" },
    ls_truncated_footer: {
        zh: "… 仅显示前 {shown} / 共 {total} 条，可加前缀筛选或带 #all 查看全部",
        en: "… Showing {shown} of {total}; filter by prefix or add #all to view all",
    },
});

pub(crate) async fn run_set(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let (key, val_rest) = ctx.split_arg();
    if !key.is_empty() && !key.starts_with(['/', '#', '$']) && is_english_stopword(key) {
        return Ok(SkillOutcome::Pass);
    }
    let value = if val_rest.trim().is_empty() {
        ctx.inv.ref_text.trim()
    } else {
        val_rest.trim()
    };
    if key.is_empty() || value.is_empty() {
        return Err(ctx.usage(ctx.text(&TEXT).set_usage, "/x set /g gemini/gemini-2.5-pro"));
    }
    let Some((kind, normalized_name)) = parse_non_empty_key(key) else {
        return Err(ctx.usage(ctx.text(&TEXT).set_usage, "/x set /g gemini/gemini-2.5-pro"));
    };
    ctx.require_admin_if_configured()?;

    let val_owned = value.to_string();
    let actor = ctx.sender_label().to_string();
    let now = ctx.now_unix;
    ctx.db()
        .write(move |db| {
            db.entries()
                .set(kind, &normalized_name, &val_owned, &actor, now)
        })
        .await?;
    let display = if kind == EntryKind::Cfg {
        REDACTED_VALUE
    } else {
        value
    };
    ctx.reply(format!("{key}: {display}"))
}

pub(crate) async fn run_get(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    let (first, tail) = ctx.split_arg();
    if !first.is_empty()
        && !first.starts_with(['/', '#', '$'])
        && (!tail.trim().is_empty() || is_english_stopword(first))
    {
        return Ok(SkillOutcome::Pass);
    }
    let key = if first.is_empty() {
        ctx.inv.ref_text.trim()
    } else {
        first
    };
    let Some((kind, normalized_name)) = parse_non_empty_key(key) else {
        return Err(ctx.usage(txt.get_usage, "/x get /g"));
    };
    let val = ctx
        .db()
        .read(move |db| db.entries().get(kind, &normalized_name))
        .await?
        .ok_or_else(|| ctx.not_found(txt.key_not_found, &[("key", key)]))?;
    ctx.reply(format_rev_value(kind, &val, None))
}

pub(crate) async fn run_del(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    let (first, tail) = ctx.split_arg();
    if !first.is_empty()
        && !first.starts_with(['/', '#', '$'])
        && (!tail.trim().is_empty() || is_english_stopword(first))
    {
        return Ok(SkillOutcome::Pass);
    }
    let key = if first.is_empty() {
        ctx.inv.ref_text.trim()
    } else {
        first
    };
    let Some((kind, normalized_name)) = parse_non_empty_key(key) else {
        return Err(ctx.usage(txt.del_usage, "/x del /test"));
    };
    ctx.require_admin_if_configured()?;

    let deleted = ctx
        .db()
        .write(move |db| db.entries().delete(kind, &normalized_name))
        .await?;
    if deleted {
        ctx.reply(ctx.render(txt.del_done, &[("key", key)]))
    } else {
        Err(ctx.not_found(txt.key_not_found, &[("key", key)]))
    }
}

pub(crate) async fn run_ls(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    const LIST_LIMIT: usize = 50;
    let txt = ctx.text(&TEXT);
    let trimmed = ctx.arg().trim();

    if trimmed.is_empty() {
        let counts = ctx.db().read(|db| db.entries().count_by_kind()).await?;
        if ctx.has_tag("raw") {
            return ctx.reply_json(serde_json::json!({
                "alias": counts.alias,
                "prompt": counts.prompt,
                "cfg": counts.cfg,
                "kv": counts.kv,
            }));
        }
        return ctx.reply(ctx.render_fmt(
            txt.ls_overview,
            &[
                ("aliases", &counts.alias),
                ("prompts", &counts.prompt),
                ("cfgs", &counts.cfg),
                ("kvs", &counts.kv),
            ],
        ));
    }

    let (kind, prefix) = if let Some(rest) = trimmed.strip_prefix('/') {
        (EntryKind::Alias, rest.trim_start_matches('/'))
    } else if let Some(rest) = trimmed.strip_prefix('#') {
        (EntryKind::Prompt, rest)
    } else if let Some(rest) = trimmed.strip_prefix('$') {
        (EntryKind::Cfg, rest)
    } else if trimmed.eq_ignore_ascii_case("kv") {
        (EntryKind::Kv, "")
    } else {
        let (head, tail) = split_first_word(trimmed);
        if head.eq_ignore_ascii_case("kv") {
            (EntryKind::Kv, tail.trim())
        } else {
            (EntryKind::Kv, trimmed)
        }
    };

    let show_all = ctx.has_tag("all");
    let fetch_limit = if show_all { usize::MAX } else { LIST_LIMIT };
    let prefix_owned = prefix.to_string();
    let (total, rows) = ctx
        .db()
        .read(move |db| {
            let entries = db.entries();
            Ok((
                entries.count_prefix(kind, &prefix_owned)?,
                entries.list(kind, &prefix_owned, fetch_limit)?,
            ))
        })
        .await?;

    if ctx.has_tag("raw") {
        let payload = if kind == EntryKind::Cfg {
            let names: Vec<String> = rows.into_iter().map(|r| r.name).collect();
            serde_json::json!({ "kind": "cfg", "redacted": true, "keys": names })
        } else {
            serde_json::json!(
                rows.into_iter()
                    .map(|r| serde_json::json!({ "name": r.name, "value": r.value }))
                    .collect::<Vec<_>>()
            )
        };
        return ctx.reply_json(payload);
    }

    if rows.is_empty() {
        return ctx.reply(txt.ls_empty);
    }

    let shown = rows.len();
    let mut lines: Vec<String> = rows
        .into_iter()
        .map(|row| match kind {
            EntryKind::Alias => format!("/{} → {}", row.name, row.value),
            EntryKind::Prompt => {
                format!(
                    "#{} — {}",
                    row.name,
                    truncate_chars(&collapse_whitespace(&row.value), 60)
                )
            }
            EntryKind::Cfg => format!("${} = {REDACTED_VALUE}", row.name),
            EntryKind::Kv => {
                format!(
                    "{}: {}",
                    row.name,
                    truncate_chars(&collapse_whitespace(&row.value), 80)
                )
            }
        })
        .collect();
    if !show_all && total > shown {
        lines.push(String::new());
        lines.push(ctx.render_fmt(
            txt.ls_truncated_footer,
            &[("shown", &shown), ("total", &total)],
        ));
    }
    ctx.reply(lines.join("\n"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(super) mod tests {
    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;
    use rb_core::{Reply, Request};
    use rb_infra::Runtime;

    use crate::{SkillOutcome, dispatch_message};

    pub(in crate::core) async fn run_cmd(
        rt: &Runtime,
        msg: &str,
        loc: Locale,
    ) -> rb_core::Result<SkillOutcome> {
        let inv = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: msg.to_string(),
            ..Default::default()
        })
        .unwrap();
        dispatch_message(
            rt,
            &inv,
            &rb_store::UserPref::default(),
            &inv.msg,
            loc,
            1_700_000_000,
        )
        .await
    }

    #[tokio::test]
    async fn set_get_del_ls_and_redaction_work() {
        let rt = crate::context::test_rt();
        assert_eq!(
            run_cmd(&rt, "set /fast gemini/gemini-2.5-flash", Locale::Zh)
                .await
                .unwrap(),
            SkillOutcome::Reply(Reply::text("/fast: gemini/gemini-2.5-flash"))
        );
        assert_eq!(
            run_cmd(&rt, "get /fast", Locale::En).await.unwrap(),
            SkillOutcome::Reply(Reply::text("gemini/gemini-2.5-flash"))
        );
        assert_eq!(
            run_cmd(&rt, "del /fast", Locale::En).await.unwrap(),
            SkillOutcome::Reply(Reply::text("🗑️ Deleted /fast"))
        );
        assert!(
            run_cmd(&rt, "get /fast", Locale::En)
                .await
                .unwrap_err()
                .user_message()
                .contains("not found")
        );

        for pass in [
            "set up a deployment checklist",
            "get me a quick summary",
            "del that old draft",
            "get weather in Tokyo",
            "del old cache files",
        ] {
            assert_eq!(
                run_cmd(&rt, pass, Locale::En).await.unwrap(),
                SkillOutcome::Pass
            );
        }
        for bad in ["set # foo", "set $ bar", "get #", "get $", "del #"] {
            assert!(run_cmd(&rt, bad, Locale::En).await.is_err());
        }
        assert!(
            matches!(run_cmd(&rt, "set / gemini/gemini-2.5-flash", Locale::En).await.unwrap(), SkillOutcome::Reply(Reply::Text { text, .. }) if text.starts_with("/: "))
        );
        run_cmd(&rt, "set #concise Answer in 3 bullets", Locale::En)
            .await
            .unwrap();
        run_cmd(&rt, "set $api_secret super-secret-value", Locale::En)
            .await
            .unwrap();
        assert!(
            matches!(run_cmd(&rt, "get $api_secret", Locale::En).await.unwrap(), SkillOutcome::Reply(Reply::Text { text, .. }) if text == "[REDACTED]")
        );
        assert!(
            matches!(run_cmd(&rt, "ls", Locale::Zh).await.unwrap(), SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("/别名：1") && text.contains("#预设标签：1") && text.contains("$配置项：1"))
        );
        assert!(
            matches!(run_cmd(&rt, "ls $", Locale::En).await.unwrap(), SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("[REDACTED]") && !text.contains("super-secret-value"))
        );
        assert!(
            matches!(run_cmd(&rt, "#raw ls $", Locale::En).await.unwrap(), SkillOutcome::Reply(Reply::Json(val)) if val["redacted"] == true && val["keys"][0] == "api_secret")
        );
        assert!(
            matches!(run_cmd(&rt, "ls $$", Locale::En).await.unwrap(), SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("No matching"))
        );
    }

    #[tokio::test]
    async fn ls_counts_past_200_and_truncation_footer_work() {
        let rt = crate::context::test_rt();
        for i in 0..205 {
            run_cmd(
                &rt,
                &format!("set /a{i:03} gemini/gemini-2.5-flash"),
                Locale::En,
            )
            .await
            .unwrap();
        }
        assert!(
            matches!(run_cmd(&rt, "ls", Locale::En).await.unwrap(), SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("/aliases: 205"))
        );
        assert!(
            matches!(run_cmd(&rt, "ls /", Locale::En).await.unwrap(), SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("Showing 50 of 205") && text.contains("#all"))
        );
        assert!(
            matches!(run_cmd(&rt, "#all ls /", Locale::En).await.unwrap(), SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("/a204") && !text.contains("Showing 50"))
        );
    }
}
