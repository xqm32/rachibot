//! `OpenCode` v2 HTTP session provider (`@opencode/client` v2.4.6 wire protocol).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rb_core::i18n::LocaleTable;
use rb_core::media::strip_ansi;
use rb_core::{DomainError, ErrorKind, Result, Usage};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::config::Secret;
use crate::infra::http::{HTTP_TEXT, read_bytes_limited_for, service_not_configured};
use crate::infra::providers::GenerateOutput;
use crate::infra::providers::transport::{
    map_decode_error, map_http_status_error, map_transport_error, read_error_body,
};

fn encode_path_segment(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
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

/// Default per-task timeout for `OpenCode` runs (1 hour).
pub const DEFAULT_OPENCODE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3600);
const OPENCODE_CONTROL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const MAX_OPENCODE_RESP_BYTES: usize = 10 << 20;

struct OpenCodeText {
    no_model: &'static str,
    empty_session: &'static str,
    no_assistant: &'static str,
}

static TEXT: LocaleTable<OpenCodeText> = LocaleTable {
    zh: &OpenCodeText {
        no_model: "未指定模型",
        empty_session: "OpenCode 返回了空会话 ID",
        no_assistant: "OpenCode 未返回助手消息",
    },
    en: &OpenCodeText {
        no_model: "No model specified",
        empty_session: "OpenCode returned an empty session ID",
        no_assistant: "OpenCode returned no assistant messages",
    },
};

/// Request payload for [`OpenCodeClient`].
#[derive(Debug, Clone)]
pub struct OpenCodeRequest<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub variant: Option<&'a str>,
    pub raw_msg: &'a str,
    pub raw_ref: &'a str,
}

/// Thin REST client for `OpenCode` v2 session endpoints.
#[derive(Debug, Clone)]
pub struct OpenCodeClient {
    base_url: String,
    auth_header: Option<Secret>,
    http: Client,
    task_timeout: std::time::Duration,
}

#[derive(Serialize)]
struct CreateSessionRequest<'a> {
    agent: &'a str,
    model: SessionModel<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionModel<'a> {
    #[serde(rename = "providerID")]
    provider_id: &'a str,
    id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    variant: Option<&'a str>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SessionResponse {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    data: SessionData,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    id: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SessionData {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    id: String,
}

