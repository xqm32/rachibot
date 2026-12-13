//! Thin Google AI Studio (`Gemini` Developer API) client supporting buffered & SSE streaming calls.

mod wire;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::StreamExt;
use rb_core::types::{ImageOptions, is_gemini_image_model};
use rb_core::{DomainError, ErrorKind, Message, Part, Result, Role};
use serde::Deserialize;
use smallvec::SmallVec;

use self::wire::{
    GeminiContentOut, GeminiGenerateRequest, GeminiGenerationConfig, GeminiInlineDataOut,
    GeminiPartOut, GeminiResponse, GeminiSystemInstruction, GeminiThinkingConfig, SseChunkState,
    build_image_config, classify_finish_reason, parse_full_response, parse_sse_chunk,
    parse_thinking_level, supports_image_search_grounding,
};
use crate::config::Secret;
use crate::infra::http::{
    DEFAULT_MAX_MEDIA_BYTES, HTTP_TEXT, HttpClients, fetch_media_limited, read_bytes_limited,
    resolve_mime_type,
};
use crate::infra::providers::transport::{
    SseFrameParser, map_decode_error, map_http_status_error, map_transport_error, missing_api_key,
};
use crate::infra::providers::{GenerateOutput, ProviderEvent, ProviderStream};
use crate::infra::stream::{ChannelStream, STREAM_CHANNEL_CAPACITY};

const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com";
const MAX_GEMINI_RESP_BYTES: usize = 64 << 20;

/// Request payload for [`GeminiClient`].
#[derive(Debug, Clone)]
pub struct GeminiRequest<'a> {
    pub model: &'a str,
    pub variant: Option<&'a str>,
    pub instructions: &'a [String],
    pub messages: &'a [Message],
    pub image_opts: Option<&'a ImageOptions>,
}

/// Thin REST client for Google AI Studio (`v1beta` by default).
#[derive(Debug, Clone)]
pub struct GeminiClient {
    api_key: Secret,
    api_version: String,
    base_url: String,
    http: HttpClients,
}

fn validate_model_name(model: &str) -> Result<&str> {
    if model.is_empty()
        || model.contains("..")
        || model.starts_with('/')
        || model.ends_with('/')
        || model.contains("//")
        || !model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
    {
        return Err(DomainError::bad_input(format!(
            "invalid Gemini model name: {model:?}"
        )));
    }
    Ok(model)
}

