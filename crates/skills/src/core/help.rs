//! Localized interactive & auto-generated manual (`/x help`, `/x help <cat|cmd|full|question>`).

use std::fmt::Write as _;

use rb_core::i18n::Locale;
use rb_core::media::split_first_word;
use rb_core::{Part, Result, locale_text};
use rb_store::EntryKind;

use crate::{PromptPatch, SkillCategory, SkillContext, SkillId, SkillOutcome};

locale_text!(TEXT (HelpText) => {
    doc: {
        zh: include_str!("help_zh.md"),
        en: include_str!("help_en.md"),
    },
    overview: {
        zh: "📖 rachibot 使用指南\n\n【10 秒上手】\n• /x/g 总结今天的新闻 — 指定模型别名（默认路由直接 /x 正文）\n• /x/g> 接着上一句继续聊 — 带 > 自动接上对话记忆\n• /x/g#vs:c 对比两种方案 — 同题多模型 PK（可加 #judge:模型 裁判）\n• /x#links https://example.com 总结 — 抓取链接正文后再回答\n\n【命令分类】（共 {total} 个命令）",
        en: "📖 rachibot Guide\n\n[ 10-Second Quick Start ]\n• /x/g summarize today's news — Call a named alias (/x <text> uses default /)\n• /x/g> continue on that — Trailing > attaches recent conversation memory\n• /x/g#vs:c compare these — Multi-model PK (add #judge:model for verdict)\n• /x#links https://example.com summarize — Fetch web/PDF links first\n\n[ Command Categories ] ({total} commands)",
    },
    overview_footer: {
        zh: "💡 下一步：\n• /x help <分类> — 查看分类下的全部命令（如 /x help ops）\n• /x help <命令> — 查看单条命令详情（如 /x help todo）\n• /x help full — 查看完整使用手册\n• /x help <问题> — 直接向 AI 询问用法",
        en: "💡 Next:\n• /x help <category> — List commands in a category (e.g. /x help ops)\n• /x help <command> — Inspect one command (e.g. /x help todo)\n• /x help full — View the full reference manual\n• /x help <question> — Ask AI how to do something",
    },
    cat_header: { zh: "📂 {label}（{slug}）", en: "📂 {label} ({slug})" },
    triggers_label: { zh: "触发词", en: "Triggers" },
    tags_label: { zh: "标签", en: "Tags" },
    flags_label: { zh: "开关", en: "Flags" },
    prefixed_label: { zh: "支持带 /模型 前缀 enrich", en: "Supports /model prefix" },
    yes: { zh: "是", en: "yes" },
    no: { zh: "否", en: "no" },
    unit_count: { zh: "项", en: "items" },
    dir_header: { zh: "【命令目录（自动生成）】", en: "[ Command Directory (auto-generated) ]" },
    system_prompt: {
        zh: "你是 rachibot 的使用向导。严格根据 <reference> 中的完整使用指南简洁、准确、友好地回答用户的问题；如果指南中没有提及某功能，请明确说明并给出最接近的可用命令。请用简体中文回答。",
        en: "You are the rachibot guide. Answer the user's question concisely, accurately, and strictly using the manual inside <reference>; if something is not supported, state so clearly and suggest the closest command. Reply in English.",
    },
});

fn render_overview(loc: Locale, txt: &HelpText) -> String {
    let mut out = rb_core::i18n::render_fmt(txt.overview, &[("total", &SkillId::ALL.len())]);
    out.push('\n');
    for &cat in SkillCategory::ALL {
        let count = SkillId::ALL.iter().filter(|s| s.category() == cat).count();
        let _ = writeln!(
            out,
            "• {:<7} — {} ({count} {})",
            cat.slug(),
            cat.label(loc),
            txt.unit_count
        );
    }
    out.push('\n');
    out.push_str(txt.overview_footer);
    out
}

fn render_category_help(cat: SkillCategory, loc: Locale, txt: &HelpText) -> String {
    let mut out = rb_core::i18n::render(
        txt.cat_header,
        &[("label", cat.label(loc)), ("slug", cat.slug())],
    );
    for &skill in SkillId::ALL {
        if skill.category() != cat {
            continue;
        }
        let triggers = skill.triggers().join(" / ");
        let hint = skill.usage_hint();
        if hint.is_empty() {
            let _ = write!(out, "\n• /x {triggers} — {}", skill.summary(loc));
        } else {
            let _ = write!(out, "\n• /x {triggers} {hint} — {}", skill.summary(loc));
        }
    }
    out
}

