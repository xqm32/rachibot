//! Bilibili video card & Stage-2 enricher (`bv <bvid|url> [question]`).

use rb_core::i18n::LocaleTable;
use rb_core::media::{collapse_whitespace, truncate_chars};
use rb_core::ui::compact_count;
use rb_core::{DomainError, Part, Result};
use serde::Deserialize;

use crate::skills::net::{BROWSER_UA, percent_encode_component};
use crate::skills::{PromptPatch, SkillContext, SkillOutcome};

const BILIBILI_VIEW_URL: &str = "https://api.bilibili.com/x/web-interface/view";

struct BvText {
    syntax: &'static str,
    api_err: &'static str,
    default_prompt: &'static str,
}

static BV_TEXT: LocaleTable<BvText> = LocaleTable {
    zh: &BvText {
        syntax: "/x bv <BV号或视频链接> [提问]",
        api_err: "获取 B 站视频信息失败",
        default_prompt: "请结合以上 B 站视频标题、UP 主、数据与简介，简明总结视频核心内容与看点。",
    },
    en: &BvText {
        syntax: "/x bv <BV ID or video URL> [question]",
        api_err: "Failed to fetch Bilibili video info",
        default_prompt: "Summarize what this Bilibili video is about based on its title, creator, stats, and description.",
    },
};

