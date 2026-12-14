//! Thin Google AI Studio (`Gemini` Developer API) client supporting buffered & SSE streaming calls.

mod wire;

use std::time::Duration;

use rb_core::types::{ImageOptions, is_gemini_image_model};
use rb_core::{DomainError, ErrorKind, Message, Part, Result, Role};
use serde::Deserialize;

use self::wire::{
    GeminiContentOut, GeminiGenerateRequest, GeminiGenerationConfig, GeminiInlineDataOut,
    GeminiPartOut, GeminiResponse, GeminiSystemInstruction, GeminiThinkingConfig, SseChunkState,
    build_image_config, parse_full_response, parse_sse_chunk, parse_thinking_level,
    supports_image_search_grounding,
};
use crate::config::Secret;
use crate::infra::http::{
    DEFAULT_MAX_MEDIA_BYTES, HTTP_TEXT, HttpClients, fetch_media_limited, read_bytes_limited_for,
    resolve_mime_type,
};
use crate::infra::providers::transport::{
    MediaBytes, SseBatchReader, encode_json_with_capacity, estimate_base64_json_bytes,
    map_decode_error, map_http_status_error, map_transport_error, missing_api_key,
    normalize_transcript, read_error_body,
};
use crate::infra::providers::{GenerateOutput, ProviderEvent, ProviderStream};
use crate::infra::stream::{ChannelStream, STREAM_CHANNEL_CAPACITY};