fn render_full_manual(loc: Locale, txt: &HelpText) -> String {
    let mut out = String::with_capacity(txt.doc.len() + 3072);
    out.push_str(txt.doc.trim_end());
    out.push_str("\n\n");
    out.push_str(txt.dir_header);
    for &cat in SkillCategory::ALL {
        out.push_str("\n\n");
        out.push_str(&render_category_help(cat, loc, txt));
    }
    out
}

fn render_skill_detail(skill: SkillId, loc: Locale, txt: &HelpText) -> String {
    let cat = skill.category();
    let mut out = format!(
        "🔹 /x {} [{} · {}]\n{}",
        skill.name(),
        cat.label(loc),
        cat.slug(),
        skill.summary(loc)
    );
    let colon = if matches!(loc, Locale::Zh) {
        "："
    } else {
        ": "
    };
    let trigs: Vec<String> = skill.triggers().iter().map(|t| format!("/x {t}")).collect();
    if !trigs.is_empty() {
        let _ = write!(
            out,
            "\n• {}{colon}{}",
            txt.triggers_label,
            trigs.join(" · ")
        );
    }
    if !skill.usage_hint().is_empty() {
        let _ = write!(out, " {}", skill.usage_hint());
    }
    if !skill.tags().is_empty() {
        let tags: Vec<String> = skill.tags().iter().map(|t| format!("#{t}")).collect();
        let _ = write!(out, "\n• {}{colon}{}", txt.tags_label, tags.join(" · "));
    }
    if !skill.flags().is_empty() {
        let flags: Vec<String> = skill.flags().iter().map(|f| format!("#{f}")).collect();
        let _ = write!(out, "\n• {}{colon}{}", txt.flags_label, flags.join(" · "));
    }
    let prefixed = if skill.supports_prefixed_model() {
        txt.yes
    } else {
        txt.no
    };
    let _ = write!(out, "\n• {}{colon}{prefixed}", txt.prefixed_label);
    out
}

fn parse_help_args(has_raw_tag: bool, raw_arg: &str) -> (bool, String) {
    let trimmed = raw_arg.trim();
    if trimmed.is_empty() {
        return (has_raw_tag, String::new());
    }
    let (first, rest) = split_first_word(trimmed);
    if rest.trim().is_empty()
        && (first.eq_ignore_ascii_case("text") || first.eq_ignore_ascii_case("raw"))
    {
        (true, String::new())
    } else {
        (has_raw_tag, trimmed.to_string())
    }
}