#[derive(Deserialize, Default)]
#[serde(default)]
struct BiliResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    code: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    message: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    data: BiliVideo,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BiliVideo {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    bvid: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    title: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    tname: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    desc: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    duration: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    owner: BiliOwner,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    stat: BiliStat,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BiliOwner {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    name: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BiliStat {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    view: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    danmaku: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    favorite: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    coin: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    like: i64,
}

pub(crate) fn find_bvid_span(s: &str) -> Option<(String, usize, usize)> {
    let bytes = s.as_bytes();
    for i in 0..bytes.len().saturating_sub(11) {
        if (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && (bytes[i] == b'B' || bytes[i] == b'b')
            && (bytes[i + 1] == b'V' || bytes[i + 1] == b'v')
            && bytes[i + 2] == b'1'
            && bytes[i + 3..i + 12].iter().all(u8::is_ascii_alphanumeric)
            && (i + 12 == bytes.len() || !bytes[i + 12].is_ascii_alphanumeric())
        {
            return Some((
                format!("BV{}", s.get(i + 2..i + 12).unwrap_or("")),
                i,
                i + 12,
            ));
        }
    }
    None
}

fn strip_matched_bv_span(s: &str, bv_start: usize, bv_end: usize) -> String {
    let bytes = s.as_bytes();
    let mut tok_start = bv_start;
    while tok_start > 0
        && bytes[tok_start - 1].is_ascii()
        && !bytes[tok_start - 1].is_ascii_whitespace()
    {
        tok_start -= 1;
    }
    let mut tok_end = bv_end;
    while tok_end < bytes.len()
        && bytes[tok_end].is_ascii()
        && !bytes[tok_end].is_ascii_whitespace()
    {
        tok_end += 1;
    }
    let tok = s.get(tok_start..tok_end).unwrap_or("");
    let lower_tok = tok.to_ascii_lowercase();
    let (strip_start, strip_end) = if let Some(idx) = lower_tok
        .find("https://")
        .or_else(|| lower_tok.find("http://"))
        && tok_start + idx <= bv_start
    {
        (tok_start + idx, tok_end)
    } else if lower_tok.contains("bilibili.com/") || (bv_start == tok_start && bv_end == tok_end) {
        (tok_start, tok_end)
    } else {
        (bv_start, bv_end)
    };
    let left = s.get(..strip_start).unwrap_or("").trim();
    let right = s.get(strip_end..).unwrap_or("").trim();
    match (left, right) {
        ("", r) => r.to_string(),
        (l, "") => l.to_string(),
        (l, r) => format!("{l} {r}"),
    }
}

fn format_duration_clock(sec: i64) -> String {
    let sec = sec.max(0);
    let (h, m, s) = (sec / 3600, (sec % 3600) / 60, sec % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn extract_bvid_and_prompt(arg: &str, ref_text: &str) -> Option<(String, String)> {
    if let Some((id, s, e)) = find_bvid_span(arg) {
        Some((id, strip_matched_bv_span(arg, s, e)))
    } else if let Some((id, _, _)) = find_bvid_span(ref_text) {
        Some((id, arg.trim().to_string()))
    } else {
        None
    }
}

pub(crate) async fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&BV_TEXT);
    let Some((bvid, prompt)) = extract_bvid_and_prompt(ctx.arg(), &ctx.inv.ref_text) else {
        if !ctx.arg().trim().is_empty()
            && matches!(
                ctx.trigger.token().to_ascii_lowercase().as_str(),
                "bili" | "b站"
            )
        {
            return Ok(SkillOutcome::Pass);
        }
        return Err(ctx.usage(txt.syntax, "/x bv BV1xx411c7mD"));
    };

    let url = format!(
        "{BILIBILI_VIEW_URL}?bvid={}",
        percent_encode_component(&bvid)
    );
    let payload: BiliResp = ctx
        .get_json_with(
            &url,
            &[
                ("User-Agent", BROWSER_UA),
                ("Referer", "https://www.bilibili.com/"),
                ("Accept", "application/json"),
            ],
        )
        .await?;
    if payload.code != 0 || payload.data.bvid.is_empty() {
        let msg = if payload.message.is_empty() {
            txt.api_err.to_string()
        } else {
            payload.message
        };
        return Err(DomainError::not_found(msg));
    }
    let v = payload.data;
    let loc = ctx.locale;

    if ctx.has_tag("card") || (ctx.inv.name.is_empty() && prompt.trim().is_empty()) {
        let mut lines = vec![
            format!("📺 {} ({})", v.title, v.bvid),
            format!(
                "👤 UP: {} · 🏷️ {} · ⏱️ {}",
                v.owner.name,
                v.tname,
                format_duration_clock(v.duration)
            ),
            format!(
                "▶️ {} · 💬 {} · 👍 {} · 🪙 {} · ⭐ {}",
                compact_count(loc, v.stat.view),
                compact_count(loc, v.stat.danmaku),
                compact_count(loc, v.stat.like),
                compact_count(loc, v.stat.coin),
                compact_count(loc, v.stat.favorite),
            ),
        ];
        let desc = collapse_whitespace(&v.desc);
        if !desc.is_empty() && desc != "-" {
            lines.push(truncate_chars(&desc, 140).to_string());
        }
        lines.push(format!("🔗 https://www.bilibili.com/video/{}", v.bvid));
        return ctx.reply(lines.join("\n"));
    }

    let enrich_text = format!(
        "<bilibili-video bvid=\"{}\">\nTitle: {}\nUP: {}\nCategory: {}\nDuration: {}\nStats: views={} danmaku={} likes={} coins={} favorites={}\nDescription: {}\n</bilibili-video>",
        v.bvid,
        v.title,
        v.owner.name,
        v.tname,
        format_duration_clock(v.duration),
        compact_count(loc, v.stat.view),
        compact_count(loc, v.stat.danmaku),
        compact_count(loc, v.stat.like),
        compact_count(loc, v.stat.coin),
        compact_count(loc, v.stat.favorite),
        v.desc.trim()
    );
    let user_prompt = if prompt.trim().is_empty() {
        txt.default_prompt.to_string()
    } else {
        prompt
    };
    ctx.prompt(PromptPatch {
        extra_parts: vec![Part::text(enrich_text)],
        consumed_tags: vec!["card".to_string()],
        msg_override: Some(user_prompt),
        ..Default::default()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn extract_bvid_from_url_and_strip_cleanly() {
        let s = "https://www.bilibili.com/video/BV1xx411c7mD/ 总结这个视频";
        let (id, start, end) = find_bvid_span(s).unwrap();
        assert_eq!(id, "BV1xx411c7mD");
        assert_eq!(strip_matched_bv_span(s, start, end), "总结这个视频");
    }

    #[test]
    fn enforces_left_boundary_and_preserves_spaceless_cjk_question() {
        assert!(find_bvid_span("fooBV1xx411c7mD").is_none());

        let joined = "https://www.bilibili.com/video/BV1xx411c7mD总结一下";
        let (id, start, end) = find_bvid_span(joined).unwrap();
        assert_eq!(id, "BV1xx411c7mD");
        assert_eq!(strip_matched_bv_span(joined, start, end), "总结一下");

        assert_eq!(
            extract_bvid_and_prompt(joined, ""),
            Some(("BV1xx411c7mD".to_string(), "总结一下".to_string()))
        );
        assert_eq!(
            extract_bvid_and_prompt("BV1xx411c7mD总结一下 重点", ""),
            Some(("BV1xx411c7mD".to_string(), "总结一下 重点".to_string()))
        );

        let missing: BiliResp =
            serde_json::from_str(r#"{"code":-404,"message":"啥都木有","data":null}"#).unwrap();
        assert_eq!(missing.code, -404);
        assert_eq!(missing.message, "啥都木有");
        assert_eq!(missing.data.bvid, "");
    }

    #[tokio::test]
    async fn bilibili_prose_passes_while_bare_or_bad_bv_errors() {
        let rt = crate::testing::test_runtime();
        for msg in ["B站 怎么下载视频", "bili 会员值不值得买"] {
            let inv = rb_core::dsl::parse(rb_core::Request {
                msg: msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            let out = crate::skills::dispatch_message(
                &rt,
                &inv,
                &inv.msg,
                rb_core::i18n::Locale::En,
                1_796_947_200,
            )
            .await
            .unwrap();
            assert_eq!(out, crate::skills::SkillOutcome::Pass, "msg={msg}");
        }

        for msg in ["B站", "bv invalid"] {
            let inv = rb_core::dsl::parse(rb_core::Request {
                msg: msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            let err = crate::skills::dispatch_message(
                &rt,
                &inv,
                &inv.msg,
                rb_core::i18n::Locale::En,
                1_796_947_200,
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind(), rb_core::ErrorKind::InvalidInput, "msg={msg}");
        }
    }
}
