//! Alibaba Cloud BSS `QueryAccountBalance` client with ACS3-HMAC-SHA256 signing.

use std::collections::BTreeMap;
use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use rb_core::media::encode_hex_lower;
use rb_core::{DomainError, ErrorKind, Result};
use reqwest::Client;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use url::Url;

use crate::config::Secret;
use crate::infra::http::{HTTP_TEXT, send_json, service_not_configured};

const ALIYUN_EMPTY_PAYLOAD_SHA256: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const DEFAULT_ALIYUN_ENDPOINT: &str = "https://business.aliyuncs.com";
const MAX_ALIYUN_RESP_BYTES: usize = 4 << 20;
const ALIYUN_REQ_TIMEOUT: Duration = Duration::from_secs(30);

/// Alibaba Cloud BSS credentials with redacted secret fields.
#[derive(Debug, Clone, Default)]
pub struct AliyunCredentials {
    pub access_key_id: String,
    pub access_key_secret: Secret,
    pub security_token: Secret,
}

#[derive(Deserialize)]
struct AliyunBalanceResponse {
    #[serde(
        rename = "Code",
        default,
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    code: String,
    #[serde(
        rename = "Message",
        default,
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    message: String,
    #[serde(rename = "Success")]
    success: Option<bool>,
    #[serde(rename = "Data")]
    data: Option<AliyunBalanceData>,
}

#[derive(Deserialize)]
struct AliyunBalanceData {
    #[serde(
        rename = "AvailableAmount",
        default,
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    available_amount: String,
}

/// Computes the `ACS3-HMAC-SHA256` Authorization header for an empty-body `POST /` RPC request.
pub fn sign_acs3_hmac_sha256(
    headers: &[(String, String)],
    access_key_id: &str,
    access_key_secret: &str,
) -> Result<String> {
    let mut normalized: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in headers {
        let lk = k.to_ascii_lowercase();
        if lk == "host" || lk == "content-type" || lk.starts_with("x-acs-") {
            normalized.insert(lk, v.trim().to_string());
        }
    }

    let mut canonical_headers = String::new();
    let mut signed_keys = Vec::with_capacity(normalized.len());
    for (k, v) in &normalized {
        canonical_headers.push_str(k);
        canonical_headers.push(':');
        canonical_headers.push_str(v);
        canonical_headers.push('\n');
        signed_keys.push(k.as_str());
    }
    let signed_headers = signed_keys.join(";");

    let canonical_request =
        format!("POST\n/\n\n{canonical_headers}\n{signed_headers}\n{ALIYUN_EMPTY_PAYLOAD_SHA256}");
    let hashed_canonical = encode_hex_lower(&Sha256::digest(canonical_request.as_bytes()));
    let string_to_sign = format!("ACS3-HMAC-SHA256\n{hashed_canonical}");

    let mut mac = Hmac::<Sha256>::new_from_slice(access_key_secret.as_bytes())
        .map_err(|e| DomainError::internal(format!("init hmac key: {e}")))?;
    mac.update(string_to_sign.as_bytes());
    let signature = encode_hex_lower(&mac.finalize().into_bytes());

    Ok(format!(
        "ACS3-HMAC-SHA256 Credential={access_key_id},SignedHeaders={signed_headers},Signature={signature}"
    ))
}