const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com";
const MAX_GEMINI_RESP_BYTES: usize = 64 << 20;
const GEMINI_META_TIMEOUT: Duration = Duration::from_secs(30);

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
    let normalized = model.strip_prefix("models/").unwrap_or(model);
    if normalized.is_empty()
        || normalized.contains("..")
        || normalized.starts_with('/')
        || normalized.ends_with('/')
        || normalized.contains("//")
        || !normalized
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
    {
        return Err(DomainError::bad_input(format!(
            "invalid Gemini model name: {model:?}"
        )));
    }
    Ok(normalized)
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
        let trimmed = base_url.into().trim().trim_end_matches('/').to_string();
        if !trimmed.is_empty() {
            self.base_url = trimmed;
        }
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
        let (norm_inst, norm_msgs) = normalize_transcript(req.instructions, req.messages);
        let norm_req = GeminiRequest {
            model: req.model,
            variant: req.variant,
            instructions: &norm_inst,
            messages: &norm_msgs,
            image_opts: req.image_opts,
        };
        let (body, extra_cap) = self.build_request_body(&norm_req).await?;
        encode_json_with_capacity(&body, extra_cap, "Gemini")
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
        if !status.is_success() {
            let err_bytes = read_error_body(resp).await;
            return Err(map_http_status_error("Gemini", status.as_u16(), &err_bytes));
        }
        let bytes = read_bytes_limited_for("Gemini", resp, MAX_GEMINI_RESP_BYTES).await?;

        let parsed: GeminiResponse<'_> =
            serde_json::from_slice(&bytes).map_err(|e| map_decode_error("Gemini", e))?;
        let allow_images = is_gemini_image_model(model);
        let out = parse_full_response(model, parsed, allow_images)?;
        drop(bytes);
        Ok(out)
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
            let err_bytes = read_error_body(resp).await;
            return Err(map_http_status_error("Gemini", status.as_u16(), &err_bytes));
        }

        let model_fallback = model.to_string();
        let allow_images = is_gemini_image_model(model);
        Ok(ChannelStream::spawn_channel(
            STREAM_CHANNEL_CAPACITY,
            move |tx| async move {
                let mut reader = SseBatchReader::new("Gemini", resp);
                let mut st = SseChunkState::new(model_fallback, allow_images);
                let mut batch = Vec::with_capacity(8);

                loop {
                    match reader
                        .next_batch(&mut batch, |raw, out| parse_sse_chunk(raw, &mut st, out))
                        .await
                    {
                        Ok(true) => {
                            for ev in batch.drain(..) {
                                if tx.send(Ok(ev)).await.is_err() {
                                    return;
                                }
                            }
                        }
                        Ok(false) => break,
                        Err(err) => {
                            let _ = tx.send(Err(err)).await;
                            return;
                        }
                    }
                }
                match st.finish() {
                    Ok((model_id, usage)) => {
                        if let Some(u) = usage
                            && tx.send(Ok(ProviderEvent::Usage(u))).await.is_err()
                        {
                            return;
                        }
                        let _ = tx.send(Ok(ProviderEvent::ModelId(model_id))).await;
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err)).await;
                    }
                }
            },
        ))
    }

    /// Lists available Gemini Developer API models (`GET /{version}/models?pageSize=100`).
    pub async fn list_models(&self) -> Result<Vec<String>> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct ModelItem {
            #[serde(deserialize_with = "rb_core::deserialize_null_default")]
            name: String,
        }
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct ModelsResp {
            #[serde(deserialize_with = "rb_core::deserialize_null_default")]
            models: Vec<ModelItem>,
        }
        self.require_ready()?;
        let url = format!("{}/{}/models?pageSize=100", self.base_url, self.api_version);
        let resp = self
            .http
            .trusted
            .get(&url)
            .timeout(GEMINI_META_TIMEOUT)
            .header("x-goog-api-key", self.api_key.as_str().trim())
            .send()
            .await
            .map_err(|e| map_transport_error("Gemini", &e))?;
        let status = resp.status();
        if !status.is_success() {
            let err_bytes = read_error_body(resp).await;
            return Err(map_http_status_error("Gemini", status.as_u16(), &err_bytes));
        }
        let bytes = read_bytes_limited_for("Gemini", resp, 4 << 20).await?;
        let parsed: ModelsResp =
            serde_json::from_slice(&bytes).map_err(|e| map_decode_error("Gemini", e))?;
        Ok(parsed
            .models
            .into_iter()
            .filter_map(|m| {
                let s = m.name.trim();
                let s = s.strip_prefix("models/").unwrap_or(s);
                (!s.is_empty()).then(|| s.to_string())
            })
            .collect())
    }

    async fn build_request_body<'a>(
        &self,
        req: &'a GeminiRequest<'_>,
    ) -> Result<(GeminiGenerateRequest<'a>, usize)> {
        let mut contents = Vec::with_capacity(req.messages.len());
        let mut remaining = DEFAULT_MAX_MEDIA_BYTES;
        let mut text_est = 0usize;
        let mut media_est = 0usize;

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
                            text_est = text_est.saturating_add(text.len());
                            parts.push(GeminiPartOut::Text { text });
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
                        media_est = media_est.saturating_add(data.len());
                        parts.push(GeminiPartOut::InlineData {
                            inline_data: GeminiInlineDataOut {
                                mime_type: resolved_mime,
                                data: MediaBytes::Owned(data),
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
                        media_est = media_est.saturating_add(data.len());
                        let resolved_mime = resolve_mime_type("", media_type, data);
                        parts.push(GeminiPartOut::InlineData {
                            inline_data: GeminiInlineDataOut {
                                mime_type: resolved_mime,
                                data: MediaBytes::Borrowed(data.as_ref()),
                            },
                        });
                    }
                }
            }
            if !parts.is_empty() {
                contents.push(GeminiContentOut { role, parts });
            }
        }

        let system_instruction = {
            let inst_parts: Vec<GeminiPartOut<'a>> = req
                .instructions
                .iter()
                .filter(|s| !s.is_empty())
                .map(|s| {
                    text_est = text_est.saturating_add(s.len());
                    GeminiPartOut::Text { text: s }
                })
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

        let extra_cap = text_est.saturating_add(estimate_base64_json_bytes(media_est));
        Ok((
            GeminiGenerateRequest {
                contents,
                system_instruction,
                tools: (!tools.is_empty()).then_some(tools),
                generation_config: (!gen_cfg.is_empty()).then_some(gen_cfg),
            },
            extra_cap,
        ))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use futures_util::StreamExt;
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

    #[tokio::test]
    async fn inline_images_ignored_on_non_image_models_and_preserved_on_image_models() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let non_image_payload = r#"{"candidates":[{"content":{"parts":[{"text":"Analyzed crop"},{"inlineData":{"mimeType":"image/png","data":"AAAA"}},{"inlineData":{"mimeType":"image/png","data":"BBBB"}},{"inlineData":{"mimeType":"image/png","data":"CCCC"}}]},"finishReason":"STOP"}]}"#;
            let image_model_payload = r#"{"candidates":[{"content":{"parts":[{"text":"Image ready"},{"inlineData":{"mimeType":"image/png","data":"AAAA"}}]},"finishReason":"STOP"}]}"#;
            for idx in 0..6 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let (ctype, body) = match idx {
                    0 => (
                        "text/event-stream",
                        format!("data: {non_image_payload}\n\n"),
                    ),
                    1 => ("application/json", non_image_payload.to_string()),
                    2 => (
                        "text/event-stream",
                        format!("data: {image_model_payload}\n\n"),
                    ),
                    3 => ("application/json", image_model_payload.to_string()),
                    4 => (
                        "text/event-stream",
                        "data: {\"candidates\":[{\"content\":{\"parts\":[]},\"finishReason\":\"STOP\"}]}\n\n"
                            .to_string(),
                    ),
                    _ => (
                        "text/event-stream",
                        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"inlineData\":{\"mimeType\":\"image/png\",\"data\":\"AAAA\"}}]},\"finishReason\":\"STOP\"}]}\n\n"
                            .to_string(),
                    ),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
            parts: std::iter::once(Part::Text(std::sync::Arc::from("chart"))).collect(),
        }];

        // 0) Non-image model SSE ignores intermediate codeExecution inlineData images.
        let mut stream_non_img = client
            .generate_stream(GeminiRequest {
                model: "gemini-4-neon",
                variant: None,
                instructions: &[],
                messages: &msgs,
                image_opts: None,
            })
            .await
            .unwrap();
        let mut saw_text = false;
        let mut img_count = 0usize;
        while let Some(item) = stream_non_img.next().await {
            match item.unwrap() {
                ProviderEvent::Delta(t) if t == "Analyzed crop" => saw_text = true,
                ProviderEvent::Image(_) => img_count += 1,
                _ => {}
            }
        }
        assert!(saw_text, "expected text delta from non-image model stream");
        assert_eq!(
            img_count, 0,
            "non-image model stream must drop inlineData images"
        );

        // 1) Non-image model buffered generate also ignores intermediate inlineData images.
        let out_non_img = client
            .generate(GeminiRequest {
                model: "gemini-4-neon",
                variant: None,
                instructions: &[],
                messages: &msgs,
                image_opts: None,
            })
            .await
            .unwrap();
        assert_eq!(out_non_img.text, "Analyzed crop");
        assert!(
            out_non_img.images.is_empty(),
            "non-image model buffered generate must drop inlineData images"
        );

        // 2) Native image model SSE preserves both text and inlineData image.
        let mut stream_img = client
            .generate_stream(GeminiRequest {
                model: "gemini-2.5-flash-image",
                variant: None,
                instructions: &[],
                messages: &msgs,
                image_opts: None,
            })
            .await
            .unwrap();
        let mut saw_img_text = false;
        let mut saw_image = false;
        while let Some(item) = stream_img.next().await {
            match item.unwrap() {
                ProviderEvent::Delta(t) if t == "Image ready" => saw_img_text = true,
                ProviderEvent::Image(img)
                    if img.media_type == "image/png" && img.data.as_ref() == b"\0\0\0" =>
                {
                    saw_image = true;
                }
                _ => {}
            }
        }
        assert!(saw_img_text, "expected text delta alongside native image");
        assert!(saw_image, "expected native image in stream");

        // 3) Native image model buffered generate preserves both text and inlineData image.
        let out_img = client
            .generate(GeminiRequest {
                model: "gemini-2.5-flash-image",
                variant: None,
                instructions: &[],
                messages: &msgs,
                image_opts: None,
            })
            .await
            .unwrap();
        assert_eq!(out_img.text, "Image ready");
        assert_eq!(out_img.images.len(), 1);
        assert_eq!(out_img.images[0].media_type, "image/png");
        assert_eq!(out_img.images[0].data.as_ref(), b"\0\0\0");

        // 4) Empty SSE stream yields Unavailable.
        let mut stream_empty = client
            .generate_stream(GeminiRequest {
                model: "gemini-2.5-flash",
                variant: None,
                instructions: &[],
                messages: &msgs,
                image_opts: None,
            })
            .await
            .unwrap();
        let mut empty_err = None;
        while let Some(item) = stream_empty.next().await {
            if let Err(e) = item {
                empty_err = Some(e);
            }
        }
        assert_eq!(empty_err.unwrap().kind(), ErrorKind::Unavailable);

        // 5) Non-image stream containing only inlineData and no text also fails as Unavailable.
        let mut stream_img_only = client
            .generate_stream(GeminiRequest {
                model: "gemini-4-neon",
                variant: None,
                instructions: &[],
                messages: &msgs,
                image_opts: None,
            })
            .await
            .unwrap();
        let mut img_only_err = None;
        while let Some(item) = stream_img_only.next().await {
            if let Err(e) = item {
                img_only_err = Some(e);
            }
        }
        assert_eq!(img_only_err.unwrap().kind(), ErrorKind::Unavailable);

        srv.await.unwrap();
    }
}
