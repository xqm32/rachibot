//! Persistent alias/prompt/config KV skills (`set`, `get`, `history`, `del`).

use rb_core::i18n::LocaleTable;
use rb_core::media::split_first_word;
use rb_core::time::format_shanghai_datetime;
use rb_core::ui::DIVIDER;
use rb_core::{DomainError, Result};
use rb_store::parse_logical_key;

use crate::skills::{SkillContext, SkillOutcome};

const SET_ENGLISH_STOPWORDS: &[&str] = &[
    "a", "an", "the", "up", "it", "my", "me", "to", "on", "in", "off", "out", "this", "that",
    "for", "your", "our", "down", "back", "aside",
];

struct KvText {
    set_usage: &'static str,
    get_usage: &'static str,
    key_not_found: &'static str,
    history_usage: &'static str,
    history_not_found: &'static str,
    del_usage: &'static str,
    del_done: &'static str,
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
    },
    en: &KvText {
        set_usage: "/x set <key> <value> (or reply to a message with /x set <key>)",
        get_usage: "/x get <key> (or reply to a key)",
        key_not_found: "Key {key} not found",
        history_usage: "/x get history <key> (or reply to a key)",
        history_not_found: "No history found for {key}",
        del_usage: "/x del <key> (or reply to a key)",
        del_done: "🗑️ Deleted {key}",
    },
};

pub(crate) fn run_set(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let (key, val_rest) = ctx.split_arg();
    if !key.is_empty()
        && SET_ENGLISH_STOPWORDS
            .iter()
            .any(|sw| key.eq_ignore_ascii_case(sw))
    {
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
    let (first, _) = split_first_word(raw);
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
    }
}
