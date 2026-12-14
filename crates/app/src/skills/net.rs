//! Shared bounded HTTP transport, UA/header builders, and encoding helpers for skills.

use bytes::Bytes;
use rb_core::{DomainError, Result};
use reqwest::Client;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::infra::HttpClients;
use crate::infra::http::{send_bytes as http_send_bytes, send_json as http_send_json};

/// Maximum response body read by utility skills (`4 MiB`).
pub(crate) const MAX_SKILL_RESP_BYTES: usize = 4 << 20;

/// Default desktop browser User-Agent for upstream web APIs.
pub(crate) const BROWSER_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// Default application User-Agent for REST APIs.
pub(crate) const APP_UA: &str = "rachibot/1.0";

/// Checks whether a slug contains only safe path characters (`A-Za-z0-9._-`, non-empty, not `.` or `..`).
pub(crate) fn is_safe_slug(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn build_header_map(headers: &[(&str, &str)]) -> Result<HeaderMap> {
    let mut hdrs = HeaderMap::new();
    for &(k, v) in headers {
        let name = HeaderName::from_bytes(k.as_bytes())
            .map_err(|e| DomainError::internal(format!("invalid header name {k:?}: {e}")))?;
        let val = HeaderValue::from_str(v)
            .map_err(|e| DomainError::internal(format!("invalid header value: {e}")))?;
        hdrs.insert(name, val);
    }
    Ok(hdrs)
}

/// Builds standard GitHub REST API headers with optional Bearer PAT authentication.
pub(crate) fn github_headers(token: &str) -> Vec<(&'static str, String)> {
    let mut hdrs = vec![
        ("Accept", "application/vnd.github+json".to_string()),
        ("X-GitHub-Api-Version", "2022-11-28".to_string()),
        ("User-Agent", APP_UA.to_string()),
    ];
    let tok = token.trim();
    if !tok.is_empty() {
        hdrs.push(("Authorization", format!("Bearer {tok}")));
    }
    hdrs
}

const SKILL_REQ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Executes a bounded HTTP request via the supplied trusted `Client` with deferred-i18n error mapping.
pub(crate) async fn fetch_bytes(
    client: &Client,
    method: reqwest::Method,
    url: &str,
    headers: &[(&str, &str)],
    max_bytes: usize,
) -> Result<Bytes> {
    let hdrs = build_header_map(headers)?;
    http_send_bytes(
        "Upstream API",
        client
            .request(method, url)
            .headers(hdrs)
            .timeout(SKILL_REQ_TIMEOUT),
        max_bytes,
    )
    .await
}

/// Executes an SSRF-validated GET and JSON-decodes `T` using [`HttpClients`].
pub(crate) async fn fetch_public_json<T: DeserializeOwned>(
    http: &HttpClients,
    url: &str,
    headers: &[(&str, &str)],
) -> Result<T> {
    fetch_public_json_limited(http, url, headers, MAX_SKILL_RESP_BYTES).await
}

/// Executes a bounded SSRF-validated GET and JSON-decodes `T` using [`HttpClients`].
pub(crate) async fn fetch_public_json_limited<T: DeserializeOwned>(
    http: &HttpClients,
    url: &str,
    headers: &[(&str, &str)],
    max_bytes: usize,
) -> Result<T> {
    let hdrs = build_header_map(headers)?;
    let req = http
        .public_get(url)?
        .headers(hdrs)
        .timeout(SKILL_REQ_TIMEOUT);
    http_send_json("Upstream URL", req, max_bytes).await
}

/// Executes an SSRF-validated bounded HTTP POST with an explicit timeout and JSON-decodes `T`.
pub(crate) async fn post_public_json_timeout<B: Serialize, T: DeserializeOwned>(
    http: &HttpClients,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&B>,
    timeout: std::time::Duration,
) -> Result<T> {
    let hdrs = build_header_map(headers)?;
    let mut req = http.public_post(url)?.headers(hdrs).timeout(timeout);
    if let Some(payload) = body {
        req = req.json(payload);
    }
    http_send_json("Upstream URL", req, MAX_SKILL_RESP_BYTES).await
}

/// Executes a bounded HTTP GET and decodes JSON into `T`.
pub(crate) async fn fetch_json<T: DeserializeOwned>(
    client: &Client,
    url: &str,
    headers: &[(&str, &str)],
) -> Result<T> {
    let hdrs = build_header_map(headers)?;
    http_send_json(
        "Upstream API",
        client.get(url).headers(hdrs).timeout(SKILL_REQ_TIMEOUT),
        MAX_SKILL_RESP_BYTES,
    )
    .await
}

/// Executes a bounded HTTP POST (with optional JSON body) and decodes JSON into `T`.
pub(crate) async fn post_json<B: Serialize, T: DeserializeOwned>(
    client: &Client,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&B>,
) -> Result<T> {
    post_json_timeout(client, url, headers, body, SKILL_REQ_TIMEOUT).await
}

/// Executes a bounded HTTP POST with an explicit request timeout and decodes JSON into `T`.
pub(crate) async fn post_json_timeout<B: Serialize, T: DeserializeOwned>(
    client: &Client,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&B>,
    timeout: std::time::Duration,
) -> Result<T> {
    let hdrs = build_header_map(headers)?;
    let mut req = client.post(url).headers(hdrs).timeout(timeout);
    if let Some(payload) = body {
        req = req.json(payload);
    }
    http_send_json("Upstream API", req, MAX_SKILL_RESP_BYTES).await
}

/// Percent-encodes arbitrary UTF-8 string bytes as query/path component (RFC 3986 `%XX`).
pub(crate) fn percent_encode_component(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[(b >> 4) as usize]));
            out.push(char::from(HEX[(b & 0x0f) as usize]));
        }
    }
    out
}