impl GeminiClient {
    pub fn new(
        api_key: impl Into<String>,
        api_version: impl Into<String>,
        http: HttpClients,
    ) -> Self {
        let ver = api_version.into();
        let ver = if ver.trim().is_empty() {
            "v1beta".to_string()
        } else {
            ver.trim().to_string()
        };
        Self {
            api_key: Secret::new(api_key),
            api_version: ver,
            base_url: DEFAULT_GEMINI_BASE_URL.to_string(),
            http,
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn configured(&self) -> bool {
        !self.api_key.as_str().trim().is_empty()
    }

    fn require_ready(&self) -> Result<()> {
        if !self.configured() {
            return Err(missing_api_key("GOOGLE_GENERATIVE_AI_API_KEY"));
        }
        Ok(())
    }

    async fn serialize_request_body(&self, req: &GeminiRequest<'_>) -> Result<Vec<u8>> {
        let body = self.build_request_body(req).await?;
        serde_json::to_vec(&body)
            .map_err(|e| DomainError::internal(format!("encode Gemini request: {e}")))
    }

    /// Executes a non-streaming `generateContent` request (ideal for native image models & `#vs`).
    pub async fn generate(&self, req: GeminiRequest<'_>) -> Result<GenerateOutput> {
        self.require_ready()?;
        let model = validate_model_name(req.model)?;
        let req_bytes = self.serialize_request_body(&req).await?;
        let url = format!(
            "{}/{}/models/{model}:generateContent",
            self.base_url, self.api_version
        );
        let resp = self
            .http
            .trusted
            .post(&url)
            .header("x-goog-api-key", self.api_key.as_str().trim())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(req_bytes)
            .send()
            .await
            .map_err(|e| map_transport_error("Gemini", &e))?;

        let status = resp.status();
        let bytes = read_bytes_limited(resp, MAX_GEMINI_RESP_BYTES).await?;
        if !status.is_success() {
            return Err(map_http_status_error("Gemini", status.as_u16(), &bytes));
        }

        let parsed: GeminiResponse =
            serde_json::from_slice(&bytes).map_err(|e| map_decode_error("Gemini", e))?;
        parse_full_response(model, parsed)
    }

    /// Executes a streaming `streamGenerateContent?alt=sse` request.
    pub async fn generate_stream(&self, req: GeminiRequest<'_>) -> Result<ProviderStream> {
        self.require_ready()?;
        let model = validate_model_name(req.model)?;
        let req_bytes = self.serialize_request_body(&req).await?;
        let url = format!(
            "{}/{}/models/{model}:streamGenerateContent?alt=sse",
            self.base_url, self.api_version
        );
        let resp = self
            .http
            .trusted
            .post(&url)
            .header("x-goog-api-key", self.api_key.as_str().trim())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(req_bytes)
            .send()
            .await
            .map_err(|e| map_transport_error("Gemini", &e))?;

        let status = resp.status();
        if !status.is_success() {
            let err_bytes = read_bytes_limited(resp, 512 * 1024)
                .await
                .unwrap_or_default();
            return Err(map_http_status_error("Gemini", status.as_u16(), &err_bytes));
        }

        let model_fallback = model.to_string();
        let is_image = is_gemini_image_model(model);
        Ok(ChannelStream::spawn_channel(
            STREAM_CHANNEL_CAPACITY,
            move |tx| async move {
                let mut byte_stream = resp.bytes_stream();
                let mut sse = SseFrameParser::default();
                let mut st = SseChunkState::new(model_fallback, is_image);

                while let Some(chunk_res) = byte_stream.next().await {
                    let chunk = match chunk_res {
                        Ok(c) => c,
                        Err(e) => {
                            let _ = tx.send(Err(map_transport_error("Gemini", &e))).await;
                            return;
                        }
                    };
                    let mut batch: SmallVec<[ProviderEvent; 4]> = SmallVec::new();
                    let parse_res = sse.for_each_data(&chunk, |raw_json| {
                        let evs = parse_sse_chunk(raw_json, &mut st)?;
                        batch.extend(evs);
                        Ok(())
                    });
                    if let Err(err) = parse_res {
                        let _ = tx.send(Err(err)).await;
                        return;
                    }
                    for ev in batch {
                        if tx.send(Ok(ev)).await.is_err() {
                            return;
                        }
                    }
                }
                let mut tail_batch: SmallVec<[ProviderEvent; 2]> = SmallVec::new();
                if let Err(err) = sse.finish_with(|tail| {
                    let evs = parse_sse_chunk(tail, &mut st)?;
                    tail_batch.extend(evs);
                    Ok(())
                }) {
                    let _ = tx.send(Err(err)).await;
                    return;
                }
                for ev in tail_batch {
                    if tx.send(Ok(ev)).await.is_err() {
                        return;
                    }
                }
                if !st.saw_output
                    && let Some(reason) = st.last_finish_reason.as_deref()
                    && reason != "STOP"
                {
                    let _ = tx.send(Err(classify_finish_reason(reason))).await;
                    return;
                }
                if let Some(usage) = st.last_usage
                    && tx.send(Ok(ProviderEvent::Usage(usage))).await.is_err()
                {
                    return;
                }
                let _ = tx.send(Ok(ProviderEvent::ModelId(st.model))).await;
            },
        ))
    }

    /// Lists available Gemini Developer API models (`GET /{version}/models?pageSize=100`).
    pub async fn list_models(&self) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct ModelItem {
            name: String,
        }
        #[derive(Deserialize, Default)]
        struct ModelsResp {
            #[serde(default)]
            models: Vec<ModelItem>,
        }
        self.require_ready()?;
        let url = format!("{}/{}/models?pageSize=100", self.base_url, self.api_version);
        let resp = self
            .http
            .trusted
            .get(&url)
            .header("x-goog-api-key", self.api_key.as_str().trim())
            .send()
            .await
            .map_err(|e| map_transport_error("Gemini", &e))?;
        let status = resp.status();
        let bytes = read_bytes_limited(resp, 4 << 20).await?;
        if !status.is_success() {
            return Err(map_http_status_error("Gemini", status.as_u16(), &bytes));
        }
        let parsed: ModelsResp =
            serde_json::from_slice(&bytes).map_err(|e| map_decode_error("Gemini", e))?;
        Ok(parsed
            .models
            .into_iter()
            .map(|m| {
                m.name
                    .strip_prefix("models/")
                    .unwrap_or(&m.name)
                    .to_string()
            })
            .collect())
    }

    async fn build_request_body(&self, req: &GeminiRequest<'_>) -> Result<GeminiGenerateRequest> {
        let mut contents = Vec::with_capacity(req.messages.len());
        let mut remaining = DEFAULT_MAX_MEDIA_BYTES;

        for msg in req.messages {
            let role = if msg.role == Role::Assistant {
                "model"
            } else {
                "user"
            };
            let mut parts = Vec::with_capacity(msg.parts.len());
            for part in &msg.parts {
                match part {
                    Part::Text(text) => {
                        if !text.is_empty() {
                            parts.push(GeminiPartOut::Text {
                                text: text.to_string(),
                            });
                        }
                    }
                    Part::File { url, media_type } => {
                        if url.is_empty() {
                            continue;
                        }
                        if remaining == 0 {
                            return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                                HTTP_TEXT.get(loc).media_total_too_large
                            }));
                        }
                        let (data, resolved_mime) =
                            fetch_media_limited(&self.http, url, media_type, remaining).await?;
                        remaining = remaining.saturating_sub(data.len());
                        parts.push(GeminiPartOut::InlineData {
                            inline_data: GeminiInlineDataOut {
                                mime_type: resolved_mime,
                                data: STANDARD.encode(&data),
                            },
                        });
                    }
                    Part::InlineFile { data, media_type } => {
                        if data.is_empty() {
                            continue;
                        }
                        if data.len() > remaining {
                            return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                                HTTP_TEXT.get(loc).media_total_too_large
                            }));
                        }
                        remaining -= data.len();
                        let resolved_mime = resolve_mime_type("", media_type, data);
                        parts.push(GeminiPartOut::InlineData {
                            inline_data: GeminiInlineDataOut {
                                mime_type: resolved_mime,
                                data: STANDARD.encode(data),
                            },
                        });
                    }
                }
            }
            if !parts.is_empty() {
                contents.push(GeminiContentOut {
                    role: role.to_string(),
                    parts,
                });
            }
        }

        let system_instruction = {
            let inst_parts: Vec<GeminiPartOut> = req
                .instructions
                .iter()
                .filter(|s| !s.is_empty())
                .map(|s| GeminiPartOut::Text { text: s.clone() })
                .collect();
            (!inst_parts.is_empty()).then_some(GeminiSystemInstruction { parts: inst_parts })
        };

        let mut gen_cfg = GeminiGenerationConfig::default();
        let mut tools: Vec<serde_json::Value> = Vec::new();
        if is_gemini_image_model(req.model) {
            gen_cfg.response_modalities = Some(vec!["TEXT".to_string(), "IMAGE".to_string()]);
            gen_cfg.image_config = build_image_config(req.image_opts);
            let no_task = gen_cfg
                .image_config
                .as_ref()
                .and_then(|c| c.task.as_ref())
                .is_none();
            if req.image_opts.is_some_and(|o| o.search)
                && supports_image_search_grounding(req.model)
                && no_task
            {
                tools.push(serde_json::json!({ "googleSearch": {} }));
            }
        } else {
            tools.push(serde_json::json!({ "googleSearch": {} }));
            tools.push(serde_json::json!({ "urlContext": {} }));
            tools.push(serde_json::json!({ "codeExecution": {} }));
        }

        if let Some(level) = req.variant.and_then(parse_thinking_level) {
            gen_cfg.thinking_config = Some(GeminiThinkingConfig {
                thinking_level: level.to_string(),
            });
        }

        Ok(GeminiGenerateRequest {
            contents,
            system_instruction,
            tools: (!tools.is_empty()).then_some(tools),
            generation_config: (!gen_cfg.is_empty()).then_some(gen_cfg),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn model_name_validation_rejects_traversal_and_query_smuggling() {
        assert!(validate_model_name("gemini-2.5-flash").is_ok());
        assert!(validate_model_name("models/gemini-2.5-pro:latest").is_ok());
        assert!(validate_model_name("").is_err());
        assert!(validate_model_name("../other").is_err());
        assert!(validate_model_name("gemini-2.5-pro?key=evil").is_err());
        assert!(validate_model_name("gemini 2.5").is_err());
    }

    #[tokio::test]
    async fn sse_stream_emits_single_usage_and_surfaces_safety_blocks() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for idx in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = if idx == 0 {
                    concat!(
                        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Hi \"}]}}],\"usageMetadata\":{\"promptTokenCount\":4,\"candidatesTokenCount\":1,\"totalTokenCount\":5}}\n\n",
                        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"there\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":4,\"candidatesTokenCount\":2,\"totalTokenCount\":6},\"modelVersion\":\"gemini-2.5-flash-002\"}\n\n"
                    )
                } else {
                    "data: {\"candidates\":[{\"finishReason\":\"SAFETY\"}]}\n\n"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = GeminiClient::new("test-key", "v1beta", HttpClients::new().unwrap())
            .with_base_url(format!("http://{addr}"));
        let msgs = vec![Message {
            role: Role::User,
            parts: std::iter::once(Part::Text(std::sync::Arc::from("hello"))).collect(),
        }];

        let mut stream1 = client
            .generate_stream(GeminiRequest {
                model: "gemini-2.5-flash",
                variant: None,
                instructions: &[],
                messages: &msgs,
                image_opts: None,
            })
            .await
            .unwrap();
        let mut evs1 = Vec::new();
        while let Some(item) = stream1.next().await {
            evs1.push(item.unwrap());
        }
        let usage_count = evs1
            .iter()
            .filter(|ev| matches!(ev, ProviderEvent::Usage(_)))
            .count();
        assert_eq!(usage_count, 1);
        assert!(
            evs1.iter()
                .any(|ev| matches!(ev, ProviderEvent::Usage(u) if u.total_tokens == 6))
        );

        let mut stream2 = client
            .generate_stream(GeminiRequest {
                model: "gemini-2.5-flash",
                variant: None,
                instructions: &[],
                messages: &msgs,
                image_opts: None,
            })
            .await
            .unwrap();
        let mut got_err = None;
        while let Some(item) = stream2.next().await {
            if let Err(e) = item {
                got_err = Some(e);
            }
        }
        assert_eq!(got_err.unwrap().kind(), ErrorKind::InvalidInput);
        srv.await.unwrap();
    }
}
