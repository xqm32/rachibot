//! `OpenCode` v2 HTTP session provider (`@opencode/client` v2.4.6 wire protocol).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rb_core::i18n::LocaleTable;
use rb_core::media::strip_ansi;
use rb_core::{DomainError, ErrorKind, Message, Part, Result, Role, Usage};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::config::Secret;
use crate::infra::http::{HTTP_TEXT, read_bytes_limited, service_not_configured};
use crate::infra::providers::GenerateOutput;
use crate::infra::providers::transport::{
    map_decode_error, map_http_status_error, map_transport_error,
};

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
    data: SessionData,
    id: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SessionData {
    id: String,
}

#[derive(Serialize)]
struct PromptRequest<'a> {
    text: &'a str,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MessageListResponse {
    data: Vec<AssistantMessage>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AssistantMessage {
    error: Option<MessageError>,
    content: Vec<MessagePart>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MessageError {
    message: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MessagePart {
    #[serde(rename = "type")]
    kind: String,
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
        }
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
            )
            .await?;

        let session_id = if sess.data.id.is_empty() {
            sess.id
        } else {
            sess.data.id
        };
        if session_id.is_empty() {
            return Err(DomainError::i18n(ErrorKind::Unavailable, |loc| {
                TEXT.get(loc).empty_session
            }));
        }

        let prompt_text = if req.raw_ref.is_empty() {
            req.raw_msg.to_string()
        } else {
            format!("{}\n---\n{}", req.raw_ref, req.raw_msg)
        };

        let escaped_id: String =
            url::form_urlencoded::byte_serialize(session_id.as_bytes()).collect();
        let prompt_path = format!("/api/session/{escaped_id}/prompt");
        let _: serde_json::Value = self
            .do_json(
                reqwest::Method::POST,
                &prompt_path,
                Some(&PromptRequest { text: &prompt_text }),
            )
            .await?;

        let wait_path = format!("/api/experimental/session/{escaped_id}/wait");
        self.do_json::<serde_json::Value, serde_json::Value>(
            reqwest::Method::POST,
            &wait_path,
            None,
        )
        .await?;

        let msg_path =
            format!("/api/session/{escaped_id}/message?type=assistant&order=desc&limit=1");
        let list: MessageListResponse = self
            .do_json::<serde_json::Value, MessageListResponse>(
                reqwest::Method::GET,
                &msg_path,
                None,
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
        let cleaned = strip_ansi(text.trim()).into_owned();
        if cleaned.is_empty() {
            return Err(DomainError::i18n_tpl(
                ErrorKind::Unavailable,
                |loc| HTTP_TEXT.get(loc).upstream_empty_reply,
                &[("service", "OpenCode")],
            ));
        }

        let model_id = format!("{}/{}", req.provider, req.model);
        let messages = vec![Message {
            role: Role::Assistant,
            parts: smallvec::smallvec![Part::text(cleaned.clone())],
        }];
        Ok(GenerateOutput {
            text: cleaned,
            images: Vec::new(),
            usage: Usage::default(),
            model_id,
            messages,
        })
    }

    /// Best-effort abort helper for cancelled `OpenCode` sessions.
    pub async fn abort_session(&self, session_id: &str) {
        let escaped: String = url::form_urlencoded::byte_serialize(session_id.as_bytes()).collect();
        let path = format!("/api/session/{escaped}/abort");
        let _ = self
            .do_json::<serde_json::Value, serde_json::Value>(reqwest::Method::POST, &path, None)
            .await;
    }

    async fn do_json<B: Serialize, T: for<'de> Deserialize<'de> + Default>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&B>,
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
        let mut req = self.http.request(method, full_url);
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
        let bytes = read_bytes_limited(resp, MAX_OPENCODE_RESP_BYTES).await?;
        if !status.is_success() {
            return Err(map_http_status_error("OpenCode", status.as_u16(), &bytes));
        }
        if bytes.is_empty() {
            return Ok(T::default());
        }
        serde_json::from_slice(&bytes).map_err(|e| map_decode_error("OpenCode", e))
    }
}
