//! Thin Google AI Studio (`Gemini` Developer API) client supporting buffered & SSE streaming calls.

mod wire;

use std::time::Duration;

use rb_core::types::{ImageOptions, is_gemini_image_model};
use rb_core::{DomainError, ErrorKind, Message, Part, Result, Role, json_struct};

use self::wire::{
    GeminiContentOut, GeminiGenerateRequest, GeminiGenerationConfig, GeminiInlineDataOut,
    GeminiPartOut, GeminiResponse, GeminiSystemInstruction, GeminiThinkingConfig, SseChunkState,
    build_image_config, parse_full_response, parse_thinking_level, supports_image_search_grounding,
};
use crate::config::Secret;
use crate::http::{
    DEFAULT_MAX_MEDIA_BYTES, HTTP_TEXT, HttpClients, fetch_media_limited, resolve_mime_type,
    send_bytes, send_raw,
};
use crate::providers::transport::{
    MediaBytes, drive_sse_stream, encode_json_with_capacity, estimate_base64_json_bytes,
    map_decode_error, missing_api_key, normalize_transcript,
};
use crate::providers::{GenerateOutput, ProviderEvent, ProviderStream};
use crate::stream::{ChannelStream, STREAM_CHANNEL_CAPACITY};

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
        || normalized.contains('/')
        || !normalized
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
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

    fn post_json(&self, url: &str, body: Vec<u8>) -> reqwest::RequestBuilder {
        self.http
            .trusted
            .post(url)
            .header("x-goog-api-key", self.api_key.as_str().trim())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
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
        let bytes = crate::http::send_bytes_with_idle(
            "Gemini",
            self.post_json(&url, req_bytes),
            MAX_GEMINI_RESP_BYTES,
            Duration::from_secs(180),
        )
        .await?;

        let parsed: GeminiResponse<'_> =
            serde_json::from_slice(&bytes).map_err(|e| map_decode_error("Gemini", e))?;
        let allow_images = is_gemini_image_model(model);
        parse_full_response(model, parsed, allow_images)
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
        let resp = send_raw("Gemini", self.post_json(&url, req_bytes)).await?;

        let model_fallback = model.to_string();
        let allow_images = is_gemini_image_model(model);
        Ok(ChannelStream::spawn_channel(
            STREAM_CHANNEL_CAPACITY,
            move |tx| async move {
                let mut st = SseChunkState::new(model_fallback, allow_images);
                if drive_sse_stream("Gemini", resp, &tx, &mut st)
                    .await
                    .is_none()
                {
                    return;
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
        json_struct! {
            struct ModelItem {
                name: String,
            }
        }
        json_struct! {
            struct ModelsResp {
                models: Vec<ModelItem>,
            }
        }
        self.require_ready()?;
        let url = format!("{}/{}/models?pageSize=100", self.base_url, self.api_version);
        let req = self
            .http
            .trusted
            .get(&url)
            .timeout(GEMINI_META_TIMEOUT)
            .header("x-goog-api-key", self.api_key.as_str().trim());
        let bytes = send_bytes("Gemini", req, 4 << 20).await?;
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
                    Part::File(file) => {
                        let url = &file.url;
                        let media_type = &file.media_type;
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
                    Part::InlineFile(file) => {
                        let data = &file.data;
                        let media_type = &file.media_type;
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
mod tests {
    use futures_util::StreamExt;

    use super::*;
    use crate::test_support::{MockHttpServer, MockResponse, shared_http};

    #[test]
    fn model_name_validation_rejects_traversal_and_query_smuggling() {
        assert!(validate_model_name("gemini-2.5-flash").is_ok());
        assert!(validate_model_name("models/gemini-2.5-pro:latest").is_ok());
        assert!(validate_model_name("").is_err());
        assert!(validate_model_name("../other").is_err());
        assert!(validate_model_name("gemini-2.5-pro?key=evil").is_err());
        assert!(validate_model_name("models/gemini-2.5-pro/evil").is_err());
        assert!(validate_model_name("gemini 2.5").is_err());
    }

    #[tokio::test]
    async fn sse_stream_emits_single_usage_and_surfaces_safety_blocks() {
        let srv = MockHttpServer::spawn_sequence(vec![
            MockResponse::sse(concat!(
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Hi \"}]}}],\"usageMetadata\":{\"promptTokenCount\":4,\"candidatesTokenCount\":1,\"totalTokenCount\":5}}\n\n",
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"there\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":4,\"candidatesTokenCount\":2,\"totalTokenCount\":6},\"modelVersion\":\"gemini-2.5-flash-002\"}\n\n"
            )),
            MockResponse::sse("data: {\"candidates\":[{\"finishReason\":\"SAFETY\"}]}\n\n"),
        ])
        .await
        .unwrap();

        let client = GeminiClient::new("test-key", "v1beta", shared_http().unwrap())
            .with_base_url(srv.url());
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
    }

    #[tokio::test]
    async fn inline_images_ignored_on_non_image_models_and_preserved_on_image_models() {
        let non_image_payload = r#"{"candidates":[{"content":{"parts":[{"text":"Analyzed crop"},{"inlineData":{"mimeType":"image/png","data":"AAAA"}},{"inlineData":{"mimeType":"image/png","data":"BBBB"}},{"inlineData":{"mimeType":"image/png","data":"CCCC"}}]},"finishReason":"STOP"}]}"#;
        let image_model_payload = r#"{"candidates":[{"content":{"parts":[{"text":"Image ready"},{"inlineData":{"mimeType":"image/png","data":"AAAA"}}]},"finishReason":"STOP"}]}"#;
        let srv = MockHttpServer::spawn_sequence(vec![
            MockResponse::sse(format!("data: {non_image_payload}\n\n")),
            MockResponse::json(non_image_payload),
            MockResponse::sse(format!("data: {image_model_payload}\n\n")),
            MockResponse::json(image_model_payload),
            MockResponse::sse(
                "data: {\"candidates\":[{\"content\":{\"parts\":[]},\"finishReason\":\"STOP\"}]}\n\n",
            ),
            MockResponse::sse(
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"inlineData\":{\"mimeType\":\"image/png\",\"data\":\"AAAA\"}}]},\"finishReason\":\"STOP\"}]}\n\n",
            ),
        ])
        .await
        .unwrap();

        let client = GeminiClient::new("test-key", "v1beta", shared_http().unwrap())
            .with_base_url(srv.url());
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
    }
}
