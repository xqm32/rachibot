//! Lightweight S3-compatible client built on pure-Rust `hmac` + `sha2` `SigV4` + `quick-xml` + `reqwest`.
//!
//! Avoids pulling `aws-sdk-s3` / `aws-smithy-*` runtime bloat while supporting `ListObjectsV2`,
//! `GetObject`, `PutObject`, and query-string `PresignGet`.

use std::collections::BTreeMap;
use std::time::Duration;

use bytes::Bytes;
use hmac::{Hmac, KeyInit, Mac};

use rb_core::media::{collapse_whitespace, encode_hex_lower};
use rb_core::{DomainError, ErrorKind, Result};
use reqwest::Client;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use tracing::Instrument as _;
use url::Url;

use crate::config::S3Config;
use crate::infra::http::{
    map_decode_error, map_http_status_error, map_transport_error, read_bytes_limited_for,
    read_bytes_prefix, service_not_configured,
};

const MAX_LIST_OBJECTS: usize = 1000;
const MAX_LIST_PAGES: usize = 20;
const MAX_S3_JSON_BYTES: usize = 16 << 20;
const MAX_S3_XML_BYTES: usize = 4 << 20;

/// Object metadata returned by [`S3Client::list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectInfo {
    pub key: String,
    pub last_modified: String,
    pub size: i64,
}

/// Thin S3-compatible object storage adapter.
#[derive(Debug, Clone)]
pub struct S3Client {
    cfg: S3Config,
    http: Client,
}

impl S3Client {
    pub const fn new(cfg: S3Config, http: Client) -> Self {
        Self { cfg, http }
    }

    pub fn configured(&self) -> bool {
        self.cfg.configured()
    }

    fn require_ready(&self) -> Result<()> {
        if !self.configured() {
            return Err(service_not_configured("S3"));
        }
        Ok(())
    }

    fn region(&self) -> &str {
        if self.cfg.endpoint.is_empty() && (self.cfg.region.is_empty() || self.cfg.region == "auto")
        {
            "us-east-1"
        } else if self.cfg.region.is_empty() {
            "auto"
        } else {
            &self.cfg.region
        }
    }

    fn is_managed_vhost_base_host(host: &str) -> bool {
        let lower = host.to_ascii_lowercase();
        lower == "t3.storageapi.dev"
            || lower.ends_with(".storageapi.dev")
            || lower == "t3.storage.dev"
            || lower.ends_with(".storage.dev")
            || lower.ends_with(".tigris.dev")
            || lower.ends_with(".amazonaws.com")
            || lower.ends_with(".aliyuncs.com")
    }

    fn should_use_path_style(&self, url: &Url, host: &str) -> bool {
        if let Some(forced) = self.cfg.force_path_style {
            return forced;
        }
        if !matches!(url.path(), "" | "/") {
            return true;
        }
        if !is_dns_label_bucket(&self.cfg.bucket) {
            return true;
        }
        if host.eq_ignore_ascii_case("localhost")
            || host.parse::<std::net::IpAddr>().is_ok()
            || host.starts_with('[')
        {
            return true;
        }
        !Self::is_managed_vhost_base_host(host)
    }

    fn build_base_url(&self) -> Result<(Url, bool)> {
        if self.cfg.endpoint.is_empty() {
            let region = self.region();
            let use_path =
                self.cfg.force_path_style == Some(true) || !is_dns_label_bucket(&self.cfg.bucket);
            let (base, append_bucket) = if use_path {
                (format!("https://s3.{region}.amazonaws.com"), true)
            } else {
                (
                    format!("https://{}.s3.{region}.amazonaws.com", self.cfg.bucket),
                    false,
                )
            };
            let url = Url::parse(&base).map_err(|e| {
                DomainError::wrap(ErrorKind::InvalidInput, format!("invalid s3 url: {e}"), e)
            })?;
            return Ok((url, append_bucket));
        }

        let trimmed = self.cfg.endpoint.trim().trim_end_matches('/');
        let mut url = Url::parse(trimmed).map_err(|e| {
            DomainError::wrap(
                ErrorKind::InvalidInput,
                format!("invalid s3 endpoint: {e}"),
                e,
            )
        })?;
        let host = url
            .host_str()
            .ok_or_else(|| DomainError::bad_input("s3 endpoint missing host"))?
            .to_string();
        if self.cfg.force_path_style == Some(true) {
            return Ok((url, true));
        }
        if self.should_use_path_style(&url, &host) {
            return Ok((url, true));
        }
        let bucket_prefix = format!("{}.", self.cfg.bucket);
        if host.len() > bucket_prefix.len()
            && host
                .get(..bucket_prefix.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(&bucket_prefix))
        {
            let suffix = host.get(bucket_prefix.len()..).unwrap_or_default();
            if Self::is_managed_vhost_base_host(suffix)
                || (self.cfg.force_path_style == Some(false) && suffix.contains('.'))
            {
                return Ok((url, false));
            }
        }
        let vhost = format!("{}.{host}", self.cfg.bucket);
        url.set_host(Some(&vhost)).map_err(|e| {
            DomainError::wrap(
                ErrorKind::InvalidInput,
                format!("invalid s3 virtual host: {e}"),
                e,
            )
        })?;
        Ok((url, false))
    }

