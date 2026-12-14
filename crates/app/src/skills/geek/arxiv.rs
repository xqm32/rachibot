//! arXiv paper lookup (`arxiv <id|url> [question]`): card short-circuit or Stage-2 AI + optional `#pdf`.

use rb_core::i18n::{self, LocaleTable};
use rb_core::media::{collapse_whitespace, split_first_word, truncate_chars};
use rb_core::{DomainError, ErrorKind, Part, Result};
use serde::Deserialize;
use url::Url;

use crate::skills::net::percent_encode_component;
use crate::skills::{PromptPatch, SkillContext, SkillOutcome};

const ARXIV_API_BASE: &str = "https://export.arxiv.org/api/query";

pub(crate) struct ArxivText {
    syntax: &'static str,
    not_found: &'static str,
    not_found_id: &'static str,
    default_prompt: &'static str,
}

static ARXIV_TEXT: LocaleTable<ArxivText> = LocaleTable {
    zh: &ArxivText {
        syntax: "/x arxiv <论文ID或链接> [提问]",
        not_found: "未找到该 arXiv 论文",
        not_found_id: "未找到 arXiv 论文：{id}",
        default_prompt: "请结合以上 arXiv 论文元信息与摘要，简明总结核心问题、方法与主要贡献。",
    },
    en: &ArxivText {
        syntax: "/x arxiv <paper ID or URL> [question]",
        not_found: "arXiv paper not found",
        not_found_id: "arXiv paper not found: {id}",
        default_prompt: "Summarize the core problem, method, and key contributions of this arXiv paper.",
    },
};

#[derive(Debug, Clone)]
pub(crate) struct ArxivPaper {
    pub id: String,
    pub title: String,
    pub authors: Vec<String>,
    pub summary: String,
    pub category: String,
    pub published: String,
    pub abs_url: String,
    pub pdf_url: String,
}

fn is_modern_arxiv_id(s: &str) -> bool {
    let base = match s.split_once('v') {
        Some((b, ver)) if !ver.is_empty() && ver.bytes().all(|b| b.is_ascii_digit()) => b,
        Some(_) => return false,
        None => s,
    };
    let Some((yymm, num)) = base.split_once('.') else {
        return false;
    };
    yymm.len() == 4
        && (num.len() == 4 || num.len() == 5)
        && yymm.bytes().all(|b| b.is_ascii_digit())
        && num.bytes().all(|b| b.is_ascii_digit())
}

