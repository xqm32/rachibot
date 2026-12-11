//! Per-session user preference toggles (`pref`, `features`, `enable`, `disable`).

use rb_core::dsl::{Invocation, MAX_CONTEXT_LENGTH};
use rb_core::i18n::{Locale, LocaleTable};
use rb_core::{DomainError, Part, Reply, Result, Role};
use rb_store::{Db, UserPref};

use crate::skills::{SkillContext, SkillOutcome};

struct PrefText {
    enabled: &'static str,
    disabled: &'static str,
    reset: &'static str,
    len_range: &'static str,
    updated: &'static str,
    clear_empty: &'static str,
    clear_done: &'static str,
    context_empty: &'static str,
}

static TEXT: LocaleTable<PrefText> = LocaleTable {
    zh: &PrefText {
        enabled: "✅ 已开启 {feat}",
        disabled: "✅ 已关闭 {feat}",
        reset: "🧹 已重置当前会话偏好",
        len_range: "上下文长度需在 0~{max} 之间",
        updated: "已更新",
        clear_empty: "📭 当前没有需要清空的会话记忆",
        clear_done: "🧹 已清空当前会话记忆",
        context_empty: "📭 当前暂无对话记忆",
    },
    en: &PrefText {
        enabled: "✅ Enabled {feat}",
        disabled: "✅ Disabled {feat}",
        reset: "🧹 Session preferences reset",
        len_range: "Context length must be between 0 and {max}",
        updated: "Updated",
        clear_empty: "📭 No conversation memory to clear",
        clear_done: "🧹 Conversation memory cleared",
        context_empty: "📭 No conversation memory yet",
    },
};

pub(crate) fn run_clear(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&TEXT);
    let cleared = ctx.db().sessions().clear_context(ctx.scope())?;
    ctx.reply(if cleared {
        txt.clear_done
    } else {
        txt.clear_empty
    })
}

pub(crate) fn run_context(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    Ok(SkillOutcome::Reply(inspect_context(
        ctx.db(),
        ctx.inv,
        ctx.locale,
        ctx.now_unix,
    )?))
}

pub(crate) fn inspect_context(db: &Db, inv: &Invocation, loc: Locale, now: i64) -> Result<Reply> {
    let pref = db.prefs().effective(inv.session())?;
    let limit = usize::from(inv.context.length().or(pref.context_len).unwrap_or(7));
    let msgs = db.sessions().load_context(inv.session(), limit, now)?;
    if inv.tags.has("raw") {
        let json_val = serde_json::to_value(&msgs)
            .map_err(|e| DomainError::internal(format!("encode context json: {e}")))?;
        return Ok(Reply::Json(json_val));
    }
    if msgs.is_empty() {
        return Ok(Reply::text(TEXT.get(loc).context_empty));
    }
    let mut lines = Vec::with_capacity(msgs.len());
    for msg in msgs {
        let emoji = match msg.role {
            Role::System => "⚙️",
            Role::User => "🤔",
            Role::Assistant => "🤖",
            Role::Tool => "🔧",
        };
        let snippet: String = msg
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::Text(t) => Some(t.as_ref()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" ");
        lines.push(format!("{emoji} {}", snippet.trim()));
    }
    Ok(Reply::text(lines.join("\n")))
}

