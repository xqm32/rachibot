//! Localized interactive & static manual (`/x help`, `/x help <cat|cmd|full|question>`).

use std::fmt::Write as _;

use rb_core::i18n::{Locale, LocaleTable};
use rb_core::media::split_first_word;
use rb_core::{Part, Result};
use rb_store::EntryKind;

use crate::skills::{PromptPatch, SkillCategory, SkillContext, SkillId, SkillOutcome};

struct HelpText {
    doc: &'static str,
    overview: &'static str,
    overview_footer: &'static str,
    cat_header: &'static str,
    triggers_label: &'static str,
    tags_label: &'static str,
    prefixed_label: &'static str,
    yes: &'static str,
    no: &'static str,
    unit_count: &'static str,
    system_prompt: &'static str,
}

static TEXT: LocaleTable<HelpText> = LocaleTable {
    zh: &HelpText {
        doc: include_str!("help_zh.md"),
        overview: "📖 rachibot 使用指南\n\n【10 秒上手】\n• /x/g 总结今天的新闻 — 指定模型别名（默认路由直接 /x 正文）\n• /x/g> 接着上一句继续聊 — 带 > 自动接上对话记忆\n• /x/g#vs:c 对比两种方案 — 同题多模型 PK（可加 #judge:模型 裁判）\n• /x#links https://example.com 总结 — 抓取链接正文后再回答\n\n【命令分类】（共 {total} 个命令）",
        overview_footer: "💡 下一步：\n• /x help <分类> — 查看分类下的全部命令（如 /x help ops）\n• /x help <命令> — 查看单条命令详情（如 /x help todo）\n• /x help full — 查看完整使用手册\n• /x help <问题> — 直接向 AI 询问用法",
        cat_header: "📂 {label}（{slug}）",
        triggers_label: "触发词",
        tags_label: "标签",
        prefixed_label: "支持带 /模型 前缀 enrich",
        yes: "是",
        no: "否",
        unit_count: "项",
        system_prompt: "你是 rachibot 的使用向导。严格根据 <reference> 中的完整使用指南简洁、准确、友好地回答用户的问题；如果指南中没有提及某功能，请明确说明并给出最接近的可用命令。请用简体中文回答。",
    },
    en: &HelpText {
        doc: include_str!("help_en.md"),
        overview: "📖 rachibot Guide\n\n[ 10-Second Quick Start ]\n• /x/g summarize today's news — Call a named alias (/x <text> uses default /)\n• /x/g> continue on that — Trailing > attaches recent conversation memory\n• /x/g#vs:c compare these — Multi-model PK (add #judge:model for verdict)\n• /x#links https://example.com summarize — Fetch web/PDF links first\n\n[ Command Categories ] ({total} commands)",
        overview_footer: "💡 Next:\n• /x help <category> — List commands in a category (e.g. /x help ops)\n• /x help <command> — Inspect one command (e.g. /x help todo)\n• /x help full — View the full reference manual\n• /x help <question> — Ask AI how to do something",
        cat_header: "📂 {label} ({slug})",
        triggers_label: "Triggers",
        tags_label: "Tags",
        prefixed_label: "Supports /model prefix",
        yes: "yes",
        no: "no",
        unit_count: "items",
        system_prompt: "You are the rachibot guide. Answer the user's question concisely, accurately, and strictly using the manual inside <reference>; if something is not supported, state so clearly and suggest the closest command. Reply in English.",
    },
};