pub(crate) async fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    let (force_raw, question) = parse_help_args(ctx.has_tag("raw"), ctx.arg());

    if question.is_empty() && (force_raw || ctx.has_tag("full")) {
        return ctx.reply(render_full_manual(ctx.locale, txt));
    }

    if question.is_empty() && ctx.inv.ref_text.trim().is_empty() {
        return ctx.reply(render_overview(ctx.locale, txt));
    }

    if !force_raw && ctx.inv.name.is_empty() {
        let (first, rest) = split_first_word(&question);
        if rest.trim().is_empty() {
            if first.eq_ignore_ascii_case("full") || first.eq_ignore_ascii_case("all") {
                return ctx.reply(render_full_manual(ctx.locale, txt));
            }
            if let Some(cat) = SkillCategory::parse(first) {
                return ctx.reply(render_category_help(cat, ctx.locale, txt));
            }
            if let Some(skill) = SkillId::from_trigger(first).or_else(|| SkillId::from_tag(first)) {
                return ctx.reply(render_skill_detail(skill, ctx.locale, txt));
            }
        }
    }

    let check_alias = ctx.inv.name.is_empty();
    let (has_help_alias, custom_prompt) = ctx
        .db()
        .read(move |db| {
            let has_alias = check_alias && db.entries().has_non_empty(EntryKind::Alias, "help")?;
            let prompt = db
                .entries()
                .get(EntryKind::Prompt, "help")?
                .filter(|s| !s.trim().is_empty());
            Ok((has_alias, prompt))
        })
        .await?;

    let route_override = has_help_alias.then(|| "help".to_string());
    let instruction = custom_prompt.unwrap_or_else(|| txt.system_prompt.to_string());
    let full_doc = render_full_manual(ctx.locale, txt);

    ctx.prompt(PromptPatch {
        extra_parts: vec![Part::text(format!("<reference>\n{full_doc}\n</reference>"))],
        system_notes: vec![instruction],
        consumed_tags: vec!["text".to_string(), "raw".to_string(), "full".to_string()],
        route_override,
        msg_override: Some(question),
        skip_context: true,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use rb_core::dsl::parse;
    use rb_core::{Reply, Request};

    use super::*;

    async fn run_help(
        rt: &rb_infra::Runtime,
        msg: &str,
        ref_text: &str,
        word: &str,
        arg: &str,
        loc: Locale,
    ) -> SkillOutcome {
        let inv = parse(Request {
            msg: msg.to_string(),
            ref_text: ref_text.to_string(),
            ..Default::default()
        })
        .unwrap();
        SkillId::Help
            .run(SkillContext::for_test(rt, &inv, word, arg, loc, 1000))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn help_renders_overview_categories_details_and_full_manual() {
        let rt = crate::context::test_rt();

        match run_help(&rt, "help", "", "help", "", Locale::Zh).await {
            SkillOutcome::Reply(Reply::Text { text, .. }) => {
                assert!(text.contains("使用指南"));
                assert!(text.contains("ops"));
                assert!(!text.to_ascii_lowercase().contains("redis"));
            }
            other => panic!("unexpected {other:?}"),
        }

        match run_help(&rt, "#en ?", "", "?", "", Locale::En).await {
            SkillOutcome::Reply(Reply::Text { text, .. }) => {
                assert!(text.contains("rachibot Guide"));
                assert!(text.contains("/x help full"));
            }
            other => panic!("unexpected {other:?}"),
        }

        assert!(matches!(
            run_help(&rt, "help", "", "help", "ops", Locale::Zh).await,
            SkillOutcome::Reply(Reply::Text { text, .. })
                if text.contains("/x status") && text.contains("/x models")
        ));

        assert!(matches!(
            run_help(&rt, "#en ?", "", "help", "ls", Locale::En).await,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("/x ls")
        ));

        for arg in ["full", "raw"] {
            assert!(matches!(
                run_help(&rt, "#en ?", "", "help", arg, Locale::En).await,
                SkillOutcome::Reply(Reply::Text { text, .. })
                    if text.contains("rachibot Guide") && text.contains("/x status")
            ));
        }

        assert!(matches!(
            run_help(
                &rt,
                "help",
                "",
                "help",
                "how to set a model alias",
                Locale::En
            )
            .await,
            SkillOutcome::Prompt(_)
        ));

        match run_help(&rt, "#en ?", "", "help", "raw JSON", Locale::En).await {
            SkillOutcome::Prompt(p) => assert_eq!(p.msg_override.as_deref(), Some("raw JSON")),
            other => panic!("unexpected {other:?}"),
        }

        assert!(matches!(
            run_help(&rt, "/g help", "", "help", "", Locale::En).await,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("rachibot Guide")
        ));

        assert!(matches!(
            run_help(&rt, "#full help", "some quoted message", "help", "", Locale::En).await,
            SkillOutcome::Reply(Reply::Text { text, .. })
                if text.contains("rachibot Guide") && text.contains("/x status")
        ));
    }

    #[test]
    fn help_detail_renders_flags_for_all_flagged_skills() {
        let txt_en = TEXT.get(Locale::En);
        let txt_zh = TEXT.get(Locale::Zh);
        let mut saw_flagged = false;
        for &skill in SkillId::ALL {
            if skill.flags().is_empty() {
                continue;
            }
            saw_flagged = true;
            let detail_en = render_skill_detail(skill, Locale::En, txt_en);
            let detail_zh = render_skill_detail(skill, Locale::Zh, txt_zh);
            for flag in skill.flags() {
                assert!(
                    detail_en.contains(&format!("#{flag}")),
                    "missing flag #{flag} in EN help for {}",
                    skill.name()
                );
                assert!(
                    detail_zh.contains(&format!("#{flag}")),
                    "missing flag #{flag} in ZH help for {}",
                    skill.name()
                );
            }
        }
        assert!(saw_flagged, "expected at least one skill declaring flags");
    }
}
