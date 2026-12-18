//! Thin Memos REST client (`/api/memos`).

use rb_core::i18n::LocaleTable;
use rb_core::{DomainError, ErrorKind, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::config::Secret;
use crate::infra::http::{map_decode_error, send_bytes, service_not_configured};

struct MemosText {
    empty_name: &'static str,
    invalid_name: &'static str,
}

static TEXT: LocaleTable<MemosText> = LocaleTable {
    zh: &MemosText {
        empty_name: "Memos 创建返回了空记录名",
        invalid_name: "无效的 Memo 名称 {name}",
    },
    en: &MemosText {
        empty_name: "Memos create returned empty memo name",
        invalid_name: "Invalid memo name {name}",
    },
};

const MAX_MEMOS_RESPONSE_BYTES: usize = 10 << 20;

/// REST client for Memos archival and 90s detached fallback.
#[derive(Debug, Clone)]
pub struct MemosClient {
    base_url: String,
    token: Secret,
    http: Client,
}

#[derive(Serialize)]
struct MemoPayload<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<&'a str>,
    content: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    visibility: Option<&'a str>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MemoResponse {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    name: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    content: String,
}

impl MemosClient {
    pub fn new(base_url: impl Into<String>, token: impl Into<String>, http: Client) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            token: Secret::new(token),
            http,
        }
    }

    pub fn configured(&self) -> bool {
        !self.base_url.is_empty() && !self.token.is_empty()
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Formats the public web URL for a memo resource name (e.g. `"memos/123"`).
    pub fn memo_url(&self, name: &str) -> String {
        let clean = name.trim_start_matches('/');
        if self.base_url.is_empty() || clean.is_empty() {
            clean.to_string()
        } else {
            format!("{}/{clean}", self.base_url)
        }
    }

    /// Creates a new public memo and returns its resource name (`"memos/..."`).
    pub async fn create(&self, content: &str) -> Result<String> {
        self.require_configured()?;
        let resp: MemoResponse = self
            .do_json(
                reqwest::Method::POST,
                "/api/memos",
                Some(&MemoPayload {
                    state: Some("NORMAL"),
                    content,
                    visibility: Some("PUBLIC"),
                }),
            )
            .await?;
        if resp.name.trim().is_empty() {
            return Err(DomainError::i18n(ErrorKind::Unavailable, |loc| {
                TEXT.get(loc).empty_name
            }));
        }
        Ok(resp.name)
    }

    /// Updates the content of an existing memo.
    pub async fn patch_content(&self, name: &str, content: &str) -> Result<()> {
        self.require_configured()?;
        let clean = validate_memo_name(name)?;
        let path = format!("/api/{clean}?updateMask=content");
        let _: serde_json::Value = self
            .do_json(
                reqwest::Method::PATCH,
                &path,
                Some(&MemoPayload {
                    state: None,
                    content,
                    visibility: None,
                }),
            )
            .await?;
        Ok(())
    }

    /// Fetches the content of an existing memo using configured bearer auth.
    pub async fn get_content(&self, name: &str) -> Result<String> {
        self.require_configured()?;
        let clean = validate_memo_name(name)?;
        let path = format!("/api/{clean}");
        let resp: MemoResponse = self
            .do_json(reqwest::Method::GET, &path, None::<&MemoPayload<'_>>)
            .await?;
        Ok(resp.content)
    }

    /// Fetches the content of a public memo without requiring `MEMOS_TOKEN` or sending Bearer auth.
    pub async fn get_public_content(&self, name: &str) -> Result<String> {
        if self.base_url.is_empty() {
            return Err(service_not_configured("Memos"));
        }
        let clean = validate_memo_name(name)?;
        let path = format!("/api/{clean}");
        let resp: MemoResponse = self
            .do_json_with_auth(reqwest::Method::GET, &path, None::<&MemoPayload<'_>>, false)
            .await?;
        Ok(resp.content)
    }

    fn require_configured(&self) -> Result<()> {
        if !self.configured() {
            return Err(service_not_configured("Memos"));
        }
        Ok(())
    }

    async fn do_json<B: Serialize, T: for<'de> Deserialize<'de> + Default>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<T> {
        self.do_json_with_auth(method, path, body, true).await
    }

    async fn do_json_with_auth<B: Serialize, T: for<'de> Deserialize<'de> + Default>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&B>,
        send_auth: bool,
    ) -> Result<T> {
        let url = format!("{}{path}", self.base_url);
        let mut req = self
            .http
            .request(method.clone(), &url)
            .timeout(std::time::Duration::from_secs(10));
        if send_auth && !self.token.is_empty() {
            req = req.bearer_auth(self.token.as_str());
        }
        if let Some(payload) = body {
            req = req.json(payload);
        }
        let bytes = send_bytes("Memos", req, MAX_MEMOS_RESPONSE_BYTES).await?;
        if bytes.is_empty() {
            return Ok(T::default());
        }
        serde_json::from_slice(&bytes).map_err(|e| map_decode_error("Memos", e))
    }
}

/// Validates a Memos resource name (`"memos/<id>"`) to prevent path traversal.
pub fn validate_memo_name(name: &str) -> Result<String> {
    let invalid = || {
        DomainError::i18n_tpl(
            ErrorKind::InvalidInput,
            |loc| TEXT.get(loc).invalid_name,
            &[("name", name)],
        )
    };
    let Some(rest) = name.strip_prefix("memos/") else {
        return Err(invalid());
    };
    if rest.is_empty()
        || rest == "."
        || rest == ".."
        || rest.contains("..")
        || rest.contains(['/', '\\', '?', '#', '%', ' ', '\t', '\r', '\n'])
        || rest.chars().any(char::is_control)
    {
        return Err(invalid());
    }
    Ok(format!("memos/{rest}"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rb_core::i18n::Locale;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn memo_name_validation_and_urls() {
        assert_eq!(validate_memo_name("memos/123").unwrap(), "memos/123");
        let err_en = validate_memo_name("memos/../x")
            .unwrap_err()
            .with_locale(Locale::En);
        assert!(err_en.user_message().contains("Invalid memo name"));
        assert!(validate_memo_name("notes/123").is_err());
        assert!(validate_memo_name("memos/a/b").is_err());
        assert!(validate_memo_name("memos/%2fetc%2fpasswd").is_err());
        assert!(validate_memo_name("memos/123\x07").is_err());

        let c = MemosClient::new("https://memos.example.com/", "tok", Client::new());
        assert!(c.configured());
        assert_eq!(c.memo_url("memos/42"), "https://memos.example.com/memos/42");
    }

    #[tokio::test]
    async fn get_public_content_omits_auth_and_works_without_token() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 2048];
            let n = sock.read(&mut buf).await.unwrap();
            let req_head = String::from_utf8_lossy(&buf[..n]);
            assert!(!req_head.to_ascii_lowercase().contains("authorization:"));
            let body = r#"{"name":"memos/42","content":"public memo"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let c = MemosClient::new(format!("http://{addr}"), "secret-tok", Client::new());
        assert_eq!(
            c.get_public_content("memos/42").await.unwrap(),
            "public memo"
        );
        srv.await.unwrap();

        let no_tok = MemosClient::new(format!("http://{addr}"), "", Client::new());
        assert!(no_tok.get_content("memos/42").await.is_err());
    }
}