fn is_legacy_arxiv_id(s: &str) -> bool {
    let Some((cat, num)) = s.split_once('/') else {
        return false;
    };
    if cat.is_empty() || !cat.bytes().all(|b| b.is_ascii_lowercase() || b == b'-') {
        return false;
    }
    let base = match num.split_once('v') {
        Some((b, ver)) if !ver.is_empty() && ver.bytes().all(|b| b.is_ascii_digit()) => b,
        Some(_) => return false,
        None => num,
    };
    base.len() == 7 && base.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn parse_arxiv_id(raw: &str) -> Option<String> {
    let mut s = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '<' | '>' | '(' | ')' | '[' | ']' | '"' | '\''));
    if let Some(rest) = s
        .strip_prefix("arXiv:")
        .or_else(|| s.strip_prefix("arxiv:"))
    {
        s = rest;
    } else if s.contains("://")
        && let Ok(u) = Url::parse(s)
        && u.host_str().is_some_and(|h| {
            h.eq_ignore_ascii_case("arxiv.org") || h.eq_ignore_ascii_case("www.arxiv.org")
        })
    {
        let path = u.path().trim_matches('/');
        let extracted = if let Some(rest) = path.strip_prefix("abs/") {
            rest.trim()
        } else {
            let rest = path.strip_prefix("pdf/")?;
            rest.strip_suffix(".pdf").unwrap_or(rest).trim()
        };
        return (is_modern_arxiv_id(extracted) || is_legacy_arxiv_id(extracted))
            .then(|| extracted.to_string());
    }
    let trimmed = s.trim();
    if is_modern_arxiv_id(trimmed) || is_legacy_arxiv_id(trimmed) {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn resolve_arxiv_from_args<'a>(rest: &'a str, ref_text: &str) -> Option<(String, &'a str)> {
    let (first, tail) = split_first_word(rest);
    if let Some(id) = parse_arxiv_id(first) {
        return Some((id, tail));
    }
    if let Some(id) =
        parse_arxiv_id(ref_text).or_else(|| ref_text.split_whitespace().find_map(parse_arxiv_id))
    {
        return Some((id, rest));
    }
    None
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AtomFeed {
    entry: Vec<AtomEntry>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AtomEntry {
    id: String,
    published: String,
    title: String,
    summary: String,
    author: Vec<AtomAuthor>,
    primary_category: AtomCategory,
    link: Vec<AtomLink>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AtomAuthor {
    name: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AtomCategory {
    #[serde(rename = "@term")]
    term: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AtomLink {
    #[serde(rename = "@href")]
    href: String,
    #[serde(rename = "@rel")]
    rel: String,
    #[serde(rename = "@title")]
    title: String,
}

pub(crate) fn decode_arxiv_atom(
    txt: &ArxivText,
    xml_bytes: &[u8],
    fallback_id: &str,
) -> Result<ArxivPaper> {
    let xml_str = std::str::from_utf8(xml_bytes)
        .map_err(|e| DomainError::wrap(ErrorKind::Unavailable, format!("arxiv utf8: {e}"), e))?;
    let feed: AtomFeed = quick_xml::de::from_str(xml_str).map_err(|e| {
        DomainError::wrap(ErrorKind::Unavailable, format!("parse arxiv atom: {e}"), e)
    })?;
    let entry = feed
        .entry
        .into_iter()
        .next()
        .ok_or_else(|| DomainError::not_found(txt.not_found))?;
    let title = collapse_whitespace(&entry.title);
    if title.is_empty()
        || (title.eq_ignore_ascii_case("Error")
            && (entry.id.contains("/api/errors") || entry.author.is_empty()))
    {
        return Err(DomainError::not_found(i18n::render(
            txt.not_found_id,
            &[("id", fallback_id)],
        )));
    }
    let summary = collapse_whitespace(&entry.summary);
    let authors = entry
        .author
        .into_iter()
        .map(|a| collapse_whitespace(&a.name))
        .filter(|n| !n.is_empty())
        .collect();
    let mut abs_url = format!("https://arxiv.org/abs/{fallback_id}");
    let mut pdf_url = format!("https://arxiv.org/pdf/{fallback_id}.pdf");
    for l in entry.link {
        if l.title == "pdf" && !l.href.is_empty() {
            pdf_url = if l.href.contains("arxiv.org/pdf/")
                && !rb_core::str_ext::ends_with_ignore_ascii_case(&l.href, ".pdf")
            {
                format!("{}.pdf", l.href.trim_end_matches('/'))
            } else {
                l.href
            };
        } else if l.rel == "alternate" && !l.href.is_empty() {
            abs_url = l.href;
        }
    }
    Ok(ArxivPaper {
        id: fallback_id.to_string(),
        title,
        authors,
        summary,
        category: entry.primary_category.term,
        published: entry.published,
        abs_url,
        pdf_url,
    })
}

fn format_card(p: &ArxivPaper) -> String {
    let mut lines = vec![format!("📑 {}", p.title)];
    if !p.authors.is_empty() {
        let shown: Vec<&str> = p.authors.iter().take(5).map(String::as_str).collect();
        let suffix = if p.authors.len() > 5 {
            format!(" (+{})", p.authors.len() - 5)
        } else {
            String::new()
        };
        lines.push(format!("✍️ {}{}", shown.join(", "), suffix));
    }
    let mut meta = Vec::new();
    if !p.category.is_empty() {
        meta.push(format!("🏷️ {}", p.category));
    }
    if let Some(date) = p.published.get(..10) {
        meta.push(format!("📅 {date}"));
    }
    if !meta.is_empty() {
        lines.push(meta.join(" | "));
    }
    if !p.summary.is_empty() {
        lines.push(truncate_chars(&p.summary, 420).to_string());
    }
    if !p.abs_url.is_empty() {
        lines.push(p.abs_url.clone());
    }
    lines.join("\n")
}

pub(crate) async fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&ARXIV_TEXT);
    let Some((id, tail)) = resolve_arxiv_from_args(ctx.arg(), &ctx.inv.ref_text) else {
        if ctx.trigger.token().eq_ignore_ascii_case("paper") || ctx.trigger.token() == "论文" {
            return Ok(SkillOutcome::Pass);
        }
        return Err(ctx.usage(txt.syntax, "/x arxiv 2401.00001"));
    };
    let url = format!("{ARXIV_API_BASE}?id_list={}", percent_encode_component(&id));
    let bytes = ctx
        .get_bytes(
            &url,
            &[
                ("Accept", "application/atom+xml,application/xml"),
                ("User-Agent", "rachibot"),
            ],
        )
        .await?;
    let paper = decode_arxiv_atom(txt, &bytes, &id)?;
    let wants_pdf = ctx.has_tag("pdf");
    if ctx.has_tag("card") || (ctx.inv.name.is_empty() && tail.trim().is_empty() && !wants_pdf) {
        return ctx.reply(format_card(&paper));
    }

    let enrich_text = format!(
        "<arxiv-paper id=\"{}\">\nTitle: {}\nAuthors: {}\nCategory: {}\nPublished: {}\nAbstract: {}\n</arxiv-paper>",
        paper.id,
        paper.title,
        paper.authors.join(", "),
        paper.category,
        paper.published,
        paper.summary
    );
    let mut parts = vec![Part::text(enrich_text)];
    if wants_pdf && !paper.pdf_url.is_empty() {
        parts.push(Part::File {
            url: paper.pdf_url,
            media_type: "application/pdf".to_string(),
        });
    }
    let user_msg = if tail.trim().is_empty() {
        txt.default_prompt.to_string()
    } else {
        tail.trim().to_string()
    };
    ctx.prompt(PromptPatch {
        extra_parts: parts,
        consumed_tags: vec!["pdf".to_string(), "card".to_string()],
        msg_override: Some(user_msg),
        ..Default::default()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parse_arxiv_ids_and_decode_atom() {
        assert_eq!(parse_arxiv_id("2401.00001").as_deref(), Some("2401.00001"));
        assert_eq!(
            parse_arxiv_id("https://arxiv.org/pdf/2401.00001v2.pdf").as_deref(),
            Some("2401.00001v2")
        );
        assert_eq!(parse_arxiv_id("cs/0601001").as_deref(), Some("cs/0601001"));

        let atom = br#"<?xml version="1.0" encoding="UTF-8"?>
        <feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom">
          <entry>
            <published>2024-01-01T00:00:00Z</published>
            <title>Attention  Is All You Need</title>
            <summary>We propose a simple network.</summary>
            <author><name>Alice</name></author>
            <arxiv:primary_category term="cs.CL" />
            <link title="pdf" href="https://arxiv.org/pdf/2401.00001" />
          </entry>
        </feed>"#;
        let paper =
            decode_arxiv_atom(ARXIV_TEXT.get(rb_core::Locale::En), atom, "2401.00001").unwrap();
        assert_eq!(paper.title, "Attention Is All You Need");
        assert_eq!(paper.category, "cs.CL");

        let err_atom = br#"<?xml version="1.0" encoding="UTF-8"?>
        <feed xmlns="http://www.w3.org/2005/Atom">
          <entry>
            <id>https://arxiv.org/api/errors#incorrect_id_format_for_9999.99999</id>
            <title>Error</title>
            <summary>incorrect id format</summary>
          </entry>
        </feed>"#;
        let err = decode_arxiv_atom(ARXIV_TEXT.get(rb_core::Locale::En), err_atom, "9999.99999")
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn chinese_paper_prose_passes_through() {
        let rt = crate::testing::test_runtime();
        let inv = rb_core::dsl::parse(rb_core::Request {
            msg: "论文 怎么写综述".to_string(),
            ..Default::default()
        })
        .unwrap();
        let out =
            crate::skills::dispatch_message(&rt, &inv, &inv.msg, rb_core::i18n::Locale::Zh, 1000)
                .await
                .unwrap();
        assert_eq!(out, SkillOutcome::Pass);
    }
}
