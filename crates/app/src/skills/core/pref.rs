//! Per-session memory & preference controls (`clear`, `context`, `pref`).

use rb_core::dsl::{Invocation, MAX_CONTEXT_LENGTH};
use rb_core::i18n::{self, Locale, LocaleTable};
use rb_core::{DomainError, Part, Reply, Result, Role, SessionKey};
use rb_store::UserPref;

use crate::infra::AsyncDb;
use crate::skills::{SkillContext, SkillOutcome};

struct PrefText {
    enabled: &'static str,
    disabled: &'static str,
    reset: &'static str,
    len_range: &'static str,
    len_updated: &'static str,
    updated: &'static str,
    clear_empty: &'static str,
    clear_done: &'static str,
    context_header: &'static str,
    context_on: &'static str,
    context_off: &'static str,
    context_empty: &'static str,
}

static TEXT: LocaleTable<PrefText> = LocaleTable {
    zh: &PrefText {
        enabled: "✅ 已开启 {feat}",
        disabled: "✅ 已关闭 {feat}",
        reset: "🧹 已重置当前会话偏好",
        len_range: "上下文长度需在 0~{max} 之间",
        len_updated: "✅ 默认上下文轮数已设为 {len}",
        updated: "已更新",
        clear_empty: "📭 当前没有需要清空的会话记忆",
        clear_done: "🧹 已清空当前会话记忆",
        context_header: "🧠 上下文记忆：{state}（上限 {len} 轮）",
        context_on: "已开启",
        context_off: "未开启",
        context_empty: "📭 当前暂无对话记忆",
    },
    en: &PrefText {
        enabled: "✅ Enabled {feat}",
        disabled: "✅ Disabled {feat}",
        reset: "🧹 Session preferences reset",
        len_range: "Context length must be between 0 and {max}",
        len_updated: "✅ Default context length set to {len}",
        updated: "Updated",
        clear_empty: "📭 No conversation memory to clear",
        clear_done: "🧹 Conversation memory cleared",
        context_header: "🧠 Context memory: {state} (limit {len} turns)",
        context_on: "enabled",
        context_off: "off",
        context_empty: "📭 No conversation memory yet",
    },
};

async fn clear_session_context(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    let qq = ctx.inv.qq.clone();
    let group = ctx.inv.group.clone();
    let cleared = ctx
        .db()
        .write(move |db| {
            db.sessions().clear_context(SessionKey {
                qq: &qq,
                group: &group,
            })
        })
        .await?;
    ctx.reply(if cleared {
        txt.clear_done
    } else {
        txt.clear_empty
    })
}

pub(crate) async fn run_clear(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    clear_session_context(ctx).await
}

pub(crate) async fn run_context(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let trimmed = ctx.arg().trim();
    if trimmed.is_empty() {
        return Ok(SkillOutcome::Reply(
            inspect_context_async(ctx.db(), ctx.inv, ctx.locale, ctx.now_unix).await?,
        ));
    }
    if trimmed.split_whitespace().count() > 1 {
        return Ok(SkillOutcome::Pass);
    }

    let txt = ctx.text(&TEXT);
    let lower = trimmed.to_ascii_lowercase();
    if lower == "clear" {
        return clear_session_context(ctx).await;
    }
    let qq = ctx.inv.qq.clone();
    let pref_scope = ctx.scope().pref_scope().to_string();
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let max_str = MAX_CONTEXT_LENGTH.to_string();
        let range_err = || ctx.bad_input(txt.len_range, &[("max", &max_str)]);
        let n: u8 = trimmed.parse().map_err(|_| range_err())?;
        if n > MAX_CONTEXT_LENGTH {
            return Err(range_err());
        }
        ctx.db()
            .write(move |db| {
                db.prefs().update(&qq, &pref_scope, |p| {
                    p.context_len = Some(n);
                })
            })
            .await?;
        let n_str = n.to_string();
        return ctx.reply(ctx.render(txt.len_updated, &[("len", &n_str)]));
    }
    if let Some(enable) = parse_bool_token(&lower) {
        ctx.db()
            .write(move |db| {
                db.prefs().update(&qq, &pref_scope, |p| {
                    p.context_enabled = Some(enable);
                })
            })
            .await?;
        let tpl = if enable { txt.enabled } else { txt.disabled };
        return ctx.reply(ctx.render(tpl, &[("feat", "context")]));
    }

    Ok(SkillOutcome::Pass)
}

pub(crate) async fn inspect_context_async(
    async_db: &AsyncDb,
    inv: &Invocation,
    loc: Locale,
    now: i64,
) -> Result<Reply> {
    let qq = inv.qq.clone();
    let group = inv.group.clone();
    let explicit_len = inv.context.length();
    let inv_enabled = inv.context.enabled();
    let is_raw = inv.tags.has_ignore_ascii_case("raw");

    let (pref, msgs) = async_db
        .read(move |db| {
            let sk = SessionKey {
                qq: &qq,
                group: &group,
            };
            let pref = db.prefs().effective(sk)?;
            let limit = usize::from(explicit_len.or(pref.context_len).unwrap_or(7));
            let msgs = db.sessions().load_context(sk, limit, now)?;
            Ok((pref, msgs))
        })
        .await?;

    render_context_panel(&pref, inv_enabled, explicit_len, is_raw, loc, msgs)
}

