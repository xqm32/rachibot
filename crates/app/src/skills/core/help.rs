//! Localized interactive & static manual (`/x help`, `/x ?`, `/x help <question>`).

use rb_core::i18n::{Locale, LocaleTable};
use rb_core::media::split_first_word;
use rb_core::{Part, Result};
use rb_store::EntryKind;

use crate::skills::{PromptPatch, SkillContext, SkillOutcome};

struct HelpText {
    doc: &'static str,
    system_prompt: &'static str,
}

static TEXT: LocaleTable<HelpText> = LocaleTable {
    zh: &HelpText {
        doc: include_str!("help_zh.md"),
        system_prompt: "你是 rachibot 的使用向导。严格根据 <reference> 中的完整使用指南简洁、准确、友好地回答用户的问题；如果指南中没有提及某功能，请明确说明并给出最接近的可用命令。请用简体中文回答。",
    },
    en: &HelpText {
        doc: include_str!("help_en.md"),
        system_prompt: "You are the rachibot guide. Answer the user's question concisely, accurately, and strictly using the manual inside <reference>; if something is not supported, state so clearly and suggest the closest command. Reply in English.",
    },
};

/// Returns the static manual markdown for `loc`.
pub const fn help_markdown(loc: Locale) -> &'static str {
    TEXT.get(loc).doc
}

fn parse_help_args(has_raw_tag: bool, raw_arg: &str) -> (bool, String) {
    let trimmed = raw_arg.trim();
    if trimmed.is_empty() {
        return (has_raw_tag, String::new());
    }
    let (first, rest) = split_first_word(trimmed);
    if first.eq_ignore_ascii_case("text") || first.eq_ignore_ascii_case("raw") {
        (true, rest.trim().to_string())
    } else {
        (has_raw_tag, trimmed.to_string())
    }
}

pub(crate) fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    let (force_raw, question) = parse_help_args(ctx.has_tag("raw"), ctx.arg());

    if question.is_empty() && (ctx.inv.name.is_empty() || force_raw) {
        return ctx.reply(txt.doc);
    }

    let route_override = if ctx.inv.name.is_empty() {
        ctx.db()
            .entries()
            .get_arc(EntryKind::Alias, "help")?
            .filter(|s| !s.trim().is_empty())
            .map(|_| "help".to_string())
    } else {
        None
    };

    let instruction = ctx
        .db()
        .entries()
        .get(EntryKind::Prompt, "help")?
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| txt.system_prompt.to_string());

    ctx.prompt(PromptPatch {
        extra_parts: vec![Part::text(format!(
            "<reference>\n{}\n</reference>",
            txt.doc
        ))],
        system_notes: vec![instruction],
        consumed_tags: vec!["text".to_string(), "raw".to_string()],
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
    use crate::skills::{SkillId, TriggerKind};
    use crate::testing::test_runtime;

    #[tokio::test]
    async fn help_renders_localized_manual_for_zh_and_en() {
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
                assert!(!text.to_ascii_lowercase().contains("redis"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
