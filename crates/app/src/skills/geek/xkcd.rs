//! xkcd comic fetcher & Stage-2 vision explanation (`xkcd [num] [question]`, `#random`, `#image`).

use rb_core::dsl::TagSet;
use rb_core::html::extract_og_image_reader;
use rb_core::i18n::LocaleTable;
use rb_core::{DomainError, ErrorKind, Part, Result};
use rb_store::EntryKind;

use crate::skills::net::percent_encode_component;
use crate::skills::{PromptPatch, SkillContext, SkillOutcome};

const XKCD_BASE_URL: &str = "https://xkcd.com";
const XKCD_RANDOM_URL: &str = "https://c.xkcd.com/random/comic";

struct XkcdText {
    no_image: &'static str,
    explain_instruction: &'static str,
}

static XKCD_TEXT: LocaleTable<XkcdText> = LocaleTable {
    zh: &XkcdText {
        no_image: "未获取到 xkcd 漫画图片",
        explain_instruction: "请用简洁有趣的中文解释这幅 xkcd 漫画的科学/技术/文化梗，并简要回答用户的提问。",
    },
    en: &XkcdText {
        no_image: "Failed to extract xkcd comic image",
        explain_instruction: "Briefly explain the science, tech, or cultural joke behind this xkcd comic and answer the user's question.",
    },
};

pub(crate) async fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&XKCD_TEXT);
    let (first, rest_after_first) = ctx.split_arg();
    let is_num =
        !ctx.has_tag("random") && !first.is_empty() && first.bytes().all(|b| b.is_ascii_digit());
    let (comic, tail) = if is_num {
        (first, rest_after_first.trim().to_string())
    } else {
        ("", ctx.arg().trim().to_string())
    };

    let target = if ctx.has_tag("random") {
        XKCD_RANDOM_URL.to_string()
    } else if !comic.is_empty() {
        format!("{XKCD_BASE_URL}/{}", percent_encode_component(comic))
    } else {
        XKCD_BASE_URL.to_string()
    };

    let bytes = ctx.get_bytes(&target, &[]).await?;
    let img_url = extract_og_image_reader(bytes.as_ref())
        .map_err(|e| DomainError::wrap(ErrorKind::Unavailable, format!("parse xkcd html: {e}"), e))?
        .ok_or_else(|| DomainError::unavailable(txt.no_image))?;

    if ctx.has_tag("image") {
        return ctx.reply(img_url);
    }

    let custom_xkcd = ctx
        .db()
        .entries()
        .get(EntryKind::Prompt, "xkcd")?
        .is_some_and(|v| !v.trim().is_empty());

    let mut patch = PromptPatch {
        extra_parts: vec![Part::File {
            url: img_url,
            media_type: "image".to_string(),
        }],
        consumed_tags: vec!["random".to_string(), "image".to_string()],
        msg_override: Some(tail),
        ..Default::default()
    };
    if custom_xkcd {
        patch.extra_tags = TagSet::from_bare(["xkcd"]);
    } else {
        patch.system_notes.push(txt.explain_instruction.to_string());
        patch.consumed_tags.push("xkcd".to_string());
    }
    ctx.prompt(patch)
}