fn render_context_panel(
    pref: &UserPref,
    inv_enabled: bool,
    explicit_len: Option<u8>,
    is_raw: bool,
    loc: Locale,
    msgs: Vec<rb_core::Message>,
) -> Result<Reply> {
    let txt = TEXT.get(loc);
    let limit = usize::from(explicit_len.or(pref.context_len).unwrap_or(7));
    if is_raw {
        let json_val = serde_json::to_value(&msgs)
            .map_err(|e| DomainError::internal(format!("encode context json: {e}")))?;
        return Ok(Reply::Json(json_val));
    }
    let state = if inv_enabled || pref.context_enabled.unwrap_or(false) {
        txt.context_on
    } else {
        txt.context_off
    };
    let len_str = limit.to_string();
    let header = i18n::render(txt.context_header, &[("state", state), ("len", &len_str)]);
    if msgs.is_empty() {
        return Ok(Reply::text(format!("{header}\n{}", txt.context_empty)));
    }
    let mut lines = Vec::with_capacity(msgs.len() + 1);
    lines.push(header);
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

pub(crate) async fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    let pref_scope = ctx.scope().pref_scope().to_string();
    let qq = ctx.inv.qq.clone();
    let group = ctx.inv.group.clone();
    let arg = ctx.arg();

    if ctx.has_tag("reset")
        || arg.trim().eq_ignore_ascii_case("reset")
        || arg.trim().eq_ignore_ascii_case("clear")
    {
        ctx.db()
            .write(move |db| db.prefs().reset(&qq, &pref_scope))
            .await?;
        return ctx.reply(txt.reset);
    }

    let (sub, val_raw) = ctx.split_arg();
    if !sub.is_empty() {
        let key_lower = sub.to_ascii_lowercase();
        if !val_raw.trim().is_empty() {
            return handle_pref_update(ctx, txt, pref_scope, &key_lower, val_raw.trim()).await;
        }
        let pref = ctx
            .db()
            .read(move |db| {
                db.prefs().effective(SessionKey {
                    qq: &qq,
                    group: &group,
                })
            })
            .await?;
        return inspect_single_pref(ctx, &pref, &key_lower);
    }

    let pref = ctx
        .db()
        .read(move |db| {
            db.prefs().effective(SessionKey {
                qq: &qq,
                group: &group,
            })
        })
        .await?;
    if ctx.has_tag("raw") {
        return ctx.reply_json(pref_to_json(&pref));
    }
    ctx.reply(format_effective_pref_lines(&pref).join("\n"))
}

fn inspect_single_pref(ctx: SkillContext<'_>, pref: &UserPref, key: &str) -> Result<SkillOutcome> {
    let (canonical, line, raw_val) = match key {
        "lang" => (
            "lang",
            format!(
                "lang: {}{}",
                pref.lang.unwrap_or_default().as_str(),
                if pref.lang.is_none() {
                    " (default)"
                } else {
                    ""
                }
            ),
            serde_json::json!(pref.lang.unwrap_or_default().as_str()),
        ),
        "context" => {
            let v = pref.context_enabled.unwrap_or(false);
            ("context", format!("context: {v}"), serde_json::json!(v))
        }
        "cheerio" => {
            let v = pref.cheerio_enabled.unwrap_or(false);
            ("cheerio", format!("cheerio: {v}"), serde_json::json!(v))
        }
        "length" | "context_len" | "len" => (
            "length",
            format!(
                "length: {}{}",
                pref.context_len.unwrap_or(7),
                if pref.context_len.is_none() {
                    " (default)"
                } else {
                    ""
                }
            ),
            serde_json::json!(pref.context_len.unwrap_or(7)),
        ),
        _ => {
            return Err(ctx.usage(
                "/x pref [context|cheerio|length|lang|reset] [value]",
                "/x pref length 12",
            ));
        }
    };
    if ctx.has_tag("raw") {
        return ctx.reply_json(serde_json::json!({ canonical: raw_val }));
    }
    ctx.reply(line)
}