    fn object_url(&self, key: &str) -> Result<Url> {
        let (mut url, append_bucket) = self.build_base_url()?;
        let base_path = url.path().trim_end_matches('/');
        let mut encoded_path = String::from(base_path);
        if append_bucket {
            encoded_path.push('/');
            encoded_path.push_str(&aws_uri_encode_bytes(self.cfg.bucket.as_bytes(), true));
        }
        let trimmed_key = key.trim_start_matches('/');
        if trimmed_key.is_empty() {
            return Err(DomainError::bad_input("s3 object key must not be empty"));
        }
        if trimmed_key.split('/').any(|seg| matches!(seg, "." | "..")) {
            return Err(DomainError::bad_input(
                "s3 object key must not contain '.' or '..' path segments",
            ));
        }
        encoded_path.push('/');
        encoded_path.push_str(&aws_uri_encode_bytes(trimmed_key.as_bytes(), false));
        if encoded_path.is_empty() {
            encoded_path.push('/');
        }
        url.set_path(&encoded_path);
        Ok(url)
    }

    fn list_url(&self, prefix: &str, continuation: Option<&str>) -> Result<Url> {
        let (mut url, append_bucket) = self.build_base_url()?;
        if append_bucket {
            let base_path = url.path().trim_end_matches('/');
            let encoded = format!(
                "{base_path}/{}",
                aws_uri_encode_bytes(self.cfg.bucket.as_bytes(), true)
            );
            url.set_path(&encoded);
        } else if url.path().is_empty() {
            url.set_path("/");
        }
        let mut pairs = vec![("list-type", "2")];
        if !prefix.is_empty() {
            pairs.push(("prefix", prefix));
        }
        if let Some(tok) = continuation {
            pairs.push(("continuation-token", tok));
        }
        url.set_query(Some(&canonical_query(&pairs)));
        Ok(url)
    }

    fn sign_headers(
        &self,
        method: &str,
        url: &Url,
        extra_headers: &[(&str, &str)],
        payload: &[u8],
    ) -> Result<HeaderMap> {
        self.sign_headers_at(
            method,
            url,
            extra_headers,
            payload,
            rb_core::time::now_unix_secs(),
        )
    }

