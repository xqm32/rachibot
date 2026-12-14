//! Wikipedia summary card & Stage-2 enricher (`wiki <topic> [| question]`).

use rb_core::i18n::{Locale, LocaleTable};
use rb_core::media::{collapse_whitespace, truncate_chars};
use rb_core::{ErrorKind, Part, Result};
use serde::Deserialize;

use crate::skills::net::{APP_UA, percent_encode_component};
use crate::skills::{PromptPatch, SkillContext, SkillOutcome};

struct WikiText {
    syntax: &'static str,
    not_found: &'static str,
    default_lang: &'static str,
    default_question: &'static str,
}

static WIKI_TEXT: LocaleTable<WikiText> = LocaleTable {
    zh: &WikiText {
        syntax: "/x wiki <词条> [| 提问]（可选 /x#zh / /x#en）",
        not_found: "未找到维基百科词条：{query}",
        default_lang: "zh",
        default_question: "请基于以上维基百科词条做简明清晰的要点总结。",
    },
    en: &WikiText {
        syntax: "/x wiki <topic> [| question] (optional /x#zh / /x#en)",
        not_found: "Wikipedia article not found: {query}",
        default_lang: "en",
        default_question: "Summarize the key points from the Wikipedia article above concisely.",
    },
};

#[derive(Deserialize, Default)]
#[serde(default)]
struct WikiSummary {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    title: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    description: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    extract: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    content_urls: WikiContentUrls,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct WikiContentUrls {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    desktop: WikiDesktopUrl,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct WikiDesktopUrl {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    page: String,
}

fn contains_han(s: &str) -> bool {
    s.chars()
        .any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c))
}

fn detect_wiki_lang(ctx: SkillContext<'_>, query: &str) -> &'static str {
    if let Some(loc) = ctx.inv.tags.locale() {
        return loc.as_str();
    }
    for &loc in Locale::ALL {
        if ctx.has_tag(loc.as_str()) {
            return loc.as_str();
        }
    }
    if contains_han(query) {
        return "zh";
    }
    WIKI_TEXT.get(ctx.locale).default_lang
}

pub(crate) async fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&WIKI_TEXT);
    let normalized = ctx.arg().replace('｜', "|");
    let (raw_topic, raw_question, has_q) = match normalized.split_once('|') {
        Some((t, q)) => (t.trim(), q.trim(), true),
        None => (normalized.trim(), "", false),
    };
    let query = if raw_topic.is_empty() {
        ctx.inv.ref_text.trim()
    } else {
        raw_topic
    };
    if query.is_empty() {
        return Err(ctx.usage(txt.syntax, "/x wiki Go (programming language)"));
    }

    let lang = detect_wiki_lang(ctx, query);
    let slug = query.replace(' ', "_");
    let url = format!(
        "https://{lang}.wikipedia.org/api/rest_v1/page/summary/{}",
        percent_encode_component(&slug)
    );
    let summary: WikiSummary = match ctx
        .get_json_with(
            &url,
            &[
                ("Accept", "application/json"),
                ("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8"),
                ("User-Agent", APP_UA),
            ],
        )
        .await
    {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(ctx.not_found(txt.not_found, &[("query", query)]));
        }
        Err(e) => return Err(e),
    };

    if summary.title.is_empty() && summary.extract.is_empty() {
        return Err(ctx.not_found(txt.not_found, &[("query", query)]));
    }

    if ctx.has_tag("card") || (ctx.inv.name.is_empty() && !has_q) {
        let mut lines = vec![format!("📖 {}", summary.title)];
        if !summary.description.is_empty() {
            lines.push(format!("🏷️ {}", summary.description));
        }
        let ext = collapse_whitespace(&summary.extract);
        if !ext.is_empty() {
            lines.push(truncate_chars(&ext, 320).to_string());
        }
        if !summary.content_urls.desktop.page.is_empty() {
            lines.push(format!("🔗 {}", summary.content_urls.desktop.page));
        }
        return ctx.reply(lines.join("\n"));
    }

    let enrich_text = format!(
        "<wikipedia lang=\"{lang}\" title=\"{}\">\n{}\n{}\n</wikipedia>",
        summary.title,
        summary.description,
        summary.extract.trim()
    );
    let question = if raw_question.is_empty() {
        txt.default_question.to_string()
    } else {
        raw_question.to_string()
    };
    ctx.prompt(PromptPatch {
        extra_parts: vec![Part::text(enrich_text)],
        consumed_tags: vec!["zh".to_string(), "en".to_string(), "card".to_string()],
        msg_override: Some(question),
        ..Default::default()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::WikiSummary;

    #[test]
    fn wiki_summary_tolerates_null_fields() {
        let s: WikiSummary = serde_json::from_str(
            r#"{"title":null,"description":null,"extract":null,"content_urls":{"desktop":{"page":null}}}"#,
        )
        .unwrap();
        assert_eq!(s.title, "");
        assert_eq!(s.description, "");
        assert_eq!(s.extract, "");
        assert_eq!(s.content_urls.desktop.page, "");

        let nested_null: WikiSummary =
            serde_json::from_str(r#"{"content_urls":{"desktop":null}}"#).unwrap();
        assert_eq!(nested_null.content_urls.desktop.page, "");
    }
}
