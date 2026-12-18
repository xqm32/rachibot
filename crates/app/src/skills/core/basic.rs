//! Basic utility skills (`ping`, `echo`, `tags`, `labels`, `snapshot`, `lang`).

use rb_core::Result;
use rb_core::i18n::{Locale, LocaleTable};
use rb_core::media::truncate_chars;

use crate::skills::{SkillContext, SkillOutcome};

struct BasicText {
    echo_usage: &'static str,
    tags_empty: &'static str,
    lang_status: &'static str,
    lang_reset: &'static str,
    lang_switched: &'static str,
}

static TEXT: LocaleTable<BasicText> = LocaleTable {
    zh: &BasicText {
        echo_usage: "/x echo <内容>（支持 #ref / #image）",
        tags_empty: "📭 当前消息未携带任何标签",
        lang_status: "🌐 当前语言：{code}（默认 zh）\n切换：/x lang zh | /x lang en | /x lang reset\n单次覆盖：/x#<lang>",
        lang_reset: "🌐 已恢复默认语言：{code}（{name}）",
        lang_switched: "🌐 已切换当前会话语言为：{code}（{name}）",
    },
    en: &BasicText {
        echo_usage: "/x echo <text> (supports #ref / #image)",
        tags_empty: "📭 No tags on this message",
        lang_status: "🌐 Current language: {code} (default zh)\nSwitch: /x lang zh | /x lang en | /x lang reset\nOne-off override: /x#<lang>",
        lang_reset: "🌐 Language reset to default: {code} ({name})",
        lang_switched: "🌐 Language switched to: {code} ({name})",
    },
};

#[allow(clippy::unnecessary_wraps)]
pub(crate) fn run_ping(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    ctx.reply("pong")
}

pub(crate) fn run_echo(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if ctx.has_tag("image") {
        if !ctx.inv.image.is_empty() {
            return ctx.reply(ctx.inv.image.clone());
        }
        if let Some(att) = &ctx.inv.attachment {
            match att {
                rb_core::Part::File { url, .. } if !url.is_empty() => {
                    return ctx.reply(url.clone());
                }
                rb_core::Part::InlineFile { media_type, data } => {
                    return ctx.reply(format!("{media_type} ({} bytes)", data.len()));
                }
                _ => {}
            }
        }
    }
    if ctx.has_tag("ref") && !ctx.inv.ref_text.is_empty() {
        return ctx.reply(ctx.inv.ref_text.clone());
    }
    let arg = ctx.arg();
    if arg.trim().is_empty() {
        return Err(ctx.usage(ctx.text(&TEXT).echo_usage, "/x echo hello"));
    }
    ctx.reply(arg.to_string())
}

#[allow(clippy::unnecessary_wraps)]
pub(crate) fn run_tags(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    let mut out = String::new();
    for k in ctx.inv.tags.keys() {
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(k);
    }
    if out.is_empty() {
        return ctx.reply(ctx.text(&TEXT).tags_empty);
    }
    ctx.reply(out)
}

#[allow(clippy::unnecessary_wraps)]
pub(crate) fn run_labels(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    let entries = ctx.inv.tags.entries();
    if entries.is_empty() {
        return ctx.reply(ctx.text(&TEXT).tags_empty);
    }
    let lines: Vec<String> = entries
        .iter()
        .map(|e| {
            if e.values.is_empty() {
                e.key.clone()
            } else {
                format!("{}: {}", e.key, e.values.join(", "))
            }
        })
        .collect();
    ctx.reply(lines.join("\n"))
}

#[allow(clippy::unnecessary_wraps)]
pub(crate) fn run_snapshot(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    let payload = serde_json::json!({
        "qq": ctx.inv.qq,
        "group": ctx.inv.group,
        "msg": ctx.inv.raw_msg,
        "ref": ctx.inv.ref_text,
        "image": truncate_chars(&ctx.inv.image, 42),
    });
    ctx.reply_json(payload)
}

