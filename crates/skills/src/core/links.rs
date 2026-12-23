//! Parallel `#links` enricher & `/x links` Stage-1 inspection/preview skill.

use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use rb_core::dsl::extract_urls;
use rb_core::html::{extract_element_text_by_id, extract_text};
use rb_core::media::{collapse_whitespace, truncate_chars};
use rb_core::{DomainError, ErrorKind, Part, Result, locale_text};
use rb_infra::{Runtime, read_bytes_limited};
use rb_store::EntryKind;
use reqwest::header::USER_AGENT;
use url::Url;

use crate::{PromptPatch, SkillContext, SkillOutcome, TriggerKind};

const MAX_ENRICH_RESP_BYTES: usize = 4 << 20; // 4 MiB
const MAX_RAW_LINK_BYTES: usize = 2 << 20; // 2 MiB
const MAX_ENRICH_URLS: usize = 6;
const LINK_CONCURRENCY: usize = 4;
const MAX_EXTRACTED_LINK_CHARS: usize = 65_536;
const LINK_REQ_TIMEOUT: Duration = Duration::from_secs(30);
const HTML_BLOCKING_THRESHOLD_BYTES: usize = 64 * 1024;

locale_text!(TEXT (LinksText) => {
    none_found: {
        zh: "📭 未在消息或引用内容中发现 http(s) 链接",
        en: "📭 No http(s) links found in message or reply",
    },
    fetch_failed: {
        zh: "抓取链接失败 ({url}): {err}",
        en: "Failed to fetch URL ({url}): {err}",
    },
    fetch_status: {
        zh: "抓取链接失败（状态码 {status}）: {url}",
        en: "Failed to fetch URL (status {status}): {url}",
    },
    too_large: {
        zh: "链接响应体超过大小上限 ({url})",
        en: "URL response exceeded size limit ({url})",
    },
    default_prompt: {
        zh: "请总结并提炼以上链接内容的核心要点。",
        en: "Summarize the key points of the linked content above.",
    },
});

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

    let enrich_mode = is_tag || !ctx.inv.name.is_empty();
    let parts = fetch_links_parallel(ctx, &urls, enrich_mode).await?;
    if parts.is_empty() {
        if is_tag {
            return ctx.prompt(PromptPatch {
                consumed_tags: vec!["cheerio".to_string()],
                ..Default::default()
            });
        }
        return ctx.reply(txt.none_found);
    }

    if enrich_mode {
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

    // Standalone `/x links <url>` without an AI model: return clean plain-text preview.
    let mut blocks = Vec::with_capacity(parts.len());
    for (url_str, part) in parts {
        match part {
            Part::Text(body) => {
                let preview = truncate_chars(body.trim(), 1500);
                blocks.push(format!("🔗 {url_str}\n{preview}"));
            }
            Part::File(file) => {
                blocks.push(format!("📄 {} ({})", file.url, file.media_type));
            }
            Part::InlineFile(file) => {
                blocks.push(format!(
                    "📎 {} ({} bytes)",
                    file.media_type,
                    file.data.len()
                ));
            }
        }
    }
    ctx.reply(blocks.join("\n\n"))
}

async fn resolve_custom_ua(ctx: SkillContext<'_>) -> Result<Option<String>> {
    Ok(ctx
        .rt
        .db
        .get_entry(EntryKind::Cfg, "user-agent")
        .await?
        .filter(|s| !s.trim().is_empty()))
}

async fn fetch_links_parallel(
    ctx: SkillContext<'_>,
    urls: &[String],
    wrap_xml: bool,
) -> Result<Vec<(String, Part)>> {
    let custom_ua = resolve_custom_ua(ctx).await?;
    let use_cheerio = ctx.pref.cheerio_enabled.unwrap_or(false) || ctx.has_tag("cheerio");
    let rt = ctx.rt;
    let indexed_results: Vec<(usize, String, Result<Option<Part>>)> =
        stream::iter(urls.iter().cloned().enumerate())
            .map(|(idx, raw_url)| {
                let ua = custom_ua.clone();
                async move {
                    let res =
                        fetch_single_link(rt, &raw_url, ua.as_deref(), use_cheerio, wrap_xml).await;
                    (idx, raw_url, res)
                }
            })
            .buffer_unordered(LINK_CONCURRENCY)
            .collect()
            .await;

    let mut ordered: Vec<Option<(String, Part)>> = vec![None; urls.len()];
    let mut first_err: Option<DomainError> = None;
    for (idx, url_str, res) in indexed_results {
        match res {
            Ok(Some(part)) => ordered[idx] = Some((url_str, part)),
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(url = %url_str, %err, "link fetch failed");
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }
    let collected: Vec<(String, Part)> = ordered.into_iter().flatten().collect();
    if collected.is_empty()
        && let Some(err) = first_err
    {
        return Err(err);
    }
    Ok(collected)
}

fn extract_html_body(raw: String, is_wechat: bool) -> String {
    let mut cleaned = if is_wechat {
        extract_element_text_by_id(&raw, "js_content")
    } else {
        String::new()
    };
    if cleaned.trim().is_empty() {
        cleaned = extract_text(&raw);
    }
    if cleaned.trim().is_empty() {
        raw
    } else {
        cleaned
    }
}

async fn fetch_single_link(
    rt: &Runtime,
    raw_url: &str,
    custom_ua: Option<&str>,
    use_cheerio: bool,
    wrap_xml: bool,
) -> Result<Option<Part>> {
    let Ok(parsed) = Url::parse(raw_url) else {
        return Ok(None);
    };
    let host = parsed.host_str().unwrap_or("");
    if host.eq_ignore_ascii_case("arxiv.org") && parsed.path().starts_with("/pdf/") {
        return Ok(Some(Part::file(raw_url, "application/pdf")));
    }
    let is_wechat = host.eq_ignore_ascii_case("mp.weixin.qq.com");

    let mut req = rt.http.public_get_url(parsed)?.timeout(LINK_REQ_TIMEOUT);
    let _permit = rt.http.acquire_link_permit().await?;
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
        return Ok(Some(Part::inline_file(body, "application/pdf")));
    }

    let raw_len = body.len();
    let raw_text = String::from_utf8_lossy(&body).into_owned();
    let extracted = if use_cheerio || content_type.contains("html") {
        if raw_len > HTML_BLOCKING_THRESHOLD_BYTES {
            tokio::task::spawn_blocking(move || extract_html_body(raw_text, is_wechat))
                .await
                .map_err(|e| DomainError::internal(format!("html extract task failed: {e}")))?
        } else {
            extract_html_body(raw_text, is_wechat)
        }
    } else {
        raw_text
    };
    let clipped = truncate_chars(extracted.trim(), MAX_EXTRACTED_LINK_CHARS);
    if wrap_xml {
        Ok(Some(Part::text(format!(
            "<link url=\"{raw_url}\">\n{clipped}\n</link>"
        ))))
    } else {
        Ok(Some(Part::text(clipped)))
    }
}