    fn sign_headers_at(
        &self,
        method: &str,
        url: &Url,
        extra_headers: &[(&str, &str)],
        payload: &[u8],
        unix_secs: i64,
    ) -> Result<HeaderMap> {
        let payload_hash = encode_hex_lower(&Sha256::digest(payload));
        let (amz_date, date_stamp) = rb_core::time::format_sigv4_timestamps(unix_secs);
        let region = self.region();
        let scope = format!("{date_stamp}/{region}/s3/aws4_request");
        let host_header = host_header_value(url)?;

        let mut canonical_map: BTreeMap<String, String> = BTreeMap::new();
        canonical_map.insert("host".to_string(), collapse_whitespace(&host_header));
        canonical_map.insert("x-amz-content-sha256".to_string(), payload_hash.clone());
        canonical_map.insert("x-amz-date".to_string(), amz_date.clone());
        for &(k, v) in extra_headers {
            canonical_map.insert(k.to_ascii_lowercase(), collapse_whitespace(v));
        }

        let mut canonical_headers = String::new();
        let mut signed_keys = Vec::with_capacity(canonical_map.len());
        for (k, v) in &canonical_map {
            canonical_headers.push_str(k);
            canonical_headers.push(':');
            canonical_headers.push_str(v);
            canonical_headers.push('\n');
            signed_keys.push(k.as_str());
        }
        let signed_headers = signed_keys.join(";");

        let uri = canonical_uri(url);
        let qs_owned = raw_query_pairs(url);
        let qs_refs: Vec<(&str, &str)> = qs_owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let query = canonical_query(&qs_refs);

        let canonical_request = format!(
            "{method}\n{uri}\n{query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
        );
        let hashed_request = encode_hex_lower(&Sha256::digest(canonical_request.as_bytes()));
        let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{hashed_request}");

        let signing_key = derive_signing_key(
            self.cfg.secret_access_key.as_str(),
            &date_stamp,
            region,
            "s3",
        )?;
        let signature = encode_hex_lower(&hmac_sha256(&signing_key, string_to_sign.as_bytes())?);
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            self.cfg.access_key_id
        );

        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-amz-content-sha256"),
            HeaderValue::from_str(&payload_hash)
                .map_err(|e| DomainError::internal(format!("header value: {e}")))?,
        );
        headers.insert(
            HeaderName::from_static("x-amz-date"),
            HeaderValue::from_str(&amz_date)
                .map_err(|e| DomainError::internal(format!("header value: {e}")))?,
        );
        headers.insert(
            reqwest::header::AUTHORIZATION,
            HeaderValue::from_str(&authorization)
                .map_err(|e| DomainError::internal(format!("authorization header: {e}")))?,
        );
        for &(k, v) in extra_headers {
            let name = HeaderName::from_bytes(k.as_bytes())
                .map_err(|e| DomainError::internal(format!("header name: {e}")))?;
            let val = HeaderValue::from_str(v)
                .map_err(|e| DomainError::internal(format!("header value: {e}")))?;
            headers.insert(name, val);
        }
        Ok(headers)
    }

    /// Lists up to 1000 objects matching `prefix` using `ListObjectsV2`.
    pub async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>> {
        self.require_ready()?;
        let span = tracing::info_span!(
            "s3.list",
            otel.kind = "client",
            aws.s3.bucket = %self.cfg.bucket,
            aws.s3.prefix = prefix,
        );
        async move {
            let mut out = Vec::new();
            let mut continuation: Option<String> = None;
            let mut pages = 0usize;

            loop {
                if pages >= MAX_LIST_PAGES {
                    tracing::warn!(
                        bucket = %self.cfg.bucket,
                        prefix,
                        pages,
                        "s3 list truncated at max page limit"
                    );
                    break;
                }
                pages += 1;

                let url = self.list_url(prefix, continuation.as_deref())?;
                let headers = self.sign_headers("GET", &url, &[], b"")?;
                let resp = self
                    .http
                    .get(url)
                    .headers(headers)
                    .timeout(std::time::Duration::from_secs(30))
                    .send()
                    .await
                    .map_err(|e| map_transport_error("S3 ListObjectsV2", &e))?;
                let status = resp.status();
                if !status.is_success() {
                    let err_body = read_bytes_prefix(resp, 64 * 1024).await;
                    return Err(map_s3_status_error(
                        "S3 ListObjectsV2",
                        status.as_u16(),
                        &err_body,
                    ));
                }
                let body =
                    read_bytes_limited_for("S3 ListObjectsV2", resp, MAX_S3_XML_BYTES).await?;
                let parsed = parse_list_objects_xml(&body)?;
                let total_in_page = parsed.contents.len();
                for (idx, item) in parsed.contents.into_iter().enumerate() {
                    out.push(ObjectInfo {
                        key: item.key,
                        last_modified: item.last_modified,
                        size: item.size,
                    });
                    if out.len() >= MAX_LIST_OBJECTS {
                        if parsed.is_truncated || idx + 1 < total_in_page {
                            tracing::warn!(
                                bucket = %self.cfg.bucket,
                                prefix,
                                limit = MAX_LIST_OBJECTS,
                                "s3 list truncated at max object limit"
                            );
                        }
                        return Ok(out);
                    }
                }
                if !parsed.is_truncated {
                    break;
                }
                let next_tok = parsed.next_continuation_token.filter(|s| !s.is_empty());
                if next_tok.is_none() || next_tok == continuation {
                    if next_tok.is_some() {
                        tracing::warn!(
                            bucket = %self.cfg.bucket,
                            prefix,
                            "s3 list returned repeating continuation token"
                        );
                    }
                    break;
                }
                continuation = next_tok;
            }
            Ok(out)
        }
        .instrument(span)
        .await
    }

    /// Downloads and JSON-decodes `key` up to `16 MiB`.
    pub async fn get_json<T: DeserializeOwned>(&self, key: &str) -> Result<T> {
        self.require_ready()?;
        let span = tracing::info_span!(
            "s3.get",
            otel.kind = "client",
            aws.s3.bucket = %self.cfg.bucket,
            aws.s3.key = key,
        );
        async move {
            let url = self.object_url(key)?;
            let headers = self.sign_headers("GET", &url, &[], b"")?;
            let resp = self
                .http
                .get(url)
                .headers(headers)
                .timeout(std::time::Duration::from_secs(30))
                .send()
                .await
                .map_err(|e| map_transport_error("S3 GetObject", &e))?;
            let status = resp.status();
            if !status.is_success() {
                let err_body = read_bytes_prefix(resp, 64 * 1024).await;
                return Err(map_s3_status_error(
                    "S3 GetObject",
                    status.as_u16(),
                    &err_body,
                ));
            }
            let body = read_bytes_limited_for("S3", resp, MAX_S3_JSON_BYTES)
                .await
                .map_err(|e| {
                    if e.kind() == ErrorKind::InvalidInput {
                        DomainError::unprocessable(format!(
                            "s3 object {key:?} exceeds {MAX_S3_JSON_BYTES}-byte JSON limit"
                        ))
                    } else {
                        e
                    }
                })?;
            serde_json::from_slice(&body).map_err(|e| map_decode_error("S3 GetObject", e))
        }
        .instrument(span)
        .await
    }

    /// Uploads `data` to `key` and drops `data` upon completion.
    pub async fn put(&self, key: &str, data: Bytes, content_type: &str) -> Result<()> {
        self.require_ready()?;
        let span = tracing::info_span!(
            "s3.put",
            otel.kind = "client",
            aws.s3.bucket = %self.cfg.bucket,
            aws.s3.key = key,
            content_length = data.len(),
        );
        async move {
            let url = self.object_url(key)?;
            let mut extra = Vec::new();
            if !content_type.is_empty() {
                extra.push(("content-type", content_type));
            }
            let headers = self.sign_headers("PUT", &url, &extra, &data)?;
            let resp = self
                .http
                .put(url)
                .headers(headers)
                .timeout(std::time::Duration::from_secs(60))
                .body(data)
                .send()
                .await
                .map_err(|e| map_transport_error("S3 PutObject", &e))?;
            let status = resp.status();
            if !status.is_success() {
                let body = read_bytes_prefix(resp, 64 * 1024).await;
                return Err(map_s3_status_error("S3 PutObject", status.as_u16(), &body));
            }
            Ok(())
        }
        .instrument(span)
        .await
    }

    /// Generates a `SigV4` presigned GET URL valid for `expiry` (defaults to 1h if zero).
    pub fn presign_get(&self, key: &str, expiry: Duration) -> Result<String> {
        self.presign_get_at(key, expiry, rb_core::time::now_unix_secs())
    }

    fn presign_get_at(&self, key: &str, expiry: Duration, unix_secs: i64) -> Result<String> {
        self.require_ready()?;
        let expiry_secs = if expiry.is_zero() {
            3600
        } else {
            expiry.as_secs().clamp(1, 604_800)
        };
        let mut url = self.object_url(key)?;
        self.presign_url_at(&mut url, Duration::from_secs(expiry_secs), unix_secs)?;
        Ok(url.to_string())
    }

    fn presign_url_at(&self, url: &mut Url, expiry: Duration, unix_secs: i64) -> Result<()> {
        let host_header = collapse_whitespace(&host_header_value(url)?);
        let (amz_date, date_stamp) = rb_core::time::format_sigv4_timestamps(unix_secs);
        let region = self.region();
        let scope = format!("{date_stamp}/{region}/s3/aws4_request");
        let credential = format!("{}/{scope}", self.cfg.access_key_id);
        let expires_str = expiry.as_secs().to_string();

        let mut pairs = raw_query_pairs(url);
        pairs.extend([
            (
                "X-Amz-Algorithm".to_string(),
                "AWS4-HMAC-SHA256".to_string(),
            ),
            ("X-Amz-Credential".to_string(), credential),
            ("X-Amz-Date".to_string(), amz_date.clone()),
            ("X-Amz-Expires".to_string(), expires_str),
            ("X-Amz-SignedHeaders".to_string(), "host".to_string()),
        ]);
        let pair_refs: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let canonical_qs = canonical_query(&pair_refs);

        let uri = canonical_uri(url);
        let canonical_headers = format!("host:{host_header}\n");
        let canonical_request =
            format!("GET\n{uri}\n{canonical_qs}\n{canonical_headers}\nhost\nUNSIGNED-PAYLOAD");
        let hashed_request = encode_hex_lower(&Sha256::digest(canonical_request.as_bytes()));
        let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{hashed_request}");

        let signing_key = derive_signing_key(
            self.cfg.secret_access_key.as_str(),
            &date_stamp,
            region,
            "s3",
        )?;
        let signature = encode_hex_lower(&hmac_sha256(&signing_key, string_to_sign.as_bytes())?);
        let full_query = format!("{canonical_qs}&X-Amz-Signature={signature}");
        url.set_query(Some(&full_query));
        Ok(())
    }
}

