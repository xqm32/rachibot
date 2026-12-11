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
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use url::Url;

use crate::config::S3Config;
use crate::infra::http::{
    map_decode_error, map_http_status_error, map_transport_error, read_bytes_limited, send_bytes,
    service_not_configured,
};

const MAX_LIST_OBJECTS: usize = 1000;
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
        if self.cfg.region.is_empty() {
            "auto"
        } else {
            &self.cfg.region
        }
    }

    fn object_url(&self, key: &str) -> Result<(Url, bool)> {
        let base = if self.cfg.endpoint.is_empty() {
            format!(
                "https://{}.s3.{}.amazonaws.com",
                self.cfg.bucket,
                self.region()
            )
        } else {
            self.cfg.endpoint.trim_end_matches('/').to_string()
        };
        let path_style = !self.cfg.endpoint.is_empty();
        let mut url = Url::parse(&base).map_err(|e| {
            DomainError::wrap(
                ErrorKind::InvalidInput,
                format!("invalid s3 endpoint: {e}"),
                e,
            )
        })?;
        {
            let mut segs = url
                .path_segments_mut()
                .map_err(|()| DomainError::bad_input("s3 endpoint cannot be a base URL"))?;
            segs.pop_if_empty();
            if path_style {
                segs.push(&self.cfg.bucket);
            }
            for seg in key.trim_start_matches('/').split('/') {
                if !seg.is_empty() {
                    segs.push(seg);
                }
            }
        }
        Ok((url, path_style))
    }

    fn list_url(&self, prefix: &str, continuation: Option<&str>) -> Result<Url> {
        let base = if self.cfg.endpoint.is_empty() {
            format!(
                "https://{}.s3.{}.amazonaws.com",
                self.cfg.bucket,
                self.region()
            )
        } else {
            self.cfg.endpoint.trim_end_matches('/').to_string()
        };
        let path_style = !self.cfg.endpoint.is_empty();
        let mut url = Url::parse(&base).map_err(|e| {
            DomainError::wrap(
                ErrorKind::InvalidInput,
                format!("invalid s3 endpoint: {e}"),
                e,
            )
        })?;
        if path_style {
            let mut segs = url
                .path_segments_mut()
                .map_err(|()| DomainError::bad_input("s3 endpoint cannot be a base URL"))?;
            segs.pop_if_empty();
            segs.push(&self.cfg.bucket);
        }
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("list-type", "2");
            if !prefix.is_empty() {
                q.append_pair("prefix", prefix);
            }
            if let Some(tok) = continuation {
                q.append_pair("continuation-token", tok);
            }
        }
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
        let qs_owned: Vec<(String, String)> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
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
        let mut out = Vec::new();
        let mut continuation: Option<String> = None;

        loop {
            let url = self.list_url(prefix, continuation.as_deref())?;
            let headers = self.sign_headers("GET", &url, &[], b"")?;
            let body = send_bytes(
                "S3 ListObjectsV2",
                self.http.get(url).headers(headers),
                MAX_S3_XML_BYTES,
            )
            .await?;
            let parsed = parse_list_objects_xml(&body)?;
            for item in parsed.contents {
                out.push(ObjectInfo {
                    key: item.key,
                    last_modified: item.last_modified,
                    size: item.size,
                });
                if out.len() >= MAX_LIST_OBJECTS {
                    if parsed.is_truncated {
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
            continuation = parsed.next_continuation_token.filter(|s| !s.is_empty());
            if continuation.is_none() {
                break;
            }
        }
        Ok(out)
    }

    /// Downloads and JSON-decodes `key` up to `16 MiB`.
    pub async fn get_json<T: DeserializeOwned>(&self, key: &str) -> Result<T> {
        self.require_ready()?;
        let (url, _) = self.object_url(key)?;
        let headers = self.sign_headers("GET", &url, &[], b"")?;
        let resp = self
            .http
            .get(url)
            .headers(headers)
            .send()
            .await
            .map_err(|e| map_transport_error("S3 GetObject", &e))?;
        let status = resp.status();
        let body = read_bytes_limited(resp, MAX_S3_JSON_BYTES)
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
        if !status.is_success() {
            return Err(map_http_status_error(
                "S3 GetObject",
                status.as_u16(),
                &body,
            ));
        }
        serde_json::from_slice(&body).map_err(|e| map_decode_error("S3 GetObject", e))
    }

    /// Uploads `data` to `key` and drops `data` upon completion.
    pub async fn put(&self, key: &str, data: Bytes, content_type: &str) -> Result<()> {
        self.require_ready()?;
        let (url, _) = self.object_url(key)?;
        let mut extra = Vec::new();
        if !content_type.is_empty() {
            extra.push(("content-type", content_type));
        }
        let headers = self.sign_headers("PUT", &url, &extra, &data)?;
        let mut req = self.http.put(url).headers(headers);
        if !content_type.is_empty() {
            req = req.header(CONTENT_TYPE, content_type);
        }
        let resp = req
            .body(data)
            .send()
            .await
            .map_err(|e| map_transport_error("S3 PutObject", &e))?;
        let status = resp.status();
        if !status.is_success() {
            let body = read_bytes_limited(resp, 64 * 1024)
                .await
                .unwrap_or_default();
            return Err(map_http_status_error(
                "S3 PutObject",
                status.as_u16(),
                &body,
            ));
        }
        Ok(())
    }

    /// Generates a `SigV4` presigned GET URL valid for `expiry` (defaults to 1h if zero).
    pub fn presign_get(&self, key: &str, expiry: Duration) -> Result<String> {
        self.presign_get_at(key, expiry, rb_core::time::now_unix_secs())
    }

    fn presign_get_at(&self, key: &str, expiry: Duration, unix_secs: i64) -> Result<String> {
        self.require_ready()?;
        let expiry = if expiry.is_zero() {
            Duration::from_secs(3600)
        } else {
            expiry
        };
        let (mut url, _) = self.object_url(key)?;
        self.presign_url_at(&mut url, expiry, unix_secs)?;
        Ok(url.to_string())
    }

    fn presign_url_at(&self, url: &mut Url, expiry: Duration, unix_secs: i64) -> Result<()> {
        let host_header = collapse_whitespace(&host_header_value(url)?);
        let (amz_date, date_stamp) = rb_core::time::format_sigv4_timestamps(unix_secs);
        let region = self.region();
        let scope = format!("{date_stamp}/{region}/s3/aws4_request");
        let credential = format!("{}/{scope}", self.cfg.access_key_id);
        let expires_str = expiry.as_secs().to_string();

        let mut pairs: Vec<(String, String)> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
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
    let decoded = percent_decode_path(url.path());
    if decoded.is_empty() {
        "/".to_string()
    } else {
        aws_uri_encode_bytes(&decoded, false)
    }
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
    fn sigv4_matches_official_aws_s3_test_vectors() {
        // Official AWS S3 SigV4 docs vectors at 2013-05-24T00:00:00Z (unix 1369353600).
        let client = S3Client::new(
            S3Config {
                access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
                secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
                bucket: "examplebucket".to_string(),
                endpoint: String::new(),
                region: "us-east-1".to_string(),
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
}
