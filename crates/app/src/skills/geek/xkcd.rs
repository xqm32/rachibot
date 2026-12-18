//! xkcd comic fetcher & Stage-2 vision explanation (`xkcd [num] [question]`, `#random`, `#image`, `#card`).

use std::fmt::Write as _;
use std::path::Path;

use rb_core::dsl::TagSet;
use rb_core::i18n::{self, LocaleTable};
use rb_core::media::random_usize;
use rb_core::{DomainError, ErrorKind, Part, Result};
use rb_store::EntryKind;
use serde::Deserialize;

use crate::skills::net::APP_UA;
use crate::skills::{PromptPatch, SkillContext, SkillOutcome};

const XKCD_LATEST_JSON_URL: &str = "https://xkcd.com/info.0.json";
const XKCD_BASE_URL: &str = "https://xkcd.com";

struct XkcdText {
    not_found: &'static str,
    no_image: &'static str,
    explain_instruction: &'static str,
    default_prompt: &'static str,
}

static XKCD_TEXT: LocaleTable<XkcdText> = LocaleTable {
    zh: &XkcdText {
        not_found: "未找到 xkcd 第 {num} 期漫画",
        no_image: "未获取到 xkcd 漫画图片",
        explain_instruction: "请用简洁有趣的中文解释这幅 xkcd 漫画的科学/技术/文化梗，并简要回答用户的提问。",
        default_prompt: "请解释这幅 xkcd 漫画的梗与背景含义。",
    },
    en: &XkcdText {
        not_found: "xkcd comic #{num} not found",
        no_image: "Failed to extract xkcd comic image",
        explain_instruction: "Briefly explain the science, tech, or cultural joke behind this xkcd comic and answer the user's question.",
        default_prompt: "Explain this xkcd comic and its punchline.",
    },
};

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct XkcdComic {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    num: u64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    title: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    safe_title: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    alt: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    img: String,
}

impl XkcdComic {
    fn display_title(&self) -> &str {
        let t = self.safe_title.trim();
        if t.is_empty() { self.title.trim() } else { t }
    }
}

fn xkcd_image_mime(url: &str) -> &'static str {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    match Path::new(path).extension().and_then(|e| e.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") => {
            "image/jpeg"
        }
        Some(ext) if ext.eq_ignore_ascii_case("gif") => "image/gif",
        Some(ext) if ext.eq_ignore_ascii_case("webp") => "image/webp",
        _ => "image/png",
    }
}

fn format_card_caption(comic: &XkcdComic) -> String {
    let title = comic.display_title();
    let mut caption = format!("xkcd #{}: {title}", comic.num);
    let alt = comic.alt.trim();
    if !alt.is_empty() {
        caption.push_str("\n💬 ");
        caption.push_str(alt);
    }
    if comic.num > 0 {
        let _ = write!(caption, "\n🔗 {XKCD_BASE_URL}/{}/", comic.num);
    }
    caption
}

async fn fetch_xkcd_json(ctx: SkillContext<'_>, url: &str) -> Result<XkcdComic> {
    ctx.get_json_with(
        url,
        &[("Accept", "application/json"), ("User-Agent", APP_UA)],
    )
    .await
}