pub(crate) async fn run_lang(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    if ctx.arg().split_whitespace().count() > 1 {
        return Ok(SkillOutcome::Pass);
    }
    let arg = ctx.arg().trim().to_ascii_lowercase();
    if arg.is_empty() {
        return ctx.reply(ctx.render(txt.lang_status, &[("code", ctx.locale.as_str())]));
    }

    let qq = ctx.inv.qq.clone();
    let group = ctx.inv.group.clone();
    let pref_scope = ctx.scope().pref_scope().to_string();
    if matches!(arg.as_str(), "reset" | "clear" | "default") {
        let eff = ctx
            .db()
            .write(move |db| {
                db.prefs().update(&qq, &pref_scope, |p| {
                    p.lang = None;
                })?;
                Ok(db
                    .prefs()
                    .effective(rb_core::SessionKey {
                        qq: &qq,
                        group: &group,
                    })?
                    .lang
                    .unwrap_or_default())
            })
            .await?;
        return ctx.reply(ctx.render(
            TEXT.get(eff).lang_reset,
            &[("code", eff.as_str()), ("name", eff.native_name())],
        ));
    }

    let Some(target_loc) = Locale::parse(&arg) else {
        let langs: Vec<&str> = Locale::ALL.iter().map(|l| l.as_str()).collect();
        let syntax = format!("/x lang [{}|reset]", langs.join("|"));
        return Err(ctx.usage(&syntax, "/x lang en"));
    };
    ctx.db()
        .write(move |db| {
            db.prefs().update(&qq, &pref_scope, |p| {
                p.lang = Some(target_loc);
            })
        })
        .await?;
    ctx.reply(ctx.render(
        TEXT.get(target_loc).lang_switched,
        &[
            ("code", target_loc.as_str()),
            ("name", target_loc.native_name()),
        ],
    ))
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
    async fn labels_lang_and_snapshot_work_in_both_locales() {
        let rt = test_runtime();

        let inv_en = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: "#en labels".to_string(),
            ..Default::default()
        })
        .unwrap();
        let labels_empty_en = dispatch_message(&rt, &inv_en, &inv_en.msg, Locale::En, 1000)
            .await
            .unwrap();
        assert_eq!(labels_empty_en, SkillOutcome::Reply(Reply::text("en")));

        let inv_zh = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: "labels".to_string(),
            ..Default::default()
        })
        .unwrap();
        let labels_zh = dispatch_message(&rt, &inv_zh, &inv_zh.msg, Locale::Zh, 1000)
            .await
            .unwrap();
        assert_eq!(
            labels_zh,
            SkillOutcome::Reply(Reply::text("📭 当前消息未携带任何标签"))
        );

        let inv_lang = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: "lang en".to_string(),
            ..Default::default()
        })
        .unwrap();
        let lang_switch = dispatch_message(&rt, &inv_lang, &inv_lang.msg, Locale::Zh, 1000)
            .await
            .unwrap();
        assert!(matches!(
            lang_switch,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("English")
        ));
        assert_eq!(
            rt.db
                .sync_db()
                .prefs()
                .effective(rb_core::SessionKey {
                    qq: "u1",
                    group: "g1"
                })
                .unwrap()
                .lang,
            Some(Locale::En)
        );

        let inv_snap = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: "snapshot".to_string(),
            ref_text: "quoted".to_string(),
            ..Default::default()
        })
        .unwrap();
        let snap = dispatch_message(&rt, &inv_snap, &inv_snap.msg, Locale::Zh, 1000)
            .await
            .unwrap();
        assert!(matches!(snap, SkillOutcome::Reply(Reply::Json(v)) if v["ref"] == "quoted"));

        let inv_img = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: "#image echo".to_string(),
            image_data: Some(bytes::Bytes::from_static(b"png!")),
            image_mime: Some("image/png".to_string()),
            ..Default::default()
        })
        .unwrap();
        let echo_img = dispatch_message(&rt, &inv_img, &inv_img.msg, Locale::En, 1000)
            .await
            .unwrap();
        assert_eq!(
            echo_img,
            SkillOutcome::Reply(Reply::text("image/png (4 bytes)"))
        );

        let inv_global_en = parse(Request {
            qq: "u_inh".to_string(),
            group: String::new(),
            msg: "lang en".to_string(),
            ..Default::default()
        })
        .unwrap();
        dispatch_message(&rt, &inv_global_en, &inv_global_en.msg, Locale::Zh, 1001)
            .await
            .unwrap();

        let inv_group_zh = parse(Request {
            qq: "u_inh".to_string(),
            group: "g_inh".to_string(),
            msg: "lang zh".to_string(),
            ..Default::default()
        })
        .unwrap();
        dispatch_message(&rt, &inv_group_zh, &inv_group_zh.msg, Locale::En, 1002)
            .await
            .unwrap();

        let inv_group_reset = parse(Request {
            qq: "u_inh".to_string(),
            group: "g_inh".to_string(),
            msg: "lang reset".to_string(),
            ..Default::default()
        })
        .unwrap();
        let reset_out = dispatch_message(
            &rt,
            &inv_group_reset,
            &inv_group_reset.msg,
            Locale::Zh,
            1003,
        )
        .await
        .unwrap();
        assert!(matches!(
            reset_out,
            SkillOutcome::Reply(Reply::Text { text, .. })
                if text.contains("en") && text.contains("English")
        ));
    }
}