pub(crate) fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    let scope = ctx.scope().pref_scope();
    let tok = ctx.trigger.token();
    let arg = ctx.arg();
    if tok.eq_ignore_ascii_case("enable") || tok.eq_ignore_ascii_case("disable") {
        let enable = tok.eq_ignore_ascii_case("enable");
        let (feat_raw, _) = ctx.split_arg();
        let feat = feat_raw.to_ascii_lowercase();
        if feat.is_empty() {
            let cmd = if enable { "enable" } else { "disable" };
            return Err(ctx.usage(
                &format!("/x {cmd} <context|cheerio>"),
                &format!("/x {cmd} context"),
            ));
        }
        match feat.as_str() {
            "context" => {
                ctx.db().prefs().update(&ctx.inv.qq, scope, |p| {
                    p.context_enabled = Some(enable);
                })?;
            }
            "cheerio" => {
                ctx.db().prefs().update(&ctx.inv.qq, scope, |p| {
                    p.cheerio_enabled = Some(enable);
                })?;
            }
            _ => {
                return Ok(SkillOutcome::Pass);
            }
        }
        let tpl = if enable { txt.enabled } else { txt.disabled };
        return ctx.reply(ctx.render(tpl, &[("feat", &feat)]));
    }

    if tok.eq_ignore_ascii_case("features")
        && !arg.trim().is_empty()
        && !arg.trim().eq_ignore_ascii_case("reset")
        && !arg.trim().eq_ignore_ascii_case("clear")
    {
        return Ok(SkillOutcome::Pass);
    }

    if ctx.has_tag("reset")
        || arg.trim().eq_ignore_ascii_case("reset")
        || arg.trim().eq_ignore_ascii_case("clear")
    {
        ctx.db().prefs().reset(&ctx.inv.qq, scope)?;
        return ctx.reply(txt.reset);
    }

    let (sub, val_raw) = ctx.split_arg();
    if !sub.is_empty() && !val_raw.trim().is_empty() {
        return handle_pref_update(ctx, txt, scope, &sub.to_ascii_lowercase(), val_raw.trim());
    }

    let pref = ctx.db().prefs().effective(ctx.scope())?;
    if ctx.has_tag("raw") {
        return ctx.reply_json(pref_to_json(&pref));
    }
    ctx.reply(format_effective_pref_lines(&pref).join("\n"))
}

fn handle_pref_update(
    ctx: SkillContext<'_>,
    txt: &PrefText,
    scope: &str,
    key: &str,
    val: &str,
) -> Result<SkillOutcome> {
    let updated = match key {
        "context" => {
            let b = parse_bool_token(val)
                .ok_or_else(|| ctx.usage("/x pref context <on|off>", "/x pref context on"))?;
            ctx.db().prefs().update(&ctx.inv.qq, scope, |p| {
                p.context_enabled = Some(b);
            })?
        }
        "cheerio" => {
            let b = parse_bool_token(val)
                .ok_or_else(|| ctx.usage("/x pref cheerio <on|off>", "/x pref cheerio on"))?;
            ctx.db().prefs().update(&ctx.inv.qq, scope, |p| {
                p.cheerio_enabled = Some(b);
            })?
        }
        "length" | "context_len" | "len" => {
            if val.eq_ignore_ascii_case("reset") {
                ctx.db().prefs().update(&ctx.inv.qq, scope, |p| {
                    p.context_len = None;
                })?
            } else {
                let max_str = MAX_CONTEXT_LENGTH.to_string();
                let range_err = || ctx.bad_input(txt.len_range, &[("max", &max_str)]);
                let n: u8 = val.parse().map_err(|_| range_err())?;
                if n > MAX_CONTEXT_LENGTH {
                    return Err(range_err());
                }
                ctx.db().prefs().update(&ctx.inv.qq, scope, |p| {
                    p.context_len = Some(n);
                })?
            }
        }
        "lang" => {
            if val.eq_ignore_ascii_case("reset") {
                ctx.db().prefs().update(&ctx.inv.qq, scope, |p| {
                    p.lang = None;
                })?
            } else {
                let loc = Locale::parse(val).ok_or_else(|| {
                    let langs: Vec<&str> = Locale::ALL.iter().map(|l| l.as_str()).collect();
                    let syntax = format!("/x pref lang <{}|reset>", langs.join("|"));
                    ctx.usage(&syntax, "/x pref lang en")
                })?;
                ctx.db().prefs().update(&ctx.inv.qq, scope, |p| {
                    p.lang = Some(loc);
                })?
            }
        }
        _ => {
            return Err(ctx.usage(
                "/x pref [context|cheerio|length|lang|reset] [value]",
                "/x pref length 12",
            ));
        }
    };
    let lines = format_pref_lines(&updated);
    let body = if lines.is_empty() {
        txt.updated.to_string()
    } else {
        lines.join("\n")
    };
    ctx.reply(format!("✅\n{body}"))
}

