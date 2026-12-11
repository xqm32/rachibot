//! Persistent alias/prompt/config KV skills (`set`, `get`, `history`, `del`).

use rb_core::i18n::LocaleTable;
use rb_core::media::{collapse_whitespace, split_first_word, truncate_chars};
use rb_core::time::format_shanghai_datetime;
use rb_core::ui::DIVIDER;
use rb_core::{DomainError, Result};
use rb_store::{EntryKind, parse_logical_key};

use crate::skills::{SkillContext, SkillOutcome};

const ENGLISH_STOPWORDS: &[&str] = &[
    "a", "an", "the", "me", "my", "you", "your", "our", "it", "this", "that", "these", "those",
    "is", "are", "was", "were", "be", "to", "of", "for", "in", "on", "at", "up", "out", "off",
    "back", "down", "into", "from", "with", "about", "aside", "some", "more", "all", "rid",
    "ready", "started",
];

fn is_english_stopword(word: &str) -> bool {
    ENGLISH_STOPWORDS
        .iter()
        .any(|sw| word.eq_ignore_ascii_case(sw))
}

struct KvText {
    set_usage: &'static str,
    get_usage: &'static str,
    key_not_found: &'static str,
    history_usage: &'static str,
    history_not_found: &'static str,
    del_usage: &'static str,
    del_done: &'static str,
    ls_overview: &'static str,
    ls_empty: &'static str,
}

static TEXT: LocaleTable<KvText> = LocaleTable {
    zh: &KvText {
        set_usage: "/x set <键名> <内容>（或回复消息发 /x set <键名>）",
        get_usage: "/x get <键名>（或回复键名）",
        key_not_found: "未找到键 {key}",
        history_usage: "/x get history <键名>（或回复键名）",
        history_not_found: "未找到 {key} 的修改历史",
        del_usage: "/x del <键名>（或回复键名）",
        del_done: "🗑️ 已删除 {key}",
        ls_overview: "📦 已保存配置概览\n• /别名：{aliases} 条\n• #预设标签：{prompts} 条\n• $配置项：{cfgs} 条（值已脱敏）\n• 普通键值：{kvs} 条\n\n查看明细：/x ls / · /x ls # · /x ls $ · /x ls kv · 支持前缀 /x ls /g",
        ls_empty: "📭 未找到匹配的配置项",
    },
    en: &KvText {
        set_usage: "/x set <key> <value> (or reply to a message with /x set <key>)",
        get_usage: "/x get <key> (or reply to a key)",
        key_not_found: "Key {key} not found",
        history_usage: "/x get history <key> (or reply to a key)",
        history_not_found: "No history found for {key}",
        del_usage: "/x del <key> (or reply to a key)",
        del_done: "🗑️ Deleted {key}",
        ls_overview: "📦 Stored entries overview\n• /aliases: {aliases}\n• #prompts: {prompts}\n• $configs: {cfgs} (values redacted)\n• kv items: {kvs}\n\nInspect: /x ls / · /x ls # · /x ls $ · /x ls kv · prefix /x ls /g",
        ls_empty: "📭 No matching entries found",
    },
};

pub(crate) fn run_set(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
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

    let (kind, normalized_name) = parse_logical_key(key);
    ctx.db()
        .entries()
        .set(kind, &normalized_name, value, &ctx.inv.qq, ctx.now_unix)?;
    ctx.reply(format!("{key}: {value}"))
}

pub(crate) fn run_get(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    let (first, tail) = ctx.split_arg();
    if first.eq_ignore_ascii_case("history") {
        return exec_history(ctx, txt, tail);
    }
    if !first.is_empty() && !first.starts_with(['/', '#', '$']) && is_english_stopword(first) {
        return Ok(SkillOutcome::Pass);
    }
    let key = if first.is_empty() {
        ctx.inv.ref_text.trim()
    } else {
        first
    };
    if key.is_empty() {
        return Err(ctx.usage(txt.get_usage, "/x get /g"));
    }
    let (kind, normalized_name) = parse_logical_key(key);
    let Some(val) = ctx.db().entries().get(kind, &normalized_name)? else {
        return Err(ctx.not_found(txt.key_not_found, &[("key", key)]));
    };
    ctx.reply(val)
}

pub(crate) fn run_history(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    exec_history(ctx, ctx.text(&TEXT), ctx.arg())
}

