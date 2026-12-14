//! Trending tech news (`news [v2ex|hn|gh] [prompt]`): card short-circuit or Stage-2 AI digest.

use std::fmt::Write as _;

use futures_util::stream::{self, StreamExt};
use rb_core::i18n::{Locale, LocaleTable};
use rb_core::media::truncate_chars;
use rb_core::time::format_shanghai_date;
use rb_core::ui::compact_metric;
use rb_core::{Part, Result};
use serde::Deserialize;

use crate::skills::net::percent_encode_component;
use crate::skills::{PromptPatch, SkillContext, SkillOutcome};

const V2EX_HOT_URL: &str = "https://www.v2ex.com/api/topics/hot.json";
const HN_TOP_STORIES_URL: &str = "https://hacker-news.firebaseio.com/v0/topstories.json";
const GITHUB_SEARCH_URL: &str = "https://api.github.com/search/repositories";

struct NewsText {
    v2ex_empty: &'static str,
    hn_empty: &'static str,
    gh_empty: &'static str,
    default_prompt: &'static str,
    sys_prompt: &'static str,
}

static NEWS_TEXT: LocaleTable<NewsText> = LocaleTable {
    zh: &NewsText {
        v2ex_empty: "📭 暂无 V2EX 热门主题",
        hn_empty: "📭 暂无 Hacker News 热门内容",
        gh_empty: "📭 暂无 GitHub 热门新项目",
        default_prompt: "请提炼今日热门科技资讯的核心看点与值得关注的项目。",
        sys_prompt: "你是精炼高效的科技资讯主编。请结合下方 <news> 中的实时热门列表与用户的关注点，用清晰、客观、分点精炼的中文提炼核心看点与关键链接；不要输出 Markdown 表格。",
    },
    en: &NewsText {
        v2ex_empty: "📭 No trending V2EX topics right now",
        hn_empty: "📭 No trending Hacker News stories right now",
        gh_empty: "📭 No trending GitHub repositories right now",
        default_prompt: "Summarize the key takeaways and notable items from today's trending tech news.",
        sys_prompt: "You are a concise tech news editor. Synthesize key takeaways and notable links from the <news> feed below, tailored to the user's focus, using clean bullet points without Markdown tables.",
    },
};

#[derive(Deserialize, Default)]
#[serde(default)]
struct V2exTopic {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    title: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    url: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    replies: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    node: V2exNode,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct V2exNode {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    name: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    title: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct HnStory {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    id: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    title: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    url: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    score: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    descendants: i64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GhSearchResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    items: Vec<GhRepo>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GhRepo {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    full_name: String,
    description: Option<String>,
    language: Option<String>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    stargazers_count: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    html_url: String,
}

fn is_english_news_prose(raw: &str) -> bool {
    const PROSE_HEADS: &[&str] = &[
        "about",
        "on",
        "for",
        "of",
        "from",
        "in",
        "today",
        "latest",
        "summary",
        "digest",
        "regarding",
        "around",
        "updates",
    ];
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Some(first) = trimmed.split_whitespace().next() else {
        return false;
    };
    PROSE_HEADS.iter().any(|w| first.eq_ignore_ascii_case(w))
        || (trimmed.is_ascii() && trimmed.split_whitespace().count() > 2)
}

pub(crate) async fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&NEWS_TEXT);
    let (first, tail) = ctx.split_arg();
    let lower = first.to_ascii_lowercase();
    let default_src = if ctx.locale == Locale::En {
        "hn"
    } else {
        "v2ex"
    };
    let (src, prompt) = match lower.as_str() {
        "v2ex" | "hn" | "gh" => (lower.as_str(), tail),
        _ => {
            if ctx.inv.name.is_empty() && is_english_news_prose(ctx.arg()) {
                return Ok(SkillOutcome::Pass);
            }
            (default_src, ctx.arg())
        }
    };

    let wants_ai = !ctx.inv.name.is_empty() || !prompt.trim().is_empty();
    let limit = if wants_ai { 15 } else { 10 };