fn raw_query_pairs(url: &Url) -> Vec<(String, String)> {
    let Some(raw) = url.query() else {
        return Vec::new();
    };
    if raw.is_empty() {
        return Vec::new();
    }
    raw.split('&')
        .filter(|seg| !seg.is_empty())
        .map(|seg| {
            let (k, v) = seg.split_once('=').unwrap_or((seg, ""));
            (
                String::from_utf8_lossy(&percent_decode_path(k)).into_owned(),
                String::from_utf8_lossy(&percent_decode_path(v)).into_owned(),
            )
        })
        .collect()
}

fn is_dns_label_bucket(bucket: &str) -> bool {
    !bucket.is_empty()
        && bucket
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !bucket.starts_with('-')
        && !bucket.ends_with('-')
}

fn host_header_value(url: &Url) -> Result<String> {
    let host = url
        .host_str()
        .ok_or_else(|| DomainError::bad_input("s3 URL missing host"))?;
    Ok(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

fn aws_uri_encode_bytes(bytes: &[u8], encode_slash: bool) -> String {
    const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        let keep = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'~')
            || (!encode_slash && b == b'/');
        if keep {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX_UPPER[(b >> 4) as usize]));
            out.push(char::from(HEX_UPPER[(b & 0x0f) as usize]));
        }
    }
    out
}

