//! Parallel `#links` enricher & `/x links` Stage-1 inspection/preview skill.

use futures_util::stream::{self, StreamExt};
use rb_core::dsl::extract_urls;
use rb_core::html::{extract_element_text_by_id, extract_text};
use rb_core::i18n::LocaleTable;
use rb_core::media::{collapse_whitespace, truncate_chars};
use rb_core::{DomainError, ErrorKind, Part, Result};
use rb_store::EntryKind;
use reqwest::header::USER_AGENT;
use url::Url;

use crate::infra::{Runtime, read_bytes_limited};
use crate::skills::{PromptPatch, SkillContext, SkillOutcome, TriggerKind};

const MAX_ENRICH_RESP_BYTES: usize = 4 << 20; // 4 MiB
const MAX_RAW_LINK_BYTES: usize = 2 << 20; // 2 MiB
const MAX_ENRICH_URLS: usize = 6;
const LINK_CONCURRENCY: usize = 4;
const MAX_EXTRACTED_LINK_CHARS: usize = 65_536;

struct LinksText {
    none_found: &'static str,
    fetch_failed: &'static str,
    fetch_status: &'static str,
    too_large: &'static str,
    default_prompt: &'static str,
}

static TEXT: LocaleTable<LinksText> = LocaleTable {
    zh: &LinksText {
        none_found: "📭 未在消息或引用内容中发现 http(s) 链接",
        fetch_failed: "抓取链接失败 ({url}): {err}",
        fetch_status: "抓取链接失败（状态码 {status}）: {url}",
        too_large: "链接响应体超过大小上限 ({url})",
        default_prompt: "请总结并提炼以上链接内容的核心要点。",
    },
    en: &LinksText {
        none_found: "📭 No http(s) links found in message or reply",
        fetch_failed: "Failed to fetch URL ({url}): {err}",
        fetch_status: "Failed to fetch URL (status {status}): {url}",
        too_large: "URL response exceeded size limit ({url})",
        default_prompt: "Summarize the key points of the linked content above.",
    },
};

fn strip_fetched_urls(raw: &str, urls: &[String]) -> String {
    let mut sorted: Vec<&str> = urls.iter().map(String::as_str).collect();
    sorted.sort_by_key(|u| std::cmp::Reverse(u.len()));
    let mut cleaned = raw.to_string();
    for url in sorted {
        cleaned = cleaned.replace(url, " ");
    }
    collapse_whitespace(&cleaned)
}

pub(crate) async fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    let (is_tag, arg) = match ctx.trigger {
        TriggerKind::Tag { arg, .. } => (true, arg),
        TriggerKind::Command { arg, .. } => (false, arg),
    };
    let source_text = if arg.trim().is_empty() {
        ctx.inv.msg.as_str()
    } else {
        arg
    };
    let mut urls = extract_urls(&ctx.inv.ref_text, source_text);
    urls.truncate(MAX_ENRICH_URLS);

    if urls.is_empty() {
        if is_tag {
            return ctx.prompt(PromptPatch {
                consumed_tags: vec!["cheerio".to_string()],
                ..Default::default()
            });
        }
        if !arg.trim().is_empty() {
            return Ok(SkillOutcome::Pass);
        }
        return ctx.reply(txt.none_found);
    }

    if ctx.has_tag("raw") {
        return ctx.reply(urls.join("\n"));
    }

    let parts = fetch_links_parallel(ctx, &urls).await?;
    if parts.is_empty() {
        if is_tag {
            return ctx.prompt(PromptPatch {
                consumed_tags: vec!["cheerio".to_string()],
                ..Default::default()
            });
        }
        return ctx.reply(txt.none_found);
    }

    if is_tag || !ctx.inv.name.is_empty() {
        let extra_parts = parts.into_iter().map(|(_, p)| p).collect();
        let msg_override = if is_tag {
            let cleaned = strip_fetched_urls(&ctx.inv.msg, &urls);
            let cleaned_ref = strip_fetched_urls(&ctx.inv.ref_text, &urls);
            (cleaned.is_empty() && cleaned_ref.is_empty()).then(|| txt.default_prompt.to_string())
        } else {
            let cleaned = strip_fetched_urls(arg, &urls);
            Some(if cleaned.is_empty() {
                txt.default_prompt.to_string()
            } else {
                cleaned
            })
        };
        return ctx.prompt(PromptPatch {
            extra_parts,
            consumed_tags: vec!["cheerio".to_string()],
            msg_override,
            ..Default::default()
        });
    }

    // Standalone `/x links <url>` without an AI model: return clean extracted preview.
    let mut blocks = Vec::with_capacity(parts.len());
    for (url_str, part) in parts {
        match part {
            Part::Text(body) => {
                let preview = truncate_chars(body.trim(), 1500);
                blocks.push(format!("🔗 {url_str}\n{preview}"));
            }
            Part::File { url, media_type } => {
                blocks.push(format!("📄 {url} ({media_type})"));
            }
            Part::InlineFile { media_type, data } => {
                blocks.push(format!("📎 {media_type} ({} bytes)", data.len()));
            }
        }
    }
    ctx.reply(blocks.join("\n\n"))
}