    let formatted = match src {
        "v2ex" => {
            let topics: Vec<V2exTopic> = ctx
                .get_json_with(
                    V2EX_HOT_URL,
                    &[("Accept", "application/json"), ("User-Agent", "rachibot")],
                )
                .await?;
            if topics.is_empty() {
                txt.v2ex_empty.to_string()
            } else {
                topics
                    .into_iter()
                    .take(limit)
                    .enumerate()
                    .map(|(i, t)| {
                        let node = if t.node.title.is_empty() {
                            t.node.name
                        } else {
                            t.node.title
                        };
                        format!(
                            "{}. [{}] {} (💬 {})\n{}",
                            i + 1,
                            node,
                            t.title,
                            t.replies,
                            t.url
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        "hn" => {
            let mut ids: Vec<i64> = ctx
                .get_json::<Option<Vec<i64>>>(HN_TOP_STORIES_URL)
                .await?
                .unwrap_or_default();
            ids.truncate(limit);
            let fetched: Vec<(usize, Result<Option<HnStory>>)> =
                stream::iter(ids.iter().copied().enumerate())
                    .map(|(idx, id)| async move {
                        let u = format!("https://hacker-news.firebaseio.com/v0/item/{id}.json");
                        (idx, ctx.get_json::<Option<HnStory>>(&u).await)
                    })
                    .buffer_unordered(6)
                    .collect()
                    .await;
            let mut stories = Vec::new();
            let mut first_err = None;
            for (idx, res) in fetched {
                match res {
                    Ok(Some(s)) => stories.push((idx, s)),
                    Err(e) if first_err.is_none() => first_err = Some(e),
                    Ok(None) | Err(_) => {}
                }
            }
            if !ids.is_empty()
                && stories.is_empty()
                && let Some(err) = first_err
            {
                return Err(err);
            }
            stories.sort_by_key(|(idx, _)| *idx);
            let mut lines = Vec::new();
            for (_, s) in stories {
                if s.title.trim().is_empty() {
                    continue;
                }
                let link = if s.url.is_empty() {
                    format!("https://news.ycombinator.com/item?id={}", s.id)
                } else {
                    s.url
                };
                lines.push(format!(
                    "{}. {} (▲{} · 💬{})\n{link}",
                    lines.len() + 1,
                    s.title,
                    s.score,
                    s.descendants
                ));
            }
            if lines.is_empty() {
                txt.hn_empty.to_string()
            } else {
                lines.join("\n")
            }
        }
        _ => {
            let since_ts = ctx.now_unix.saturating_sub(7 * 86_400);
            let since = format_shanghai_date(since_ts);
            let query = format!("created:>={since}");
            let url = format!(
                "{GITHUB_SEARCH_URL}?q={}&sort=stars&order=desc&per_page={limit}",
                percent_encode_component(&query)
            );
            let payload: GhSearchResp = ctx.get_github_json(&url).await?;
            if payload.items.is_empty() {
                txt.gh_empty.to_string()
            } else {
                payload
                    .items
                    .into_iter()
                    .enumerate()
                    .map(|(i, it)| {
                        let lang = it.language.as_deref().unwrap_or("");
                        let stars = format!("⭐ {}", compact_metric(it.stargazers_count));
                        let meta = if lang.is_empty() {
                            stars
                        } else {
                            format!("{stars} · {lang}")
                        };
                        let mut block = format!("{}. {} ({meta})", i + 1, it.full_name);
                        if let Some(desc) = it.description.as_deref().filter(|s| !s.is_empty()) {
                            let _ = write!(block, "\n   {}", truncate_chars(desc, 120));
                        }
                        if !it.html_url.is_empty() {
                            let _ = write!(block, "\n   {}", it.html_url);
                        }
                        block
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
    };

    if !wants_ai {
        return ctx.reply(formatted);
    }

    let user_msg = if prompt.trim().is_empty() {
        txt.default_prompt.to_string()
    } else {
        prompt.trim().to_string()
    };
    ctx.prompt(PromptPatch {
        msg_override: Some(user_msg),
        system_notes: vec![txt.sys_prompt.to_string()],
        extra_parts: vec![Part::text(format!(
            "<news source=\"{src}\">\n{formatted}\n</news>"
        ))],
        ..Default::default()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rb_core::Request;
    use rb_core::dsl::parse;

    use super::*;
    use crate::skills::dispatch_message;
    use crate::testing::test_runtime;

    #[tokio::test]
    async fn news_passes_english_prose_without_explicit_source() {
        let rt = test_runtime();
        let prose = parse(Request {
            msg: "news about Nvidia today".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            dispatch_message(&rt, &prose, &prose.msg, Locale::En, 1000)
                .await
                .unwrap(),
            SkillOutcome::Pass
        );
    }

    #[test]
    fn news_dtos_tolerate_null_fields() {
        let v2ex: V2exTopic =
            serde_json::from_str(r#"{"title":null,"url":null,"replies":null,"node":null}"#)
                .unwrap();
        assert_eq!(v2ex.title, "");
        assert_eq!(v2ex.replies, 0);
        assert_eq!(v2ex.node.title, "");

        let hn_null: Option<HnStory> = serde_json::from_str("null").unwrap();
        assert!(hn_null.is_none());

        let hn_fields: HnStory = serde_json::from_str(
            r#"{"id":null,"title":null,"url":null,"score":null,"descendants":null}"#,
        )
        .unwrap();
        assert_eq!(hn_fields.id, 0);
        assert_eq!(hn_fields.title, "");

        let gh: GhSearchResp = serde_json::from_str(
            r#"{"items":[{"full_name":null,"stargazers_count":null,"html_url":null}]}"#,
        )
        .unwrap();
        assert_eq!(gh.items.len(), 1);
        assert_eq!(gh.items[0].full_name, "");

        let gh_null_items: GhSearchResp = serde_json::from_str(r#"{"items":null}"#).unwrap();
        assert_eq!(gh_null_items.items.len(), 0);
    }
}