fn render_overview(loc: Locale, txt: &HelpText) -> String {
    let total_s = SkillId::ALL.len().to_string();
    let mut out = rb_core::i18n::render(txt.overview, &[("total", &total_s)]);
    out.push('\n');
    for &cat in SkillCategory::ALL {
        let count = SkillId::ALL.iter().filter(|s| s.category() == cat).count();
        let _ = writeln!(
            out,
            "• {:<7} — {} ({} {})",
            cat.slug(),
            cat.label(loc),
            count,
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
        let _ = write!(out, "\n• /x {triggers} — {}", skill.summary(loc));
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
    if !skill.tags().is_empty() {
        let tags: Vec<String> = skill.tags().iter().map(|t| format!("#{t}")).collect();
        let _ = write!(out, "\n• {}{colon}{}", txt.tags_label, tags.join(" · "));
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
        return ctx.reply(txt.doc);
    }

    if question.is_empty() && ctx.inv.ref_text.trim().is_empty() {
        return ctx.reply(render_overview(ctx.locale, txt));
    }

    if !force_raw && ctx.inv.name.is_empty() {
        let (first, rest) = split_first_word(&question);
        if rest.trim().is_empty() {
            if first.eq_ignore_ascii_case("full") || first.eq_ignore_ascii_case("all") {
                return ctx.reply(txt.doc);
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

    ctx.prompt(PromptPatch {
        extra_parts: vec![Part::text(format!(
            "<reference>\n{}\n</reference>",
            txt.doc
        ))],
        system_notes: vec![instruction],
        consumed_tags: vec!["text".to_string(), "raw".to_string(), "full".to_string()],
        route_override,
        msg_override: Some(question),
        skip_context: true,
        ..Default::default()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rb_core::dsl::parse;
    use rb_core::{Reply, Request};

    use super::*;
    use crate::skills::TriggerKind;
    use crate::testing::test_runtime;

    #[tokio::test]
    async fn help_renders_overview_categories_details_and_full_manual() {
        let rt = test_runtime();
        let inv_zh = parse(Request {
            msg: "help".to_string(),
            ..Default::default()
        })
        .unwrap();
        let out_zh = SkillId::Help
            .run(SkillContext {
                rt: &rt,
                inv: &inv_zh,
                trigger: TriggerKind::Command {
                    word: "help",
                    arg: "",
                },
                locale: Locale::Zh,
                now_unix: 1000,
            })
            .await
            .unwrap();
        match out_zh {
            SkillOutcome::Reply(Reply::Text { text, .. }) => {
                assert!(text.contains("使用指南"));
                assert!(text.contains("ops"));
                assert!(!text.to_ascii_lowercase().contains("redis"));
            }
            other => panic!("unexpected {other:?}"),
        }

        let inv_en = parse(Request {
            msg: "#en ?".to_string(),
            ..Default::default()
        })
        .unwrap();
        let out_en = SkillId::Help
            .run(SkillContext {
                rt: &rt,
                inv: &inv_en,
                trigger: TriggerKind::Command { word: "?", arg: "" },
                locale: Locale::En,
                now_unix: 1000,
            })
            .await
            .unwrap();
        match out_en {
            SkillOutcome::Reply(Reply::Text { text, .. }) => {
                assert!(text.contains("rachibot Guide"));
                assert!(text.contains("/x help full"));
            }
            other => panic!("unexpected {other:?}"),
        }

        let cat_ops = SkillId::Help
            .run(SkillContext {
                rt: &rt,
                inv: &inv_zh,
                trigger: TriggerKind::Command {
                    word: "help",
                    arg: "ops",
                },
                locale: Locale::Zh,
                now_unix: 1000,
            })
            .await
            .unwrap();
        assert!(matches!(
            cat_ops,
            SkillOutcome::Reply(Reply::Text { text, .. })
                if text.contains("/x status") && text.contains("/x models")
        ));

        let detail_ls = SkillId::Help
            .run(SkillContext {
                rt: &rt,
                inv: &inv_en,
                trigger: TriggerKind::Command {
                    word: "help",
                    arg: "ls",
                },
                locale: Locale::En,
                now_unix: 1000,
            })
            .await
            .unwrap();
        assert!(matches!(
            detail_ls,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("/x ls")
        ));

        let full_en = SkillId::Help
            .run(SkillContext {
                rt: &rt,
                inv: &inv_en,
                trigger: TriggerKind::Command {
                    word: "help",
                    arg: "full",
                },
                locale: Locale::En,
                now_unix: 1000,
            })
            .await
            .unwrap();
        assert!(matches!(
            full_en,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("rachibot Guide") && text.contains("/x status")
        ));

        let ai_q = SkillId::Help
            .run(SkillContext {
                rt: &rt,
                inv: &inv_zh,
                trigger: TriggerKind::Command {
                    word: "help",
                    arg: "how to set a model alias",
                },
                locale: Locale::En,
                now_unix: 1000,
            })
            .await
            .unwrap();
        assert!(matches!(ai_q, SkillOutcome::Prompt(_)));

        let raw_q = SkillId::Help
            .run(SkillContext {
                rt: &rt,
                inv: &inv_en,
                trigger: TriggerKind::Command {
                    word: "help",
                    arg: "raw JSON",
                },
                locale: Locale::En,
                now_unix: 1000,
            })
            .await
            .unwrap();
        match raw_q {
            SkillOutcome::Prompt(p) => assert_eq!(p.msg_override.as_deref(), Some("raw JSON")),
            other => panic!("unexpected {other:?}"),
        }

        let raw_only = SkillId::Help
            .run(SkillContext {
                rt: &rt,
                inv: &inv_en,
                trigger: TriggerKind::Command {
                    word: "help",
                    arg: "raw",
                },
                locale: Locale::En,
                now_unix: 1000,
            })
            .await
            .unwrap();
        assert!(matches!(
            raw_only,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("rachibot Guide") && text.contains("/x status")
        ));

        let inv_prefixed = parse(Request {
            msg: "/g help".to_string(),
            ..Default::default()
        })
        .unwrap();
        let prefixed_empty = SkillId::Help
            .run(SkillContext {
                rt: &rt,
                inv: &inv_prefixed,
                trigger: TriggerKind::Command {
                    word: "help",
                    arg: "",
                },
                locale: Locale::En,
                now_unix: 1000,
            })
            .await
            .unwrap();
        assert!(matches!(
            prefixed_empty,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("rachibot Guide")
        ));

        let inv_full_with_ref = parse(Request {
            msg: "#full help".to_string(),
            ref_text: "some quoted message".to_string(),
            ..Default::default()
        })
        .unwrap();
        let full_with_ref = SkillId::Help
            .run(SkillContext {
                rt: &rt,
                inv: &inv_full_with_ref,
                trigger: TriggerKind::Command {
                    word: "help",
                    arg: "",
                },
                locale: Locale::En,
                now_unix: 1000,
            })
            .await
            .unwrap();
        assert!(matches!(
            full_with_ref,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("rachibot Guide") && text.contains("/x status")
        ));
    }
}
