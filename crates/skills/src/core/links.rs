//! Parallel `#links` enricher & `/x links` Stage-1 inspection/preview skill.

use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use rb_core::dsl::extract_urls;
use rb_core::html::{extract_element_text_by_id, extract_text};
use rb_core::media::{collapse_whitespace, truncate_chars};
use rb_core::{DomainError, ErrorKind, Part, Result, locale_text};
use rb_infra::{PublicFetchOutcome, Runtime};
use rb_store::EntryKind;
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
                let safe_url = redacted_url_for_log(&url_str);
                tracing::warn!(url = %safe_url, error = %err, "link fetch failed");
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

fn redacted_url_for_log(raw_url: &str) -> String {
    let Ok(parsed) = Url::parse(raw_url) else {
        return "<invalid-url>".to_string();
    };
    let scheme = parsed.scheme();
    let host = parsed.host_str().unwrap_or("");
    let path = parsed.path();
    if let Some(port) = parsed.port() {
        format!("{scheme}://{host}:{port}{path}")
    } else {
        format!("{scheme}://{host}{path}")
    }
}

fn decode_body_utf8(body: bytes::Bytes) -> String {
    let vec: Vec<u8> = body.into();
    match String::from_utf8(vec) {
        Ok(s) => s,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    }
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

    let max_bytes = if use_cheerio {
        MAX_ENRICH_RESP_BYTES
    } else {
        MAX_RAW_LINK_BYTES
    };
    let page = match rt
        .http
        .public_fetch_page(parsed, custom_ua, LINK_REQ_TIMEOUT, max_bytes)
        .await?
    {
        PublicFetchOutcome::Ok(page) => page,
        PublicFetchOutcome::HttpStatus(code) => {
            let code_str = code.to_string();
            return Err(DomainError::i18n_tpl(
                ErrorKind::from_http_status(code).kind,
                |loc| TEXT.get(loc).fetch_status,
                &[("status", &code_str), ("url", raw_url)],
            )
            .with_http_status(code));
        }
        PublicFetchOutcome::TooLarge => {
            return Err(DomainError::i18n_tpl(
                ErrorKind::InvalidInput,
                |loc| TEXT.get(loc).too_large,
                &[("url", raw_url)],
            ));
        }
        PublicFetchOutcome::Transport(err_str) => {
            return Err(DomainError::i18n_tpl(
                ErrorKind::Unavailable,
                |loc| TEXT.get(loc).fetch_failed,
                &[("url", raw_url), ("err", &err_str)],
            ));
        }
    };
    let content_type = page.content_type;
    let body = page.body;

    if content_type.starts_with("application/pdf") {
        return Ok(Some(Part::inline_file(body, "application/pdf")));
    }

    let raw_len = body.len();
    let extracted = if use_cheerio || content_type.contains("html") {
        if raw_len > HTML_BLOCKING_THRESHOLD_BYTES {
            rb_infra::task::spawn_blocking_traced(move || {
                let raw_text = decode_body_utf8(body);
                extract_html_body(raw_text, is_wechat)
            })
            .await
            .map_err(|e| DomainError::internal(format!("html extract task failed: {e}")))?
        } else {
            extract_html_body(decode_body_utf8(body), is_wechat)
        }
    } else {
        decode_body_utf8(body)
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

#[cfg(test)]
mod tests {
    use super::*;
    use rb_core::i18n::Locale;
    use rb_infra::config::{Config, Secret};

    #[test]
    fn redacted_url_for_log_strips_userinfo_query_and_fragment() {
        assert_eq!(
            redacted_url_for_log("https://user:pass@example.com:8443/path?token=secret#frag"),
            "https://example.com:8443/path"
        );
        assert_eq!(
            redacted_url_for_log("https://example.com/a/b?k=v"),
            "https://example.com/a/b"
        );
        assert_eq!(redacted_url_for_log("not-a-url"), "<invalid-url>");
    }

    #[test]
    fn extract_html_body_handles_wechat_and_regular_html() {
        let regular = "<html><head><title>T</title><script>bad()</script></head><body><h1>Hello</h1><p>World</p></body></html>";
        let out = extract_html_body(regular.to_string(), false);
        assert!(out.contains("Hello") && out.contains("World"));
        assert!(!out.contains("bad()"));

        let wechat = r#"<html><body><div>nav</div><div id="js_content"><p>Article Body</p></div></body></html>"#;
        let wx_out = extract_html_body(wechat.to_string(), true);
        assert!(wx_out.contains("Article Body"));
        assert!(!wx_out.contains("nav"));
    }

    #[tokio::test]
    async fn links_rejects_loopback_rfc1918_and_memos_urls() {
        let mut cfg = Config::default();
        cfg.memos.url = "http://127.0.0.1:5230".to_string();
        cfg.memos.token = Secret::from("tok");
        let rt = rb_infra::test_support::runtime_with_config(cfg).unwrap();

        for blocked in [
            "http://127.0.0.1:8080/secret",
            "http://10.0.0.1/admin",
            "http://192.168.1.1/status",
            "http://127.0.0.1:5230/memos/1",
        ] {
            let err = fetch_single_link(&rt, blocked, None, true, true)
                .await
                .unwrap_err();
            assert_eq!(
                err.kind(),
                ErrorKind::InvalidInput,
                "expected SSRF block for {blocked}, got {err:?}"
            );
        }

        // All blocked URLs -> fetch_links_parallel returns the first error instead of silently succeeding.
        let inv = rb_core::dsl::parse(rb_core::Request {
            qq: "u1".to_string(),
            msg: "#links".to_string(),
            ..Default::default()
        })
        .unwrap();
        let ctx = SkillContext::for_test(&rt, &inv, "links", "", Locale::En, 100);
        let batch_err = fetch_links_parallel(
            ctx,
            &[
                "http://127.0.0.1:8080/a".to_string(),
                "http://10.0.0.2/b".to_string(),
            ],
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(batch_err.kind(), ErrorKind::InvalidInput);
    }
}