async fn handle_pref_update(
    ctx: SkillContext<'_>,
    txt: &PrefText,
    scope: String,
    key: &str,
    val: &str,
) -> Result<SkillOutcome> {
    let qq = ctx.inv.qq.clone();
    let updated = match key {
        "context" => {
            let b = parse_bool_token(val)
                .ok_or_else(|| ctx.usage("/x pref context <on|off>", "/x pref context on"))?;
            ctx.db()
                .write(move |db| {
                    db.prefs().update(&qq, &scope, |p| {
                        p.context_enabled = Some(b);
                    })
                })
                .await?
        }
        "cheerio" => {
            let b = parse_bool_token(val)
                .ok_or_else(|| ctx.usage("/x pref cheerio <on|off>", "/x pref cheerio on"))?;
            ctx.db()
                .write(move |db| {
                    db.prefs().update(&qq, &scope, |p| {
                        p.cheerio_enabled = Some(b);
                    })
                })
                .await?
        }
        "length" | "context_len" | "len" => {
            let new_len = if val.eq_ignore_ascii_case("reset") {
                None
            } else {
                let max_str = MAX_CONTEXT_LENGTH.to_string();
                let range_err = || ctx.bad_input(txt.len_range, &[("max", &max_str)]);
                let n: u8 = val.parse().map_err(|_| range_err())?;
                if n > MAX_CONTEXT_LENGTH {
                    return Err(range_err());
                }
                Some(n)
            };
            ctx.db()
                .write(move |db| {
                    db.prefs().update(&qq, &scope, |p| {
                        p.context_len = new_len;
                    })
                })
                .await?
        }
        "lang" => {
            let new_loc = if val.eq_ignore_ascii_case("reset") {
                None
            } else {
                let loc = Locale::parse(val).ok_or_else(|| {
                    let langs: Vec<&str> = Locale::ALL.iter().map(|l| l.as_str()).collect();
                    let syntax = format!("/x pref lang <{}|reset>", langs.join("|"));
                    ctx.usage(&syntax, "/x pref lang en")
                })?;
                Some(loc)
            };
            ctx.db()
                .write(move |db| {
                    db.prefs().update(&qq, &scope, |p| {
                        p.lang = new_loc;
                    })
                })
                .await?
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
    async fn context_controls_and_pref_length_work() {
        let rt = test_runtime();

        for (msg, expected) in [
            ("context on", "Enabled context"),
            ("context 15", "length set to 15"),
            ("context off", "Disabled context"),
        ] {
            let inv = parse(Request {
                qq: "u1".to_string(),
                group: "g1".to_string(),
                msg: msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            let out = dispatch_message(&rt, &inv, &inv.msg, Locale::En, 1000)
                .await
                .unwrap();
            assert!(
                matches!(out, SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains(expected)),
                "unexpected outcome for {msg}"
            );
        }

        let nl_inv = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: "context of this paper".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            dispatch_message(&rt, &nl_inv, &nl_inv.msg, Locale::En, 1000)
                .await
                .unwrap(),
            SkillOutcome::Pass
        );

        let clear_inv = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: "context clear".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert!(matches!(
            dispatch_message(&rt, &clear_inv, &clear_inv.msg, Locale::En, 1000)
                .await
                .unwrap(),
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("No conversation memory")
        ));

        let len_req = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: "pref length 12".to_string(),
            ..Default::default()
        })
        .unwrap();
        let pref_len = dispatch_message(&rt, &len_req, &len_req.msg, Locale::Zh, 1000)
            .await
            .unwrap();
        assert!(matches!(
            pref_len,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("length: 12")
        ));
        let eff = rt
            .db
            .sync_db()
            .prefs()
            .effective(rb_core::SessionKey {
                qq: "u1",
                group: "g1",
            })
            .unwrap();
        assert_eq!(eff.context_enabled, Some(false));
        assert_eq!(eff.context_len, Some(12));

        let single_req = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: "pref length".to_string(),
            ..Default::default()
        })
        .unwrap();
        let single_out = dispatch_message(&rt, &single_req, &single_req.msg, Locale::En, 1000)
            .await
            .unwrap();
        assert_eq!(single_out, SkillOutcome::Reply(Reply::text("length: 12")));

        let bad_req = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: "pref unknown_key".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert!(
            dispatch_message(&rt, &bad_req, &bad_req.msg, Locale::En, 1000)
                .await
                .is_err()
        );

        for (len_msg, expected_len) in [("context 0", 0_u8), ("context 1", 1_u8)] {
            let inv = parse(Request {
                qq: "u2".to_string(),
                group: "g2".to_string(),
                msg: len_msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            let out = dispatch_message(&rt, &inv, &inv.msg, Locale::En, 1000)
                .await
                .unwrap();
            assert!(matches!(
                out,
                SkillOutcome::Reply(Reply::Text { text, .. })
                    if text.contains(&format!("length set to {expected_len}"))
            ));
            let pref = rt
                .db
                .sync_db()
                .prefs()
                .effective(rb_core::SessionKey {
                    qq: "u2",
                    group: "g2",
                })
                .unwrap();
            assert_eq!(pref.context_len, Some(expected_len));
            assert_eq!(pref.context_enabled, None);
        }

        let raw_inv = parse(Request {
            qq: "u2".to_string(),
            group: "g2".to_string(),
            msg: "#RAW context".to_string(),
            ..Default::default()
        })
        .unwrap();
        let raw_out = dispatch_message(&rt, &raw_inv, &raw_inv.msg, Locale::En, 1000)
            .await
            .unwrap();
        assert!(matches!(raw_out, SkillOutcome::Reply(Reply::Json(_))));
    }
}