/// Queries Alibaba Cloud BSS `QueryAccountBalance` and returns `AvailableAmount`.
pub async fn query_account_balance(
    client: &Client,
    raw_creds: &AliyunCredentials,
) -> Result<String> {
    let ak_id = raw_creds.access_key_id.trim();
    let ak_secret = raw_creds.access_key_secret.as_str().trim();
    let sts = raw_creds.security_token.as_str().trim();
    if ak_id.is_empty() || ak_secret.is_empty() {
        return Err(service_not_configured("Alibaba Cloud"));
    }

    let parsed = Url::parse(DEFAULT_ALIYUN_ENDPOINT)
        .map_err(|e| DomainError::internal(format!("invalid aliyun endpoint: {e}")))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| DomainError::internal("aliyun endpoint missing host"))?;
    let target_url = format!("{DEFAULT_ALIYUN_ENDPOINT}/");

    let utc_date = rb_core::time::format_utc_iso8601(rb_core::time::now_unix_secs());
    let nonce = rb_core::media::uuid_v7().replace('-', "");

    let mut hdrs = vec![
        ("accept".to_string(), "application/json".to_string()),
        (
            "x-acs-action".to_string(),
            "QueryAccountBalance".to_string(),
        ),
        ("x-acs-version".to_string(), "2017-12-14".to_string()),
        ("x-acs-date".to_string(), utc_date),
        ("x-acs-signature-nonce".to_string(), nonce),
        (
            "x-acs-content-sha256".to_string(),
            ALIYUN_EMPTY_PAYLOAD_SHA256.to_string(),
        ),
    ];
    if !sts.is_empty() {
        hdrs.push(("x-acs-accesskey-id".to_string(), ak_id.to_string()));
        hdrs.push(("x-acs-security-token".to_string(), sts.to_string()));
    }

    let mut sign_hdrs = hdrs.clone();
    sign_hdrs.push(("host".to_string(), host.to_string()));
    let auth = sign_acs3_hmac_sha256(&sign_hdrs, ak_id, ak_secret)?;

    let mut req = client
        .post(&target_url)
        .timeout(ALIYUN_REQ_TIMEOUT)
        .header("Authorization", auth);
    for (k, v) in &hdrs {
        req = req.header(k.as_str(), v.as_str());
    }
    let parsed_resp: AliyunBalanceResponse =
        send_json("Alibaba Cloud", req, MAX_ALIYUN_RESP_BYTES).await?;

    let code = parsed_resp.code.trim();
    if parsed_resp.success == Some(false)
        || (!code.is_empty() && !matches!(code, "200" | "Success" | "OK"))
    {
        if !parsed_resp.message.trim().is_empty() {
            return Err(DomainError::unavailable(parsed_resp.message.trim()));
        }
        if !code.is_empty() {
            return Err(DomainError::unavailable(code));
        }
        return Err(DomainError::i18n_tpl(
            ErrorKind::Unavailable,
            |loc| HTTP_TEXT.get(loc).upstream_request_failed,
            &[("service", "Alibaba Cloud")],
        ));
    }
    let amount = parsed_resp.data.map_or_default(|d| d.available_amount);
    if amount.is_empty() {
        return Err(DomainError::i18n_tpl(
            ErrorKind::Unavailable,
            |loc| HTTP_TEXT.get(loc).upstream_empty_reply,
            &[("service", "Alibaba Cloud")],
        ));
    }
    Ok(amount)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn acs3_signature_is_deterministic_and_sorted() {
        let headers = vec![
            ("host".to_string(), "business.aliyuncs.com".to_string()),
            (
                "x-acs-action".to_string(),
                "QueryAccountBalance".to_string(),
            ),
            (
                "x-acs-content-sha256".to_string(),
                ALIYUN_EMPTY_PAYLOAD_SHA256.to_string(),
            ),
            ("x-acs-date".to_string(), "2026-12-11T00:00:00Z".to_string()),
            ("x-acs-signature-nonce".to_string(), "abc123".to_string()),
            ("x-acs-version".to_string(), "2017-12-14".to_string()),
        ];
        let sig1 = sign_acs3_hmac_sha256(&headers, "ak", "secret").unwrap();
        let sig2 = sign_acs3_hmac_sha256(&headers, "ak", "secret").unwrap();
        assert_eq!(sig1, sig2);
        assert!(
            sig1.starts_with("ACS3-HMAC-SHA256 Credential=ak,SignedHeaders=host;x-acs-action;")
        );
    }
}
