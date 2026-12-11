//! Memos creation and background status polling skills (`/x memo`, `/xm`).

use rb_core::Result;
use rb_core::dsl::extract_urls;
use rb_core::i18n::{LocaleTable, is_memo_pending};
use url::Url;

use crate::infra::http::service_not_configured;
use crate::skills::{SkillContext, SkillOutcome};

struct MemoText {
    usage: &'static str,
    example: &'static str,
    poll_usage: &'static str,
    still_pending: &'static str,
}

static TEXT: LocaleTable<MemoText> = LocaleTable {
    zh: &MemoText {
        usage: "/x memo <内容>（或回复消息 / Memos 链接发 /x memo）",
        example: "/x memo 明天记得更新依赖",
        poll_usage: "回复一条 Memos 链接发送 /xm（或 /x#now m 立即拉取）",
        still_pending: "⏳ 任务仍在后台生成中，稍后回复链接发 /xm 查看，或加 #now 强制拉取：\n{url}",
    },
    en: &MemoText {
        usage: "/x memo <text> (or reply to a message / Memos link)",
        example: "/x memo Upgrade dependencies tomorrow",
        poll_usage: "Reply to a Memos link with /xm (or /x#now m to fetch immediately)",
        still_pending: "⏳ Response is still generating in the background; reply with /xm shortly or pass #now:\n{url}",
    },
};

/// Extracts a validated `"memos/<id>"` resource name from `raw_ref` if its host matches `base_url`.
pub fn parse_memo_ref_path(raw_ref: &str, base_url: &str) -> Option<String> {
    let base = Url::parse(base_url.trim()).ok()?;
    let base_host = base.host_str()?;
    let trimmed = raw_ref.trim();
    if let Some(name) = match_memo_url(trimmed, base_host) {
        return Some(name);
    }
    for candidate in extract_urls(raw_ref, "") {
        if let Some(name) = match_memo_url(&candidate, base_host) {
            return Some(name);
        }
    }
    None
}

fn match_memo_url(raw_url: &str, memos_host: &str) -> Option<String> {
    let link = Url::parse(raw_url.trim()).ok()?;
    let host = link.host_str()?;
    if !host.eq_ignore_ascii_case(memos_host) {
        return None;
    }
    let trimmed = link.path().trim_matches('/');
    let rest = trimmed.strip_prefix("memos/")?;
    if rest.is_empty() || rest == "." || rest == ".." || rest.contains('/') {
        return None;
    }
    Some(format!("memos/{rest}"))
}

async fn check_memo_status(
    ctx: SkillContext<'_>,
    txt: &MemoText,
    memo_name: &str,
) -> Result<SkillOutcome> {
    let raw = ctx.rt.memos.get_content(memo_name).await?;
    let trimmed = raw.trim();
    if is_memo_pending(trimmed) && !ctx.has_tag("now") {
        let url = ctx.rt.memos.memo_url(memo_name);
        return ctx.reply(ctx.render(txt.still_pending, &[("url", &url)]));
    }
    ctx.reply(trimmed.to_string())
}

pub(crate) async fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.rt.memos.configured() {
        return Err(service_not_configured("Memos"));
    }
    let txt = ctx.text(&TEXT);
    let arg = ctx.arg().trim();
    if arg.is_empty()
        && !ctx.inv.ref_text.trim().is_empty()
        && let Some(memo_name) = parse_memo_ref_path(&ctx.inv.ref_text, ctx.rt.memos.base_url())
    {
        return check_memo_status(ctx, txt, &memo_name).await;
    }

    let content = if arg.is_empty() {
        ctx.inv.ref_text.trim()
    } else {
        arg
    };
    if content.is_empty() {
        return Err(ctx.usage(txt.usage, txt.example));
    }

    let name = ctx.rt.memos.create(content).await?;
    ctx.reply(ctx.rt.memos.memo_url(&name))
}

pub(crate) async fn run_poll(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let arg = ctx.arg().trim();
    if !arg.is_empty() {
        if !ctx.rt.memos.configured() {
            if parse_memo_ref_path(arg, "https://invalid.local").is_none() {
                return Ok(SkillOutcome::Pass);
            }
            return Err(service_not_configured("Memos"));
        }
        let Some(memo_name) = parse_memo_ref_path(arg, ctx.rt.memos.base_url()) else {
            return Ok(SkillOutcome::Pass);
        };
        let txt = ctx.text(&TEXT);
        return check_memo_status(ctx, txt, &memo_name).await;
    }

    if !ctx.rt.memos.configured() {
        return Err(service_not_configured("Memos"));
    }
    let txt = ctx.text(&TEXT);
    let Some(memo_name) = parse_memo_ref_path(&ctx.inv.ref_text, ctx.rt.memos.base_url()) else {
        return Err(ctx.usage(txt.poll_usage, "/xm"));
    };
    check_memo_status(ctx, txt, &memo_name).await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parse_memo_ref_matches_host_and_rejects_traversal() {
        assert_eq!(
            parse_memo_ref_path(
                "see https://memos.example.com/memos/abc123 done",
                "https://MEMOS.example.com"
            )
            .as_deref(),
            Some("memos/abc123")
        );
        assert_eq!(
            parse_memo_ref_path(
                "https://other.example.com/memos/abc",
                "https://memos.example.com"
            ),
            None
        );
        assert_eq!(
            parse_memo_ref_path(
                "https://memos.example.com/memos/a/b",
                "https://memos.example.com"
            ),
            None
        );
    }
}
