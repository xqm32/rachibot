//! Genius Invokation TCG card fuzzy-match & image rendering adapter.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use rb_core::{DomainError, ErrorKind, Result, json_struct, locale_text};
use serde::Serialize;
use tokio::sync::Mutex;
use url::Url;

use crate::http::{HTTP_TEXT, HttpClients, send_bytes, send_json, service_not_configured};

locale_text!(TEXT (CardsText) => {
    missing_url: {
        zh: "卡牌渲染结果缺少图片链接",
        en: "Card render response missing image URL",
    },
    empty_image: {
        zh: "渲染卡图内容为空",
        en: "Rendered card image body is empty",
    },
    not_found: {
        zh: "未找到匹配「{query}」的卡牌",
        en: "Card not found for \"{query}\"",
    },
});

const MAX_CARD_RESP_BYTES: usize = 12 << 20;
const VERSION_CACHE_TTL: Duration = Duration::from_secs(300);
const DEFAULT_VERSION_URL: &str = "https://beta.play.piovium.org/api/version";
const DEFAULT_RENDER_URL: &str = "https://card-img-renderer.7shengzhaohuan.online/render";

/// Output of rendering a card query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardRenderOutput {
    Image(Bytes),
    Suggestions(Vec<String>),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CardRenderRequest<'a> {
    id: i64,
    version: &'a str,
    author_image_url: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    author_name: &'a str,
    render_format: &'a str,
    render_quality: f64,
    language: &'a str,
    display_id: bool,
}

json_struct! {
    struct FuzzyMatchResponse {
        matched: bool,
        fallback: Vec<Vec<String>>,
        query: String,
    }
}

json_struct! {
    struct RenderUrlResponse {
        url: String,
    }
}

json_struct! {
    #[serde(rename_all = "camelCase")]
    struct VersionResponse {
        current_game_version: String,
    }
}

/// Card fuzzy-match and image renderer with 5-minute singleflight-like version caching.
const CARD_REQ_TIMEOUT: Duration = Duration::from_secs(15);

const VERSION_FAILURE_COOLDOWN: Duration = Duration::from_secs(60);

#[derive(Debug, Default)]
struct VersionCacheState {
    version: Option<(String, Instant)>,
    failed_at: Option<Instant>,
}

#[derive(Debug, Clone)]
pub struct CardRenderer {
    fuzzy_match_url: String,
    cer: String,
    http: HttpClients,
    cached_version: Arc<Mutex<VersionCacheState>>,
}

impl CardRenderer {
    pub fn new(
        fuzzy_match_url: impl Into<String>,
        cer: impl Into<String>,
        http: HttpClients,
    ) -> Self {
        Self {
            fuzzy_match_url: fuzzy_match_url.into(),
            cer: cer.into(),
            http,
            cached_version: Arc::new(Mutex::new(VersionCacheState::default())),
        }
    }

    pub fn configured(&self) -> bool {
        !self.fuzzy_match_url.trim().is_empty()
    }

    /// Resolves `query` and returns either rendered WebP bytes or fuzzy fallback suggestions.
    pub async fn render_card(&self, query: &str, is_chs: bool) -> Result<CardRenderOutput> {
        if !self.configured() {
            return Err(service_not_configured("FUZZY_MATCH_URL"));
        }
        let fuzzy = self.fuzzy_match(query).await?;
        if !fuzzy.matched {
            let mut out = Vec::with_capacity(fuzzy.fallback.len());
            for pair in &fuzzy.fallback {
                let name = if pair.is_empty() {
                    ""
                } else if is_chs {
                    pair[0].trim()
                } else if pair.len() > 1 && !pair[1].trim().is_empty() {
                    pair[1].trim()
                } else {
                    pair[0].trim()
                };
                if !name.is_empty() {
                    out.push(name.to_string());
                }
            }
            if out.is_empty() {
                return Err(DomainError::i18n_tpl(
                    ErrorKind::NotFound,
                    |loc| TEXT.get(loc).not_found,
                    &[("query", query)],
                ));
            }
            return Ok(CardRenderOutput::Suggestions(out));
        }

        let id: i64 = fuzzy.query.trim().parse().map_err(|_| {
            DomainError::i18n_tpl(
                ErrorKind::Internal,
                |loc| TEXT.get(loc).not_found,
                &[("query", query)],
            )
        })?;
        let bytes = self.render_card_image(id, is_chs).await?;
        Ok(CardRenderOutput::Image(bytes))
    }