fn exec_history(ctx: SkillContext<'_>, txt: &KvText, raw: &str) -> Result<SkillOutcome> {
    let (first, tail) = split_first_word(raw);
    if !first.is_empty()
        && !first.starts_with(['/', '#', '$'])
        && !tail.trim().is_empty()
        && is_english_stopword(first)
    {
        return Ok(SkillOutcome::Pass);
    }
    let key = if first.is_empty() {
        ctx.inv.ref_text.trim()
    } else {
        first
    };
    if key.is_empty() {
        return Err(ctx.usage(txt.history_usage, "/x get history /g"));
    }
    let (kind, normalized_name) = parse_logical_key(key);
    let revisions = ctx.db().entries().revisions(kind, &normalized_name)?;
    if revisions.is_empty() {
        return Err(ctx.not_found(txt.history_not_found, &[("key", key)]));
    }
    if ctx.has_tag("raw") {
        let json_val = serde_json::to_value(&revisions)
            .map_err(|e| DomainError::internal(format!("encode revisions json: {e}")))?;
        return ctx.reply_json(json_val);
    }
    let mut blocks = Vec::with_capacity(revisions.len());
    for rev in revisions.iter().rev() {
        let ts_fmt = format_shanghai_datetime(rev.updated_at);
        blocks.push(format!("{}\n⏱️ {ts_fmt}\n✍️ {}", rev.value, rev.updated_by));
    }
    let sep = format!("\n{DIVIDER}\n");
    ctx.reply(blocks.join(&sep))
}

pub(crate) fn run_del(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    let (first, _) = ctx.split_arg();
    if !first.is_empty() && !first.starts_with(['/', '#', '$']) && is_english_stopword(first) {
        return Ok(SkillOutcome::Pass);
    }
    let key = if first.is_empty() {
        ctx.inv.ref_text.trim()
    } else {
        first
    };
    if key.is_empty() {
        return Err(ctx.usage(txt.del_usage, "/x del /test"));
    }
    let (kind, normalized_name) = parse_logical_key(key);
    if ctx.db().entries().delete(kind, &normalized_name)? {
        ctx.reply(ctx.render(txt.del_done, &[("key", key)]))
    } else {
        Err(ctx.not_found(txt.key_not_found, &[("key", key)]))
    }
}

