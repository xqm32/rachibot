//! `OpenCode` v2 HTTP session provider (`@opencode/client` v2.4.6 wire protocol).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rb_core::media::strip_ansi;
use rb_core::str_ext::percent_encode_path_segment;
use rb_core::{DomainError, ErrorKind, Result, Usage, json_struct, locale_text};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::config::Secret;
use crate::http::{HTTP_TEXT, read_bytes_limited_for, send_raw, service_not_configured};
use crate::providers::GenerateOutput;
use crate::providers::transport::map_decode_error;

/// Default per-task timeout for `OpenCode` runs (1 hour).
pub const DEFAULT_OPENCODE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3600);
const OPENCODE_CONTROL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const MAX_OPENCODE_RESP_BYTES: usize = 10 << 20;

locale_text!(TEXT (OpenCodeText) => {
    no_model: {
        zh: "未指定模型",
        en: "No model specified",
    },
    empty_session: {
        zh: "OpenCode 返回了空会话 ID",
        en: "OpenCode returned an empty session ID",
    },
    no_assistant: {
        zh: "OpenCode 未返回助手消息",
        en: "OpenCode returned no assistant messages",
    },
});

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

#[derive(Serialize)]
struct PromptRequest<'a> {
    text: &'a str,
}

json_struct! {
    struct SessionResponse {
        data: SessionData,
        id: String,
    }
}

json_struct! {
    struct SessionData {
        id: String,
    }
}

json_struct! {
    struct MessageListResponse {
        data: Vec<AssistantMessage>,
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AssistantMessage {
    error: Option<MessageError>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    content: Vec<MessagePart>,
}

json_struct! {
    struct MessageError {
        message: String,
    }
}

json_struct! {
    struct MessagePart {
        #[serde(rename = "type")]
        kind: String,
        text: String,
    }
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

        let escaped_id = percent_encode_path_segment(trimmed_sid);
        let prompt_path = format!("/api/session/{escaped_id}/prompt");
        let prompt_budget = Self::remaining_budget(deadline)?;
        self.do_ok(
            reqwest::Method::POST,
            &prompt_path,
            Some(&PromptRequest { text: &prompt_text }),
            prompt_budget,
        )
        .await?;

        let wait_path = format!("/api/experimental/session/{escaped_id}/wait");
        let wait_budget = Self::remaining_budget(deadline)?;
        self.do_ok::<()>(reqwest::Method::POST, &wait_path, None, wait_budget)
            .await?;

        let msg_path =
            format!("/api/session/{escaped_id}/message?type=assistant&order=desc&limit=1");
        let msg_budget = Self::remaining_budget(deadline)?;
        let list: MessageListResponse = self
            .do_json::<(), MessageListResponse>(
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

    fn build_req<B: Serialize>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&B>,
        timeout: std::time::Duration,
    ) -> Result<reqwest::RequestBuilder> {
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
        Ok(req)
    }

    async fn do_ok<B: Serialize>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&B>,
        timeout: std::time::Duration,
    ) -> Result<()> {
        let req = self.build_req(method, path, body, timeout)?;
        let _ = send_raw("OpenCode", req).await?;
        Ok(())
    }

    async fn do_json<B: Serialize, T: for<'de> Deserialize<'de> + Default>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&B>,
        timeout: std::time::Duration,
    ) -> Result<T> {
        let req = self.build_req(method, path, body, timeout)?;
        let resp = send_raw("OpenCode", req).await?;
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

    use super::*;
    use crate::test_support::{MockHttpServer, MockResponse, shared_http};

    #[tokio::test]
    async fn opencode_generate_four_step_happy_path() {
        let srv = MockHttpServer::spawn_sequence(vec![
            MockResponse::json(r#"{"data":{"id":"sess_1"}}"#),
            MockResponse::json("{}"),
            MockResponse::json("{}").with_delay(Duration::from_millis(60)),
            MockResponse::json(
                r#"{"data":[{"content":[{"type":"text","text":"\u001b[32mDone\u001b[0m"}]}]}"#,
            ),
        ])
        .await
        .unwrap();

        let http = shared_http().unwrap();
        let long_http = http
            .build_long_running_client(Duration::from_secs(5))
            .unwrap();
        let client =
            OpenCodeClient::new(srv.url(), "pw", long_http).with_timeout(Duration::from_secs(5));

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

        let reqs = srv.requests();
        assert_eq!(reqs.len(), 4);
        assert_eq!(reqs[0].method(), "POST");
        assert_eq!(reqs[0].path(), "/api/session");
        assert!(reqs[0].header_contains_ci("authorization: basic "));
        assert_eq!(reqs[1].path(), "/api/session/sess_1/prompt");
        assert!(reqs[1].body.contains("hello world"));
        assert_eq!(reqs[2].path(), "/api/experimental/session/sess_1/wait");
        assert!(
            reqs[3]
                .path()
                .starts_with("/api/session/sess_1/message?type=assistant")
        );
    }

    #[tokio::test]
    async fn opencode_generate_enforces_wait_timeout() {
        let srv = MockHttpServer::spawn_sequence(vec![
            MockResponse::json(r#"{"id":"sess_slow"}"#),
            MockResponse::json("{}"),
            MockResponse::json("{}").with_delay(Duration::from_millis(500)),
        ])
        .await
        .unwrap();

        let http = shared_http().unwrap();
        let timeout = Duration::from_millis(80);
        let long_http = http.build_long_running_client(timeout).unwrap();
        let client = OpenCodeClient::new(srv.url(), "", long_http).with_timeout(timeout);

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
    }

    #[tokio::test]
    async fn opencode_rejects_dot_segment_session_id_and_ansi_whitespace_reply() {
        let srv = MockHttpServer::spawn_sequence(vec![
            MockResponse::json(r#"{"id":".."}"#),
            MockResponse::json(r#"{"id":"sess_ok"}"#),
            MockResponse::json("{}"),
            MockResponse::json("{}"),
            MockResponse::json(
                r#"{"data":[{"content":[{"type":"text","text":"\u001b[32m   \n\u001b[0m"}]}]}"#,
            ),
        ])
        .await
        .unwrap();

        let client = OpenCodeClient::new(srv.url(), "", shared_http().unwrap().trusted)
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
