//! Basic utility skills (`ping`, `echo`, `tags`, `labels`, `snapshot`, `lang`).

use rb_core::i18n::Locale;
use rb_core::media::truncate_chars;
use rb_core::{Result, locale_text};

use crate::{SkillContext, SkillOutcome};

locale_text!(TEXT => {
    echo_usage: {
        zh: "/x echo <内容>（支持 #ref / #image）",
        en: "/x echo <text> (supports #ref / #image)",
    },
    tags_empty: { zh: "📭 当前消息未携带任何标签", en: "📭 No tags on this message" },
    lang_status: {
        zh: "🌐 当前语言：{code}（默认 {default}）\n切换：/x lang zh | /x lang en | /x lang reset\n单次覆盖：/x#<lang>",
        en: "🌐 Current language: {code} (default {default})\nSwitch: /x lang zh | /x lang en | /x lang reset\nOne-off override: /x#<lang>",
    },
    lang_reset: {
        zh: "🌐 已恢复默认语言：{code}（{name}）",
        en: "🌐 Language reset to default: {code} ({name})",
    },
    lang_switched: {
        zh: "🌐 已切换当前会话语言为：{code}（{name}）",
        en: "🌐 Language switched to: {code} ({name})",
    },
});

#[allow(
    clippy::unnecessary_wraps,
    reason = "define_skills! sync handler signature returns Result<SkillOutcome>"
)]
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
                rb_core::Part::File(file) if !file.url.is_empty() => {
                    let url = &file.url;
                    return ctx.reply(url.clone());
                }
                rb_core::Part::InlineFile(file) => {
                    let media_type = &file.media_type;
                    let data = &file.data;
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

#[allow(
    clippy::unnecessary_wraps,
    reason = "define_skills! sync handler signature returns Result<SkillOutcome>"
)]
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

#[allow(
    clippy::unnecessary_wraps,
    reason = "define_skills! sync handler signature returns Result<SkillOutcome>"
)]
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

#[allow(
    clippy::unnecessary_wraps,
    reason = "define_skills! sync handler signature returns Result<SkillOutcome>"
)]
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
        return ctx.reply(ctx.render(
            txt.lang_status,
            &[
                ("code", ctx.locale.as_str()),
                ("default", ctx.surface().default_locale().as_str()),
            ],
        ));
    }

    let qq = ctx.inv.qq.clone();
    let group = ctx.inv.group.clone();
    let pref_scope = ctx.scope().pref_scope().to_string();
    let default_loc = ctx.surface().default_locale();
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
                    .unwrap_or(default_loc))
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
mod tests {
    use rb_core::dsl::parse;
    use rb_core::{Reply, Request};
    use rb_store::UserPref;

    use super::*;
    use crate::dispatch_message;

    async fn run_msg(rt: &rb_infra::Runtime, req: Request, loc: Locale, now: i64) -> SkillOutcome {
        let inv = parse(req).unwrap();
        let pref = UserPref::default();
        dispatch_message(rt, &inv, &pref, &inv.msg, loc, now)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn labels_lang_and_snapshot_work_in_both_locales() {
        let rt = crate::context::test_rt();
        let req = |qq: &str, group: &str, msg: &str| Request {
            qq: qq.to_string(),
            group: group.to_string(),
            msg: msg.to_string(),
            ..Default::default()
        };

        assert_eq!(
            run_msg(&rt, req("u1", "g1", "#en labels"), Locale::En, 1000).await,
            SkillOutcome::Reply(Reply::text("en"))
        );
        assert_eq!(
            run_msg(&rt, req("u1", "g1", "labels"), Locale::Zh, 1000).await,
            SkillOutcome::Reply(Reply::text("📭 当前消息未携带任何标签"))
        );
        assert!(matches!(
            run_msg(&rt, req("u1", "g1", "lang en"), Locale::Zh, 1000).await,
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
        let snap = run_msg(
            &rt,
            Request {
                ref_text: "quoted".to_string(),
                ..req("u1", "g1", "snapshot")
            },
            Locale::Zh,
            1000,
        )
        .await;
        assert!(matches!(snap, SkillOutcome::Reply(Reply::Json(v)) if v["ref"] == "quoted"));
        let echo_img = run_msg(
            &rt,
            Request {
                image_data: Some(bytes::Bytes::from_static(b"png!")),
                image_mime: Some("image/png".to_string()),
                ..req("u1", "g1", "#image echo")
            },
            Locale::En,
            1000,
        )
        .await;
        assert_eq!(
            echo_img,
            SkillOutcome::Reply(Reply::text("image/png (4 bytes)"))
        );

        run_msg(&rt, req("u_inh", "", "lang en"), Locale::Zh, 1001).await;
        run_msg(&rt, req("u_inh", "g_inh", "lang zh"), Locale::En, 1002).await;
        let reset_out = run_msg(&rt, req("u_inh", "g_inh", "lang reset"), Locale::Zh, 1003).await;
        assert!(matches!(
            reset_out,
            SkillOutcome::Reply(Reply::Text { text, .. })
                if text.contains("en") && text.contains("English")
        ));

        let dc_req = Request {
            qq: "u_dc_reset".to_string(),
            group: "g_dc_reset".to_string(),
            surface: rb_core::Surface::Discord,
            msg: "lang reset".to_string(),
            ..Default::default()
        };
        let dc_reset = run_msg(&rt, dc_req, Locale::Zh, 1004).await;
        assert!(matches!(
            dc_reset,
            SkillOutcome::Reply(Reply::Text { text, .. })
                if text.contains("en") && text.contains("English")
        ));
    }
}