pub(crate) fn run_ls(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    const LIST_LIMIT: usize = 50;
    let txt = ctx.text(&TEXT);
    let trimmed = ctx.arg().trim();
    let entries = ctx.db().entries();

    if trimmed.is_empty() {
        let aliases = entries.list(EntryKind::Alias, "", 200)?.len();
        let prompts = entries.list(EntryKind::Prompt, "", 200)?.len();
        let cfgs = entries.list(EntryKind::Cfg, "", 200)?.len();
        let kvs = entries.list(EntryKind::Kv, "", 200)?.len();
        if ctx.has_tag("raw") {
            return ctx.reply_json(serde_json::json!({
                "alias": aliases,
                "prompt": prompts,
                "cfg": cfgs,
                "kv": kvs,
            }));
        }
        let (a_s, p_s, c_s, k_s) = (
            aliases.to_string(),
            prompts.to_string(),
            cfgs.to_string(),
            kvs.to_string(),
        );
        return ctx.reply(ctx.render(
            txt.ls_overview,
            &[
                ("aliases", &a_s),
                ("prompts", &p_s),
                ("cfgs", &c_s),
                ("kvs", &k_s),
            ],
        ));
    }

    let (kind, prefix) = if let Some(rest) = trimmed.strip_prefix('/') {
        (EntryKind::Alias, rest.trim_start_matches('/'))
    } else if let Some(rest) = trimmed.strip_prefix('#') {
        (EntryKind::Prompt, rest)
    } else if let Some(rest) = trimmed.strip_prefix('$') {
        (EntryKind::Cfg, rest.trim_start_matches('$'))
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

    let rows = entries.list(kind, prefix, LIST_LIMIT)?;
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

    let lines: Vec<String> = rows
        .into_iter()
        .map(|row| match kind {
            EntryKind::Alias => format!("/{} → {}", row.name, row.value),
            EntryKind::Prompt => {
                let collapsed = collapse_whitespace(&row.value);
                let preview = truncate_chars(&collapsed, 60);
                format!("#{} — {preview}", row.name)
            }
            EntryKind::Cfg => format!("${} = [REDACTED]", row.name),
            EntryKind::Kv => {
                let collapsed = collapse_whitespace(&row.value);
                let preview = truncate_chars(&collapsed, 80);
                format!("{}: {preview}", row.name)
            }
        })
        .collect();
    ctx.reply(lines.join("\n"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;
    use rb_core::{Reply, Request};

    use super::*;
    use crate::infra::Runtime;
    use crate::skills::dispatch_message;
    use crate::testing::test_runtime;

    async fn run_cmd(rt: &Runtime, msg: &str, loc: Locale) -> Result<SkillOutcome> {
        let inv = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: msg.to_string(),
            ..Default::default()
        })
        .unwrap();
        dispatch_message(rt, &inv, &inv.msg, loc, 1_700_000_000).await
    }

    #[tokio::test]
    async fn set_get_history_del_and_stopword_work() {
        let rt = test_runtime();

        let set_out = run_cmd(&rt, "set /fast gemini/gemini-2.5-flash", Locale::Zh)
            .await
            .unwrap();
        assert_eq!(
            set_out,
            SkillOutcome::Reply(Reply::text("/fast: gemini/gemini-2.5-flash"))
        );

        let get_out = run_cmd(&rt, "get /fast", Locale::En).await.unwrap();
        assert_eq!(
            get_out,
            SkillOutcome::Reply(Reply::text("gemini/gemini-2.5-flash"))
        );

        let hist_out = run_cmd(&rt, "get history /fast", Locale::En).await.unwrap();
        assert!(matches!(
            hist_out,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("gemini/gemini-2.5-flash") && text.contains("u1")
        ));

        let del_out = run_cmd(&rt, "del /fast", Locale::En).await.unwrap();
        assert_eq!(
            del_out,
            SkillOutcome::Reply(Reply::text("🗑️ Deleted /fast"))
        );
        let missing_err = run_cmd(&rt, "get /fast", Locale::En).await.unwrap_err();
        assert!(missing_err.user_message().contains("not found"));

        assert_eq!(
            run_cmd(&rt, "set up a deployment checklist", Locale::En)
                .await
                .unwrap(),
            SkillOutcome::Pass
        );
        assert_eq!(
            run_cmd(&rt, "get me a quick summary", Locale::En)
                .await
                .unwrap(),
            SkillOutcome::Pass
        );
        assert_eq!(
            run_cmd(&rt, "del that old draft", Locale::En)
                .await
                .unwrap(),
            SkillOutcome::Pass
        );
        assert_eq!(
            run_cmd(&rt, "history of ancient Rome", Locale::En)
                .await
                .unwrap(),
            SkillOutcome::Pass
        );

        run_cmd(&rt, "set /g gemini/gemini-2.5-flash", Locale::En)
            .await
            .unwrap();
        run_cmd(&rt, "set #concise Answer in 3 bullets", Locale::En)
            .await
            .unwrap();
        run_cmd(&rt, "set $api_secret super-secret-value", Locale::En)
            .await
            .unwrap();

        let ls_all = run_cmd(&rt, "ls", Locale::Zh).await.unwrap();
        assert!(matches!(
            ls_all,
            SkillOutcome::Reply(Reply::Text { text, .. })
                if text.contains("/别名：1") && text.contains("#预设标签：1") && text.contains("$配置项：1")
        ));

        let ls_alias = run_cmd(&rt, "ls /", Locale::En).await.unwrap();
        assert!(matches!(
            ls_alias,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("/g → gemini/gemini-2.5-flash")
        ));

        let ls_cfg = run_cmd(&rt, "ls $", Locale::En).await.unwrap();
        assert!(matches!(
            ls_cfg,
            SkillOutcome::Reply(Reply::Text { text, .. })
                if text.contains("$api_secret = [REDACTED]") && !text.contains("super-secret-value")
        ));

        let ls_cfg_raw = run_cmd(&rt, "#raw ls $", Locale::En).await.unwrap();
        assert!(matches!(
            ls_cfg_raw,
            SkillOutcome::Reply(Reply::Json(val))
                if val["redacted"] == true && val["keys"][0] == "api_secret"
        ));
    }
}