async fn fetch_links_parallel(
    ctx: SkillContext<'_>,
    urls: &[String],
) -> Result<Vec<(String, Part)>> {
    let custom_ua = ctx
        .db()
        .entries()
        .get(EntryKind::Cfg, "user-agent")?
        .filter(|s| !s.trim().is_empty());
    let pref = ctx.db().prefs().effective(ctx.scope())?;
    let use_cheerio = pref.cheerio_enabled.unwrap_or(false) || ctx.has_tag("cheerio");

    let memos_host = if ctx.rt.memos.configured() {
        Url::parse(ctx.rt.memos.base_url())
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
    } else {
        None
    };

    let rt = ctx.rt;
    let indexed_results: Vec<(usize, String, Result<Option<Part>>)> =
        stream::iter(urls.iter().cloned().enumerate())
            .map(|(idx, raw_url)| {
                let ua = custom_ua.clone();
                let memos_host = memos_host.clone();
                async move {
                    let res = fetch_single_link(
                        rt,
                        &raw_url,
                        ua.as_deref(),
                        memos_host.as_deref(),
                        use_cheerio,
                    )
                    .await;
                    (idx, raw_url, res)
                }
            })
            .buffer_unordered(LINK_CONCURRENCY)
            .collect()
            .await;

    let mut ordered: Vec<Option<(String, Part)>> = vec![None; urls.len()];
    for (idx, url_str, res) in indexed_results {
        ordered[idx] = res?.map(|part| (url_str, part));
    }
    Ok(ordered.into_iter().flatten().collect())
}

async fn fetch_single_link(
    rt: &Runtime,
    raw_url: &str,
    custom_ua: Option<&str>,
    memos_host: Option<&str>,
    use_cheerio: bool,
) -> Result<Option<Part>> {
    let Ok(parsed) = Url::parse(raw_url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host.eq_ignore_ascii_case("arxiv.org") && parsed.path().starts_with("/pdf/") {
        return Ok(Some(Part::File {
            url: raw_url.to_string(),
            media_type: "application/pdf".to_string(),
        }));
    }
    if let Some(mhost) = memos_host
        && host.eq_ignore_ascii_case(mhost)
        && parsed.path().starts_with("/memos/")
    {
        let memo_name = parsed.path().trim_start_matches('/');
        let content = rt.memos.get_content(memo_name).await?;
        return Ok(Some(Part::text(content)));
    }
    let is_wechat = host.eq_ignore_ascii_case("mp.weixin.qq.com");

    let mut req = rt.http.public_get_url(parsed)?;
    let _permit = rt.http.acquire_media_permit().await?;
    if let Some(ua) = custom_ua {
        req = req.header(USER_AGENT, ua);
    }
    let resp = req.send().await.map_err(|e| {
        let clean = e.without_url();
        let err_str = clean.to_string();
        DomainError::i18n_wrap(
            ErrorKind::Unavailable,
            |loc| TEXT.get(loc).fetch_failed,
            &[("url", raw_url), ("err", &err_str)],
            clean,
        )
    })?;
    let status = resp.status();
    if !status.is_success() {
        let code = status.as_u16();
        let code_str = code.to_string();
        return Err(DomainError::i18n_tpl(
            ErrorKind::from_http_status(code).kind,
            |loc| TEXT.get(loc).fetch_status,
            &[("status", &code_str), ("url", raw_url)],
        )
        .with_http_status(code));
    }

    let max_bytes = if use_cheerio {
        MAX_ENRICH_RESP_BYTES
    } else {
        MAX_RAW_LINK_BYTES
    };
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let body = read_bytes_limited(resp, max_bytes).await.map_err(|e| {
        if e.kind() == ErrorKind::InvalidInput {
            DomainError::i18n_tpl(
                ErrorKind::InvalidInput,
                |loc| TEXT.get(loc).too_large,
                &[("url", raw_url)],
            )
        } else {
            let err_str = e.to_string();
            DomainError::i18n_wrap(
                ErrorKind::Unavailable,
                |loc| TEXT.get(loc).fetch_failed,
                &[("url", raw_url), ("err", &err_str)],
                e,
            )
        }
    })?;

    if content_type.starts_with("application/pdf") {
        return Ok(Some(Part::InlineFile {
            data: body,
            media_type: "application/pdf".to_string(),
        }));
    }

    let raw_text = String::from_utf8_lossy(&body);
    let extracted = if use_cheerio || content_type.contains("html") {
        let mut cleaned = if is_wechat {
            extract_element_text_by_id(&raw_text, "js_content")
        } else {
            String::new()
        };
        if cleaned.trim().is_empty() {
            cleaned = extract_text(&raw_text);
        }
        if cleaned.trim().is_empty() {
            raw_text.into_owned()
        } else {
            cleaned
        }
    } else {
        raw_text.into_owned()
    };

    let capped = truncate_chars(extracted.trim(), MAX_EXTRACTED_LINK_CHARS);
    Ok(Some(Part::text(format!(
        "<link url=\"{raw_url}\">\n{capped}\n</link>",
    ))))
}