#[derive(Serialize)]
struct PromptRequest<'a> {
    text: &'a str,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MessageListResponse {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    data: Vec<AssistantMessage>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AssistantMessage {
    error: Option<MessageError>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    content: Vec<MessagePart>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MessageError {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    message: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MessagePart {
    #[serde(
        rename = "type",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    kind: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    text: String,
}

impl OpenCodeClient {
    pub fn new(
        base_url: impl Into<String>,
        server_password: impl AsRef<str>,
        http: Client,
    ) -> Self {
        let password = server_password.as_ref();
        let auth_header = (!password.is_empty()).then(|| {
            Secret::new(format!(
                "Basic {}",
                STANDARD.encode(format!("opencode:{password}"))
            ))
        });
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            auth_header,
            http,
            task_timeout: DEFAULT_OPENCODE_TIMEOUT,
        }
    }

    /// Sets the per-task timeout budget across session creation, prompt submission,
    /// wait, and final assistant message retrieval. Zero falls back to the 1-hour default.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.task_timeout = if timeout.as_secs() == 0 && timeout.subsec_nanos() == 0 {
            DEFAULT_OPENCODE_TIMEOUT
        } else {
            timeout
        };
        self
    }

    fn remaining_budget(deadline: tokio::time::Instant) -> Result<std::time::Duration> {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(rb_core::DomainError::i18n_tpl(
                rb_core::ErrorKind::Unavailable,
                |loc| HTTP_TEXT.get(loc).upstream_timeout,
                &[("service", "OpenCode")],
            ));
        }
        Ok(deadline.saturating_duration_since(now))
    }

    pub fn configured(&self) -> bool {
        !self.base_url.is_empty()
    }

    /// Creates a `piovium` session, sends the prompt, waits for completion, and reads the assistant reply.
    pub async fn generate(&self, req: OpenCodeRequest<'_>) -> Result<GenerateOutput> {
        if !self.configured() {
            return Err(service_not_configured("OPENCODE_URL"));
        }
        if req.model.trim().is_empty() {
            return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                TEXT.get(loc).no_model
            }));
        }

        let deadline = tokio::time::Instant::now() + self.task_timeout;
        let create_budget = Self::remaining_budget(deadline)?;
        let sess: SessionResponse = self
            .do_json(
                reqwest::Method::POST,
                "/api/session",
                Some(&CreateSessionRequest {
                    agent: "piovium",
                    model: SessionModel {
                        provider_id: req.provider,
                        id: req.model,
                        variant: req.variant,
                    },
                }),
                OPENCODE_CONTROL_TIMEOUT.min(create_budget),
            )
            .await?;

        let session_id = if sess.data.id.is_empty() {
            sess.id
        } else {
            sess.data.id
        };
        let trimmed_sid = session_id.trim();
        if trimmed_sid.is_empty() || trimmed_sid == "." || trimmed_sid == ".." {
            return Err(DomainError::i18n(ErrorKind::Unavailable, |loc| {
                TEXT.get(loc).empty_session
            }));
        }

        let prompt_text = if req.raw_ref.is_empty() {
            req.raw_msg.to_string()
        } else {
            format!("{}\n---\n{}", req.raw_ref, req.raw_msg)
        };

        let escaped_id = encode_path_segment(trimmed_sid);
        let prompt_path = format!("/api/session/{escaped_id}/prompt");
        let prompt_budget = Self::remaining_budget(deadline)?;
        let _: serde_json::Value = self
            .do_json(
                reqwest::Method::POST,
                &prompt_path,
                Some(&PromptRequest { text: &prompt_text }),
                prompt_budget,
            )
            .await?;

        let wait_path = format!("/api/experimental/session/{escaped_id}/wait");
        let wait_budget = Self::remaining_budget(deadline)?;
        self.do_json::<serde_json::Value, serde_json::Value>(
            reqwest::Method::POST,
            &wait_path,
            None,
            wait_budget,
        )
        .await?;

        let msg_path =
            format!("/api/session/{escaped_id}/message?type=assistant&order=desc&limit=1");
        let msg_budget = Self::remaining_budget(deadline)?;
        let list: MessageListResponse = self
            .do_json::<serde_json::Value, MessageListResponse>(
                reqwest::Method::GET,
                &msg_path,
                None,
                OPENCODE_CONTROL_TIMEOUT.min(msg_budget),
            )
            .await?;

        let Some(latest) = list.data.into_iter().next() else {
            return Err(DomainError::i18n(ErrorKind::NotFound, |loc| {
                TEXT.get(loc).no_assistant
            }));
        };
        if let Some(msg_err) = latest.error
            && !msg_err.message.trim().is_empty()
        {
            return Err(DomainError::unavailable(msg_err.message));
        }

        let mut text = String::new();
        for part in latest.content {
            if (part.kind == "text" || part.kind.is_empty()) && !part.text.is_empty() {
                text.push_str(&part.text);
            }
        }
        let cleaned = strip_ansi(&text).trim().to_string();
        if cleaned.is_empty() {
            return Err(DomainError::i18n_tpl(
                ErrorKind::Unavailable,
                |loc| HTTP_TEXT.get(loc).upstream_empty_reply,
                &[("service", "OpenCode")],
            ));
        }

        let model_id = format!("{}/{}", req.provider, req.model);
        Ok(GenerateOutput {
            text: cleaned,
            images: Vec::new(),
            usage: Usage::default(),
            model_id,
        })
    }

    async fn do_json<B: Serialize, T: for<'de> Deserialize<'de> + Default>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&B>,
        timeout: std::time::Duration,
    ) -> Result<T> {
        let full_url = Url::parse(&format!("{}{path}", self.base_url)).map_err(|e| {
            let err_str = e.to_string();
            DomainError::i18n_wrap(
                ErrorKind::InvalidInput,
                |loc| HTTP_TEXT.get(loc).upstream_transport,
                &[("service", "OpenCode"), ("err", &err_str)],
                e,
            )
        })?;
        let mut req = self.http.request(method, full_url).timeout(timeout);
        if let Some(auth) = &self.auth_header {
            req = req.header(reqwest::header::AUTHORIZATION, auth.as_str());
        }
        if let Some(payload) = body {
            req = req.json(payload);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| map_transport_error("OpenCode", &e))?;
        let status = resp.status();
        if !status.is_success() {
            let err_bytes = read_error_body(resp).await;
            return Err(map_http_status_error(
                "OpenCode",
                status.as_u16(),
                &err_bytes,
            ));
        }
        let bytes = read_bytes_limited_for("OpenCode", resp, MAX_OPENCODE_RESP_BYTES).await?;
        if bytes.is_empty() {
            return Ok(T::default());
        }
        serde_json::from_slice(&bytes).map_err(|e| map_decode_error("OpenCode", e))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

    use rb_core::i18n::Locale;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::infra::http::HttpClients;

    async fn read_http_request(sock: &mut tokio::net::TcpStream) -> String {
        let mut buf = vec![0u8; 4096];
        let mut total = 0usize;
        while total < buf.len() {
            let n = sock.read(&mut buf[total..]).await.unwrap();
            if n == 0 {
                break;
            }
            total += n;
            let raw = String::from_utf8_lossy(&buf[..total]);
            if let Some((headers, _)) = raw.split_once("\r\n\r\n") {
                let hdr_end = headers.len();
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (name, val) = line.split_once(':')?;
                        name.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| val.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if total >= hdr_end + 4 + content_len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf[..total]).into_owned()
    }

    async fn write_json_response(sock: &mut tokio::net::TcpStream, body: &str) {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
    }

    #[tokio::test]
    async fn opencode_generate_four_step_happy_path() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // 1. POST /api/session
            let (mut s1, _) = listener.accept().await.unwrap();
            let req1 = read_http_request(&mut s1).await;
            assert!(req1.starts_with("POST /api/session "));
            assert!(
                req1.contains("authorization: Basic ") || req1.contains("Authorization: Basic ")
            );
            write_json_response(&mut s1, r#"{"data":{"id":"sess_1"}}"#).await;

            // 2. POST /api/session/sess_1/prompt
            let (mut s2, _) = listener.accept().await.unwrap();
            let req2 = read_http_request(&mut s2).await;
            assert!(req2.starts_with("POST /api/session/sess_1/prompt "));
            assert!(req2.contains("hello world"));
            write_json_response(&mut s2, "{}").await;

            // 3. POST /api/experimental/session/sess_1/wait
            let (mut s3, _) = listener.accept().await.unwrap();
            let req3 = read_http_request(&mut s3).await;
            assert!(req3.starts_with("POST /api/experimental/session/sess_1/wait "));
            tokio::time::sleep(Duration::from_millis(60)).await;
            write_json_response(&mut s3, "{}").await;

            // 4. GET /api/session/sess_1/message
            let (mut s4, _) = listener.accept().await.unwrap();
            let req4 = read_http_request(&mut s4).await;
            assert!(req4.starts_with("GET /api/session/sess_1/message?type=assistant"));
            write_json_response(
                &mut s4,
                r#"{"data":[{"content":[{"type":"text","text":"\u001b[32mDone\u001b[0m"}]}]}"#,
            )
            .await;
        });

        let http = HttpClients::new().unwrap();
        let long_http = http
            .build_long_running_client(Duration::from_secs(5))
            .unwrap();
        let client = OpenCodeClient::new(format!("http://{addr}"), "pw", long_http)
            .with_timeout(Duration::from_secs(5));

        let out = client
            .generate(OpenCodeRequest {
                provider: "anthropic",
                model: "claude-sonnet-4",
                variant: None,
                raw_ref: "",
                raw_msg: "hello world",
            })
            .await
            .unwrap();
        assert_eq!(out.text, "Done");
        assert_eq!(out.model_id, "anthropic/claude-sonnet-4");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn opencode_generate_enforces_wait_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s1).await;
            write_json_response(&mut s1, r#"{"id":"sess_slow"}"#).await;

            let (mut s2, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s2).await;
            write_json_response(&mut s2, "{}").await;

            let (mut s3, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s3).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = s3
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await;
        });

        let http = HttpClients::new().unwrap();
        let timeout = Duration::from_millis(80);
        let long_http = http.build_long_running_client(timeout).unwrap();
        let client =
            OpenCodeClient::new(format!("http://{addr}"), "", long_http).with_timeout(timeout);

        let err = client
            .generate(OpenCodeRequest {
                provider: "openai",
                model: "gpt-5",
                variant: None,
                raw_ref: "",
                raw_msg: "long job",
            })
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unavailable);
        assert_eq!(err.render(Locale::En), "OpenCode request timed out");
        assert_eq!(
            err.with_locale(Locale::Zh).user_message(),
            "OpenCode 请求超时"
        );

        server.await.unwrap();
    }

    #[tokio::test]
    async fn opencode_rejects_dot_segment_session_id_and_ansi_whitespace_reply() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // 1) Invalid session_id = ".."
            let (mut s1, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s1).await;
            write_json_response(&mut s1, r#"{"id":".."}"#).await;

            // 2) ANSI-wrapped whitespace reply
            let (mut s2, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s2).await;
            write_json_response(&mut s2, r#"{"id":"sess_ok"}"#).await;
            let (mut s3, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s3).await;
            write_json_response(&mut s3, "{}").await;
            let (mut s4, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s4).await;
            write_json_response(&mut s4, "{}").await;
            let (mut s5, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut s5).await;
            write_json_response(
                &mut s5,
                r#"{"data":[{"content":[{"type":"text","text":"\u001b[32m   \n\u001b[0m"}]}]}"#,
            )
            .await;
        });

        let client = OpenCodeClient::new(
            format!("http://{addr}"),
            "",
            HttpClients::new().unwrap().trusted,
        )
        .with_timeout(Duration::from_secs(5));
        let err_sid = client
            .generate(OpenCodeRequest {
                provider: "openai",
                model: "gpt-5",
                variant: None,
                raw_ref: "",
                raw_msg: "hi",
            })
            .await
            .unwrap_err();
        assert_eq!(err_sid.kind(), ErrorKind::Unavailable);

        let err_blank = client
            .generate(OpenCodeRequest {
                provider: "openai",
                model: "gpt-5",
                variant: None,
                raw_ref: "",
                raw_msg: "hi",
            })
            .await
            .unwrap_err();
        assert_eq!(err_blank.kind(), ErrorKind::Unavailable);
        assert!(err_blank.render(Locale::En).contains("empty response"));

        server.await.unwrap();
    }

    #[test]
    fn opencode_wire_dtos_tolerate_null_fields() {
        let sess: SessionResponse =
            serde_json::from_str(r#"{"id":null,"data":{"id":null}}"#).unwrap();
        assert_eq!(sess.id, "");
        assert_eq!(sess.data.id, "");

        let sess_null_data: SessionResponse =
            serde_json::from_str(r#"{"id":"s1","data":null}"#).unwrap();
        assert_eq!(sess_null_data.id, "s1");
        assert_eq!(sess_null_data.data.id, "");

        let msgs: MessageListResponse = serde_json::from_str(
            r#"{"data":[{"error":{"message":null},"content":[{"type":null,"text":null}]},{"content":null}]}"#,
        )
        .unwrap();
        assert_eq!(msgs.data.len(), 2);
        assert_eq!(msgs.data[1].content.len(), 0);
    }
}