pub(crate) async fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&XKCD_TEXT);
    let (first, rest_after_first) = ctx.split_arg();
    let is_random = ctx.has_tag("random");
    let parsed_num = if !is_random && !first.is_empty() && first.bytes().all(|b| b.is_ascii_digit())
    {
        let Some(n) = first.parse::<u64>().ok().filter(|&n| n >= 1) else {
            return Err(DomainError::not_found(i18n::render(
                txt.not_found,
                &[("num", first)],
            )));
        };
        Some(n)
    } else {
        None
    };
    let (comic_num, tail) = if let Some(num) = parsed_num {
        (Some(num), rest_after_first.trim().to_string())
    } else {
        (None, ctx.arg().trim().to_string())
    };

    let comic = if is_random {
        let latest = fetch_xkcd_json(ctx, XKCD_LATEST_JSON_URL).await?;
        let max_num = latest.num.max(1);
        let mut pick = (random_usize(usize::try_from(max_num).unwrap_or(usize::MAX)) as u64) + 1;
        if pick == 404 && max_num > 1 {
            pick = 403;
        }
        if pick == latest.num || max_num == 1 {
            latest
        } else {
            let url = format!("{XKCD_BASE_URL}/{pick}/info.0.json");
            fetch_xkcd_json(ctx, &url).await?
        }
    } else if let Some(num) = comic_num {
        if num == 404 {
            return Err(DomainError::not_found(i18n::render(
                txt.not_found,
                &[("num", "404")],
            )));
        }
        let url = format!("{XKCD_BASE_URL}/{num}/info.0.json");
        match fetch_xkcd_json(ctx, &url).await {
            Ok(c) => c,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(DomainError::not_found(i18n::render(
                    txt.not_found,
                    &[("num", &num.to_string())],
                )));
            }
            Err(e) => return Err(e),
        }
    } else {
        fetch_xkcd_json(ctx, XKCD_LATEST_JSON_URL).await?
    };

    let img_url = comic.img.trim().to_string();
    if img_url.is_empty() {
        return Err(DomainError::unavailable(txt.no_image));
    }

    if ctx.has_tag("image") {
        return ctx.reply(img_url);
    }

    if ctx.has_tag("card") || (ctx.inv.name.is_empty() && tail.is_empty()) {
        let caption = format_card_caption(&comic);
        return ctx.reply_images(vec![img_url], caption);
    }

    let custom_xkcd = ctx
        .db()
        .read(|db| db.entries().has_non_empty(EntryKind::Prompt, "xkcd"))
        .await?;
    let media_type = xkcd_image_mime(&img_url).to_string();
    let meta_xml = format!(
        "<xkcd num=\"{}\" title=\"{}\">\nAlt text: {}\n</xkcd>",
        comic.num,
        comic.display_title(),
        comic.alt.trim()
    );
    let user_msg = if tail.is_empty() {
        txt.default_prompt.to_string()
    } else {
        tail
    };

    let mut patch = PromptPatch {
        extra_parts: vec![
            Part::text(meta_xml),
            Part::File {
                url: img_url,
                media_type,
            },
        ],
        consumed_tags: vec![
            "random".to_string(),
            "image".to_string(),
            "card".to_string(),
        ],
        msg_override: Some(user_msg),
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{XkcdComic, format_card_caption, xkcd_image_mime};

    #[test]
    fn decodes_xkcd_json_formats_caption_and_infers_mime() {
        let raw = r#"{
            "num": 327,
            "safe_title": "Exploits of a Mom",
            "title": "Exploits of a Mom",
            "alt": "Her daughter is named Help I'm trapped in a driver's license factory.",
            "img": "https://imgs.xkcd.com/comics/exploits_of_a_mom.png"
        }"#;
        let comic: XkcdComic = serde_json::from_str(raw).unwrap();
        let caption = format_card_caption(&comic);
        assert!(caption.contains("xkcd #327: Exploits of a Mom"));
        assert!(caption.contains("driver's license factory"));
        assert!(caption.contains("https://xkcd.com/327/"));
        assert_eq!(xkcd_image_mime(&comic.img), "image/png");
        assert_eq!(
            xkcd_image_mime("https://imgs.xkcd.com/comics/foo.jpg?v=1"),
            "image/jpeg"
        );
        assert_eq!(
            xkcd_image_mime("https://imgs.xkcd.com/comics/anim.gif"),
            "image/gif"
        );

        let nulled: XkcdComic = serde_json::from_str(
            r#"{"num":null,"title":null,"safe_title":null,"alt":null,"img":null}"#,
        )
        .unwrap();
        assert_eq!(nulled.num, 0);
        assert_eq!(nulled.display_title(), "");
    }

    #[tokio::test]
    async fn zero_and_overflow_comic_ids_return_not_found() {
        let rt = crate::testing::test_runtime();
        for num in ["0", "000", "99999999999999999999999999"] {
            let inv = rb_core::dsl::parse(rb_core::Request {
                msg: format!("xkcd {num}"),
                ..Default::default()
            })
            .unwrap();
            let err = crate::skills::dispatch_message(
                &rt,
                &inv,
                &inv.msg,
                rb_core::i18n::Locale::En,
                1000,
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind(), rb_core::ErrorKind::NotFound, "num={num}");
        }
    }
}