fn percent_decode_path(path: &str) -> Vec<u8> {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn canonical_uri(url: &Url) -> String {
    let path = url.path();
    if path.is_empty() || path == "/" {
        return "/".to_string();
    }
    path.split('/')
        .map(|seg| {
            let decoded = percent_decode_path(seg);
            aws_uri_encode_bytes(&decoded, true)
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn canonical_query(pairs: &[(&str, &str)]) -> String {
    let mut encoded: Vec<(String, String)> = pairs
        .iter()
        .map(|&(k, v)| {
            (
                aws_uri_encode_bytes(k.as_bytes(), true),
                aws_uri_encode_bytes(v.as_bytes(), true),
            )
        })
        .collect();
    encoded.sort();
    encoded
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Result<[u8; 32]> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key)
        .map_err(|e| DomainError::internal(format!("init hmac-sha256: {e}")))?;
    mac.update(data);
    let digest = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Ok(out)
}

fn derive_signing_key(
    secret: &str,
    date_stamp: &str,
    region: &str,
    service: &str,
) -> Result<[u8; 32]> {
    let mut k_secret = Vec::with_capacity(4 + secret.len());
    k_secret.extend_from_slice(b"AWS4");
    k_secret.extend_from_slice(secret.as_bytes());
    let k_date = hmac_sha256(&k_secret, date_stamp.as_bytes())?;
    let k_region = hmac_sha256(&k_date, region.as_bytes())?;
    let k_service = hmac_sha256(&k_region, service.as_bytes())?;
    hmac_sha256(&k_service, b"aws4_request")
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct S3ErrorXml {
    code: String,
    message: String,
}

fn sanitize_s3_error_body(body: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?.trim();
    if !text.starts_with('<') {
        return None;
    }
    let parsed: S3ErrorXml = quick_xml::de::from_str(text).ok()?;
    let code = parsed.code.trim();
    let msg = parsed.message.trim();
    match (code.is_empty(), msg.is_empty()) {
        (false, false) if !msg.eq_ignore_ascii_case(code) => Some(format!("{code}: {msg}")),
        (false, _) => Some(code.to_string()),
        (true, false) => Some(msg.to_string()),
        (true, true) => None,
    }
}

fn map_s3_status_error(service: &str, status: u16, body: &[u8]) -> DomainError {
    if let Some(clean) = sanitize_s3_error_body(body) {
        return map_http_status_error(service, status, clean.as_bytes());
    }
    let text = std::str::from_utf8(body).unwrap_or("").trim();
    if text.starts_with('<') {
        return map_http_status_error(service, status, &[]);
    }
    map_http_status_error(service, status, body)
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct ListBucketResultXml {
    is_truncated: bool,
    next_continuation_token: Option<String>,
    #[serde(default)]
    contents: Vec<ListObjectXml>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct ListObjectXml {
    key: String,
    last_modified: String,
    size: i64,
}

fn parse_list_objects_xml(xml_bytes: &[u8]) -> Result<ListBucketResultXml> {
    let text = std::str::from_utf8(xml_bytes).map_err(|e| {
        DomainError::wrap(
            ErrorKind::Unavailable,
            format!("invalid s3 xml utf8: {e}"),
            e,
        )
    })?;
    quick_xml::de::from_str(text).map_err(|e| {
        DomainError::wrap(
            ErrorKind::Unavailable,
            format!("parse s3 ListObjectsV2 xml: {e}"),
            e,
        )
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parse_list_objects_v2_xml() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
            <IsTruncated>true</IsTruncated>
            <NextContinuationToken>tok-2</NextContinuationToken>
            <Contents>
                <Key>logs/2026-12-11/a.json</Key>
                <LastModified>2026-12-11T00:00:00.000Z</LastModified>
                <Size>421</Size>
            </Contents>
        </ListBucketResult>"#;
        let parsed = parse_list_objects_xml(xml.as_bytes()).unwrap();
        assert!(parsed.is_truncated);
        assert_eq!(parsed.next_continuation_token.as_deref(), Some("tok-2"));
        assert_eq!(parsed.contents.len(), 1);
        assert_eq!(parsed.contents[0].key, "logs/2026-12-11/a.json");
        assert_eq!(parsed.contents[0].size, 421);
    }

    #[test]
    fn presign_get_produces_valid_sigv4_query() {
        let client = S3Client::new(
            S3Config {
                access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
                secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
                bucket: "rachibot".to_string(),
                endpoint: "https://r2.example.com".to_string(),
                region: "auto".to_string(),
                force_path_style: None,
            },
            Client::new(),
        );
        let url = client
            .presign_get("img/abc.png", Duration::from_secs(3600))
            .unwrap();
        assert!(url.starts_with("https://r2.example.com/rachibot/img/abc.png?"));
        assert!(url.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256"));
        assert!(url.contains("X-Amz-Expires=3600"));
        assert!(url.contains("X-Amz-Signature="));
    }

    #[test]
    fn tigris_endpoints_default_to_virtual_hosted_and_support_override() {
        let tigris = S3Client::new(
            S3Config {
                access_key_id: "tid_key".to_string(),
                secret_access_key: "tsec_key".into(),
                bucket: "my-bucket".to_string(),
                endpoint: "https://t3.storageapi.dev".to_string(),
                region: "auto".to_string(),
                force_path_style: None,
            },
            Client::new(),
        );
        assert_eq!(
            tigris.object_url("img/a:b c~d.png").unwrap().as_str(),
            "https://my-bucket.t3.storageapi.dev/img/a%3Ab%20c~d.png"
        );
        assert_eq!(
            tigris
                .list_url("prod/log 1~2", Some("tok+a=b"))
                .unwrap()
                .as_str(),
            "https://my-bucket.t3.storageapi.dev/?continuation-token=tok%2Ba%3Db&list-type=2&prefix=prod%2Flog%201~2"
        );
        let signed = tigris
            .presign_get("img/abc.png", Duration::from_secs(3600))
            .unwrap();
        assert!(signed.starts_with("https://my-bucket.t3.storageapi.dev/img/abc.png?"));

        // Endpoint already containing `<bucket>.` must not duplicate bucket subdomain or path.
        let pre_vhost = S3Client::new(
            S3Config {
                access_key_id: "tid_key".to_string(),
                secret_access_key: "tsec_key".into(),
                bucket: "my-bucket".to_string(),
                endpoint: "https://my-bucket.t3.storageapi.dev".to_string(),
                region: "auto".to_string(),
                force_path_style: None,
            },
            Client::new(),
        );
        assert_eq!(
            pre_vhost.object_url("img/abc.png").unwrap().as_str(),
            "https://my-bucket.t3.storageapi.dev/img/abc.png"
        );

        // Explicit `force_path_style = Some(true)` overrides auto-vhost.
        let forced_path = S3Client::new(
            S3Config {
                access_key_id: "tid_key".to_string(),
                secret_access_key: "tsec_key".into(),
                bucket: "my-bucket".to_string(),
                endpoint: "https://t3.storageapi.dev".to_string(),
                region: "auto".to_string(),
                force_path_style: Some(true),
            },
            Client::new(),
        );
        assert_eq!(
            forced_path.object_url("img/abc.png").unwrap().as_str(),
            "https://t3.storageapi.dev/my-bucket/img/abc.png"
        );
    }

    #[test]
    fn sigv4_matches_official_aws_s3_test_vectors() {
        // Official AWS S3 SigV4 docs vectors at 2013-05-24T00:00:00Z (unix 1369353600).
        let client = S3Client::new(
            S3Config {
                access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
                secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
                bucket: "examplebucket".to_string(),
                endpoint: String::new(),
                region: "us-east-1".to_string(),
                force_path_style: None,
            },
            Client::new(),
        );
        let url = Url::parse("https://examplebucket.s3.amazonaws.com/test.txt").unwrap();
        let headers = client
            .sign_headers_at("GET", &url, &[("range", "bytes=0-9")], b"", 1_369_353_600)
            .unwrap();
        assert_eq!(headers.get("x-amz-date").unwrap(), "20130524T000000Z");
        assert_eq!(
            headers.get("authorization").unwrap(),
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );

        let mut presign_url = url;
        client
            .presign_url_at(&mut presign_url, Duration::from_hours(24), 1_369_353_600)
            .unwrap();
        let presigned = presign_url.to_string();
        assert!(presigned.contains(
            "X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        ));
    }

    #[tokio::test]
    async fn put_sends_single_content_type_and_list_uses_rfc3986_query() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let mut captured = Vec::new();
            for i in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = sock.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                }
                captured.push(String::from_utf8_lossy(&raw).into_owned());
                let resp = if i == 0 {
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                } else {
                    let xml = r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        xml.len(),
                        xml
                    )
                };
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
            captured
        });

        let client = S3Client::new(
            S3Config {
                access_key_id: "tid_test".to_string(),
                secret_access_key: "tsec_test".into(),
                bucket: "test-bucket".to_string(),
                endpoint: format!("http://{addr}"),
                region: "auto".to_string(),
                force_path_style: None,
            },
            Client::new(),
        );
        client
            .put("img/hero.png", Bytes::from_static(b"pngbytes"), "image/png")
            .await
            .unwrap();
        let listed = client.list("dir with space/a~b").await.unwrap();
        assert_eq!(listed, []);

        let reqs = srv.await.unwrap();
        let put_req = &reqs[0];
        assert!(put_req.starts_with("PUT /test-bucket/img/hero.png HTTP/1.1\r\n"));
        let ct_count = put_req
            .lines()
            .filter(|l| l.to_ascii_lowercase().starts_with("content-type:"))
            .count();
        assert_eq!(
            ct_count, 1,
            "expected single content-type header:\n{put_req}"
        );
        assert!(
            put_req.contains("SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date")
        );

        let list_req = &reqs[1];
        assert!(list_req.contains("prefix=dir%20with%20space%2Fa~b"));
        assert!(!list_req.contains("prefix=dir+with+space"));
    }

    #[test]
    fn build_base_url_honors_explicit_force_path_style() {
        let client = S3Client::new(
            S3Config {
                access_key_id: "ak".to_string(),
                secret_access_key: "sk".into(),
                bucket: "assets".to_string(),
                endpoint: "https://assets.r2.example.com".to_string(),
                region: "auto".to_string(),
                force_path_style: Some(true),
            },
            Client::new(),
        );
        let (url, append_bucket) = client.build_base_url().unwrap();
        assert_eq!(url.as_str(), "https://assets.r2.example.com/");
        assert!(append_bucket);
        assert_eq!(
            client.object_url("img/a.png").unwrap().as_str(),
            "https://assets.r2.example.com/assets/img/a.png"
        );

        let aws_auto = S3Client::new(
            S3Config {
                access_key_id: "ak".to_string(),
                secret_access_key: "sk".into(),
                bucket: "my.dotted.bucket".to_string(),
                endpoint: String::new(),
                region: "auto".to_string(),
                force_path_style: None,
            },
            Client::new(),
        );
        assert_eq!(aws_auto.region(), "us-east-1");
        assert_eq!(
            aws_auto.object_url("img/a+b.png").unwrap().as_str(),
            "https://s3.us-east-1.amazonaws.com/my.dotted.bucket/img/a%2Bb.png"
        );
        let q_url = Url::parse("https://examplebucket.s3.amazonaws.com/obj?k=a+b").unwrap();
        assert_eq!(
            raw_query_pairs(&q_url),
            vec![("k".to_string(), "a+b".to_string())]
        );
    }

    fn test_s3_client(bucket: &str, endpoint: &str, force_path_style: Option<bool>) -> S3Client {
        S3Client::new(
            S3Config {
                access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
                secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
                bucket: bucket.to_string(),
                endpoint: endpoint.to_string(),
                region: "auto".to_string(),
                force_path_style,
            },
            Client::new(),
        )
    }

    #[test]
    fn object_url_rejects_dot_and_dotdot_segments() {
        let client = test_s3_client("assets", "http://127.0.0.1:9000", Some(true));
        for bad in [".", "..", "../other/secret", "./foo", "a/../b", "a/."] {
            assert!(
                client.object_url(bad).is_err(),
                "key {bad:?} should be rejected"
            );
        }
        assert_eq!(
            client
                .object_url("dir/.well-known/a..b.txt")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:9000/assets/dir/.well-known/a..b.txt"
        );
    }

    #[test]
    fn object_url_handles_r2_t3_s3_and_minio_hosts() {
        // Cloudflare R2: custom host always defaults to path-style even if prefixed with bucket name.
        let r2_base = test_s3_client("mybucket", "https://acct.r2.cloudflarestorage.com", None);
        assert_eq!(
            r2_base.object_url("dir/f.png").unwrap().as_str(),
            "https://acct.r2.cloudflarestorage.com/mybucket/dir/f.png"
        );
        let r2_prefixed = test_s3_client(
            "mybucket",
            "https://mybucket.r2.cloudflarestorage.com",
            None,
        );
        assert_eq!(
            r2_prefixed.object_url("dir/f.png").unwrap().as_str(),
            "https://mybucket.r2.cloudflarestorage.com/mybucket/dir/f.png"
        );
        let r2_forced_vhost = test_s3_client(
            "mybucket",
            "https://mybucket.r2.cloudflarestorage.com",
            Some(false),
        );
        assert_eq!(
            r2_forced_vhost.object_url("dir/f.png").unwrap().as_str(),
            "https://mybucket.r2.cloudflarestorage.com/dir/f.png"
        );

        // Tigris t3: bucket named "t3" on endpoint t3.storageapi.dev must still prepend bucket label.
        let t3_bucket = test_s3_client("t3", "https://t3.storageapi.dev", None);
        assert_eq!(
            t3_bucket.object_url("dir/f.png").unwrap().as_str(),
            "https://t3.t3.storageapi.dev/dir/f.png"
        );
        let t3_already_vhost =
            test_s3_client("mybucket", "https://mybucket.t3.storageapi.dev", None);
        assert_eq!(
            t3_already_vhost.object_url("dir/f.png").unwrap().as_str(),
            "https://mybucket.t3.storageapi.dev/dir/f.png"
        );

        // AWS S3: bucket named "s3" on s3.amazonaws.com prepends bucket; vhost keeps bucket once.
        let s3_bucket = test_s3_client("s3", "https://s3.amazonaws.com", None);
        assert_eq!(
            s3_bucket.object_url("dir/f.png").unwrap().as_str(),
            "https://s3.s3.amazonaws.com/dir/f.png"
        );
        let s3_vhost = test_s3_client(
            "mybucket",
            "https://mybucket.s3.us-east-1.amazonaws.com",
            None,
        );
        assert_eq!(
            s3_vhost.object_url("dir/f.png").unwrap().as_str(),
            "https://mybucket.s3.us-east-1.amazonaws.com/dir/f.png"
        );

        // MinIO: IP address and local domain with bucket prefix default to path-style.
        let minio_ip = test_s3_client("assets", "http://127.0.0.1:9000/s3", None);
        assert_eq!(
            minio_ip.object_url("dir/f.png").unwrap().as_str(),
            "http://127.0.0.1:9000/s3/assets/dir/f.png"
        );
        let minio_local = test_s3_client("minio", "https://minio.local:9000", None);
        assert_eq!(
            minio_local.object_url("dir/f.png").unwrap().as_str(),
            "https://minio.local:9000/minio/dir/f.png"
        );
    }

    #[test]
    fn presign_get_at_clamps_non_zero_expiry_to_sigv4_bounds() {
        let client = test_s3_client("examplebucket", "https://s3.us-east-1.amazonaws.com", None);
        let zero = client
            .presign_get_at("obj.png", Duration::ZERO, 1_369_353_600)
            .unwrap();
        assert!(zero.contains("X-Amz-Expires=3600"));

        let sub_second = client
            .presign_get_at("obj.png", Duration::from_millis(500), 1_369_353_600)
            .unwrap();
        assert!(sub_second.contains("X-Amz-Expires=1"));

        let over_max = client
            .presign_get_at("obj.png", Duration::from_secs(800_000), 1_369_353_600)
            .unwrap();
        assert!(over_max.contains("X-Amz-Expires=604800"));
    }

    #[tokio::test]
    async fn list_stops_on_repeating_continuation_token() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        let srv = tokio::spawn(async move {
            for _ in 0..MAX_LIST_PAGES {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                hits_srv.fetch_add(1, Ordering::Relaxed);
                let mut raw = Vec::new();
                let mut chunk = [0u8; 2048];
                while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = sock.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                }
                let xml = concat!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                    r#"<ListBucketResult><IsTruncated>true</IsTruncated>"#,
                    r#"<NextContinuationToken>stuck-token</NextContinuationToken>"#,
                    r#"<Contents><Key>a.txt</Key><LastModified>2026-01-01T00:00:00Z</LastModified><Size>5</Size></Contents>"#,
                    r#"</ListBucketResult>"#
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    xml.len(),
                    xml
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = test_s3_client("assets", &format!("http://{addr}"), Some(true));
        let items = tokio::time::timeout(Duration::from_secs(2), client.list("a"))
            .await
            .unwrap()
            .unwrap();
        srv.abort();

        assert_eq!(hits.load(Ordering::Relaxed), 2);
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn object_url_rejects_empty_and_slash_only_keys() {
        let client = test_s3_client("assets", "https://s3.example.com", Some(true));
        for bad in ["", "/", "///"] {
            assert_eq!(
                client.object_url(bad).unwrap_err().kind(),
                ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn canonical_uri_preserves_encoded_slash_and_xml_errors_are_sanitized() {
        let u = Url::parse("https://s3.example.com/my-bucket/a%2Fb/c%20d.png").unwrap();
        assert_eq!(canonical_uri(&u), "/my-bucket/a%2Fb/c%20d.png");

        let xml = b"<?xml version=\"1.0\"?><Error><Code>NoSuchKey</Code><Message>The specified key does not exist.</Message><RequestId>req-1</RequestId><HostId>secret-host</HostId></Error>";
        let err = map_s3_status_error("S3 GetObject", 404, xml).with_locale(rb_core::Locale::En);
        assert!(err.user_message().contains("NoSuchKey"));
        assert!(!err.user_message().contains("secret-host"));
        assert!(!err.user_message().contains("<Error>"));

        let html = b"<html><body>502 Bad Gateway internal-ip</body></html>";
        let html_err =
            map_s3_status_error("S3 GetObject", 502, html).with_locale(rb_core::Locale::En);
        assert!(!html_err.user_message().contains("internal-ip"));
    }
}