    async fn fuzzy_match(&self, query: &str) -> Result<FuzzyMatchResponse> {
        let mut u = Url::parse(&self.fuzzy_match_url)
            .map_err(|e| map_transport_error_url("FuzzyMatch", e))?;
        u.query_pairs_mut().append_pair("query", query);
        send_json(
            "CardSearch",
            self.http.trusted.get(u).timeout(CARD_REQ_TIMEOUT),
            MAX_CARD_RESP_BYTES,
        )
        .await
    }

    async fn render_card_image(&self, id: i64, is_chs: bool) -> Result<Bytes> {
        let (version, author_name) = if self.cer.is_empty() {
            ("beta".to_string(), "Latest Beta Version")
        } else {
            (self.resolve_game_version().await?, "")
        };

        let lang = if is_chs { "CHS" } else { "EN" };
        let req_body = CardRenderRequest {
            id,
            version: &version,
            author_image_url: "https://7s-1304005994.cos.ap-singapore.myqcloud.com/clezn.jpg",
            author_name,
            render_format: "webp",
            render_quality: 0.75,
            language: lang,
            display_id: false,
        };
        let rendered: RenderUrlResponse = send_json(
            "CardRender",
            self.http
                .public_post(DEFAULT_RENDER_URL)?
                .json(&req_body)
                .timeout(CARD_REQ_TIMEOUT),
            MAX_CARD_RESP_BYTES,
        )
        .await?;
        let img_url = rendered.url.trim();
        if img_url.is_empty() {
            return Err(DomainError::i18n(ErrorKind::Unavailable, |loc| {
                TEXT.get(loc).missing_url
            }));
        }

        let _permit = self.http.acquire_media_permit().await?;
        let img_bytes = send_bytes(
            "CardImage",
            self.http.public_get(img_url)?.timeout(CARD_REQ_TIMEOUT),
            MAX_CARD_RESP_BYTES,
        )
        .await?;
        if img_bytes.is_empty() {
            return Err(DomainError::i18n(ErrorKind::Unavailable, |loc| {
                TEXT.get(loc).empty_image
            }));
        }
        Ok(img_bytes)
    }

    async fn resolve_game_version(&self) -> Result<String> {
        let mut guard = self.cached_version.lock().await;
        if let Some((ver, at)) = guard.version.as_ref()
            && at.elapsed() < VERSION_CACHE_TTL
        {
            return Ok(ver.clone());
        }
        if let Some(failed_at) = guard.failed_at
            && failed_at.elapsed() < VERSION_FAILURE_COOLDOWN
        {
            if let Some((stale, _)) = guard.version.as_ref() {
                return Ok(stale.clone());
            }
            return Err(DomainError::unavailable(
                "CardVersion temporarily unavailable (cooldown)",
            ));
        }
        let fetched = async {
            let v: VersionResponse = send_json(
                "CardVersion",
                self.http
                    .public_get(DEFAULT_VERSION_URL)?
                    .timeout(CARD_REQ_TIMEOUT),
                MAX_CARD_RESP_BYTES,
            )
            .await?;
            let trimmed = v.current_game_version.trim();
            if trimmed.is_empty() {
                return Err(DomainError::i18n_tpl(
                    ErrorKind::Unavailable,
                    |loc| HTTP_TEXT.get(loc).upstream_empty_reply,
                    &[("service", "CardVersion")],
                ));
            }
            Ok(trimmed.to_string())
        }
        .await;
        match fetched {
            Ok(ver) => {
                guard.version = Some((ver.clone(), Instant::now()));
                guard.failed_at = None;
                Ok(ver)
            }
            Err(err) => {
                guard.failed_at = Some(Instant::now());
                if let Some((stale, _)) = guard.version.as_ref() {
                    tracing::warn!(error = %err, "CardVersion refresh failed; serving stale cached version");
                    Ok(stale.clone())
                } else {
                    Err(err)
                }
            }
        }
    }
}

fn map_transport_error_url(service: &str, err: url::ParseError) -> DomainError {
    let err_str = err.to_string();
    DomainError::i18n_wrap(
        ErrorKind::InvalidInput,
        |loc| HTTP_TEXT.get(loc).upstream_transport,
        &[("service", service), ("err", &err_str)],
        err,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_wire_dtos_tolerate_null_fields() {
        let matched: FuzzyMatchResponse =
            serde_json::from_str(r#"{"matched":null,"fallback":null,"query":null}"#).unwrap();
        let _ = matched;

        let rendered: RenderUrlResponse = serde_json::from_str(r#"{"url":null}"#).unwrap();
        assert_eq!(rendered.url, "");

        let version: VersionResponse =
            serde_json::from_str(r#"{"currentGameVersion":null}"#).unwrap();
        assert_eq!(version.current_game_version, "");
    }
}