fn parse_bool_token(raw: &str) -> Option<bool> {
    if matches!(
        raw.to_ascii_lowercase().as_str(),
        "1" | "true" | "on" | "yes" | "enable"
    ) {
        Some(true)
    } else if matches!(
        raw.to_ascii_lowercase().as_str(),
        "0" | "false" | "off" | "no" | "disable"
    ) {
        Some(false)
    } else {
        None
    }
}

fn pref_to_json(pref: &UserPref) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    if let Some(v) = pref.context_enabled {
        map.insert(
            "context".to_string(),
            serde_json::Value::String(v.to_string()),
        );
    }
    if let Some(v) = pref.cheerio_enabled {
        map.insert(
            "cheerio".to_string(),
            serde_json::Value::String(v.to_string()),
        );
    }
    if let Some(v) = pref.context_len {
        map.insert(
            "length".to_string(),
            serde_json::Value::String(v.to_string()),
        );
    }
    if let Some(v) = pref.lang {
        map.insert(
            "lang".to_string(),
            serde_json::Value::String(v.as_str().to_string()),
        );
    }
    if let Some(extra) = &pref.extra {
        for (k, v) in extra.iter() {
            map.insert(k.clone(), v.clone());
        }
    }
    serde_json::Value::Object(map)
}

fn format_effective_pref_lines(pref: &UserPref) -> Vec<String> {
    let mut out = vec![
        format!(
            "lang: {}{}",
            pref.lang.unwrap_or_default().as_str(),
            if pref.lang.is_none() {
                " (default)"
            } else {
                ""
            }
        ),
        format!("context: {}", pref.context_enabled.unwrap_or(false)),
        format!("cheerio: {}", pref.cheerio_enabled.unwrap_or(false)),
        format!(
            "length: {}{}",
            pref.context_len.unwrap_or(7),
            if pref.context_len.is_none() {
                " (default)"
            } else {
                ""
            }
        ),
    ];
    if let Some(extra) = &pref.extra {
        for (k, v) in extra.iter() {
            out.push(format!("{k}: {v}"));
        }
    }
    out
}

fn format_pref_lines(pref: &UserPref) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(v) = pref.cheerio_enabled {
        out.push(format!("cheerio: {v}"));
    }
    if let Some(v) = pref.context_enabled {
        out.push(format!("context: {v}"));
    }
    if let Some(v) = pref.lang {
        out.push(format!("lang: {}", v.as_str()));
    }
    if let Some(v) = pref.context_len {
        out.push(format!("length: {v}"));
    }
    if let Some(extra) = &pref.extra {
        for (k, v) in extra.iter() {
            out.push(format!("{k}: {v}"));
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rb_core::dsl::parse;
    use rb_core::{Reply, Request};

    use super::*;
    use crate::skills::dispatch_message;
    use crate::testing::test_runtime;

    #[tokio::test]
    async fn enable_and_pref_length_work() {
        let rt = test_runtime();

        let inv_en = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: "enable context".to_string(),
            ..Default::default()
        })
        .unwrap();
        let en_on = dispatch_message(&rt, &inv_en, &inv_en.msg, Locale::En, 1000)
            .await
            .unwrap();
        assert!(matches!(
            en_on,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("Enabled context")
        ));

        let len_req = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: "pref length 15".to_string(),
            ..Default::default()
        })
        .unwrap();
        let pref_len = dispatch_message(&rt, &len_req, &len_req.msg, Locale::Zh, 1000)
            .await
            .unwrap();
        assert!(matches!(
            pref_len,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("length: 15")
        ));
        assert_eq!(
            rt.db
                .prefs()
                .effective(rb_core::SessionKey {
                    qq: "u1",
                    group: "g1"
                })
                .unwrap()
                .context_len,
            Some(15)
        );
    }
}
