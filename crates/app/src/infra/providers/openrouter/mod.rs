//! Thin `OpenRouter` REST adapter (Chat Completions + SSE, Server-Tool Agent, Alpha Decisions, Models, Credits).

mod wire;

use std::ops::ControlFlow;
use std::time::Duration;

use bytes::Bytes;
use rb_core::i18n::LocaleTable;
use rb_core::media::{decode_data_url, is_safe_raster_mime, strip_data_url_prefix};
use rb_core::{CatalogEntry, DomainError, ErrorKind, ImageFile, Message, Result, Usage};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;

use self::wire::{
    ChatCompletionResponse, ChatImageItem, ChatStreamChunk, build_chat_request,
    extract_assistant_text,
};
use crate::config::Secret;
use crate::infra::http::{
    DEFAULT_MAX_MEDIA_BYTES, HTTP_TEXT, HttpClients, fetch_media_limited, read_bytes_limited_for,
    resolve_mime_type,
};
use crate::infra::providers::transport::{
    CompletionUsage, SseBatchReader, StreamFinishGuard, encode_json_with_capacity,
    format_upstream_error_obj, map_decode_error, map_http_status_error, map_transport_error,
    missing_api_key, normalize_transcript, read_error_body,
};
use crate::infra::providers::{GenerateOutput, ProviderEvent, ProviderStream};
use crate::infra::stream::{ChannelStream, STREAM_CHANNEL_CAPACITY};

const DEFAULT_OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
const MAX_OPENROUTER_RESP_BYTES: usize = 32 << 20;
const OPENROUTER_META_TIMEOUT: Duration = Duration::from_secs(30);

struct OpenRouterText {
    content_filtered: &'static str,
}

static TEXT: LocaleTable<OpenRouterText> = LocaleTable {
    zh: &OpenRouterText {
        content_filtered: "OpenRouter 响应被内容安全策略拦截",
    },
    en: &OpenRouterText {
        content_filtered: "OpenRouter response blocked by content safety filter",
    },
};

fn content_filtered_error() -> DomainError {
    DomainError::i18n(ErrorKind::InvalidInput, |loc| {
        TEXT.get(loc).content_filtered
    })
}

/// Chat/Agent request payload for [`OpenRouterClient`].
#[derive(Debug, Clone)]
pub struct OpenRouterRequest<'a> {
    pub model: &'a str,
    pub provider: Option<&'a str>,
    pub variant: Option<&'a str>,
    pub agent_mode: bool,
    pub instructions: &'a [String],
    pub messages: &'a [Message],
}

/// Thin REST client for `OpenRouter` API v1.
#[derive(Debug, Clone)]
pub struct OpenRouterClient {
    api_key: Secret,
    base_url: String,
    http: HttpClients,
}

enum StreamImagePayload {
    Decoded(ImageFile),
    RemoteUrl(String),
}

struct DecodedStreamChunk {
    model: String,
    error: Option<Value>,
    content: Option<String>,
    refusal: Option<String>,
    images: Vec<StreamImagePayload>,
    finish_reason: Option<String>,
    usage: Option<CompletionUsage>,
}

fn resolve_image_items(
    images: Vec<ChatImageItem<'_>>,
    remaining_img_bytes: &mut usize,
) -> Result<Vec<StreamImagePayload>> {
    let mut out = Vec::with_capacity(images.len());
    for img in images {
        let url = img.image_url.url.trim();
        if url.is_empty() {
            continue;
        }
        if strip_data_url_prefix(url).is_some() {
            if *remaining_img_bytes == 0 {
                return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                    HTTP_TEXT.get(loc).media_total_too_large
                }));
            }
            let (raw, declared_mime) = decode_data_url(url, *remaining_img_bytes)?;
            if raw.is_empty() {
                continue;
            }
            *remaining_img_bytes = remaining_img_bytes.saturating_sub(raw.len());
            let media_type = resolve_mime_type(&declared_mime, "image", &raw);
            if !is_safe_raster_mime(&media_type) {
                continue;
            }
            out.push(StreamImagePayload::Decoded(ImageFile {
                media_type,
                data: Bytes::from(raw),
            }));
        } else {
            out.push(StreamImagePayload::RemoteUrl(url.to_string()));
        }
    }
    Ok(out)
}

fn decode_openrouter_chunk(
    raw_json: &str,
    remaining_img_bytes: &mut usize,
) -> Result<DecodedStreamChunk> {
    let parsed: ChatStreamChunk<'_> =
        serde_json::from_str(raw_json).map_err(|e| map_decode_error("OpenRouter", e))?;
    let mut content = None;
    let mut refusal = None;
    let mut images = Vec::new();
    let mut finish_reason = None;
    if let Some(choice) = parsed.choices.into_iter().next() {
        content = choice.delta.content;
        refusal = choice.delta.refusal;
        images = resolve_image_items(choice.delta.images, remaining_img_bytes)?;
        finish_reason = choice.finish_reason;
    }
    Ok(DecodedStreamChunk {
        model: parsed.model,
        error: parsed.error,
        content,
        refusal,
        images,
        finish_reason,
        usage: parsed.usage,
    })
}

async fn emit_openrouter_chunk(
    parsed: DecodedStreamChunk,
    tx: &mpsc::Sender<Result<ProviderEvent>>,
    http: &HttpClients,
    last_model: &mut String,
    remaining_img_bytes: &mut usize,
    guard: &mut StreamFinishGuard,
) -> ControlFlow<Option<DomainError>> {
    if !parsed.model.is_empty() {
        *last_model = parsed.model;
    }
    if let Some(err_obj) = parsed.error {
        return ControlFlow::Break(Some(format_upstream_error_obj("OpenRouter", &err_obj)));
    }
    if let Some(reason) = parsed.finish_reason.as_deref() {
        if reason.eq_ignore_ascii_case("content_filter") {
            guard.record_safety_block(content_filtered_error());
        } else if reason.eq_ignore_ascii_case("error") {
            guard.record_safety_block(DomainError::i18n_tpl(
                ErrorKind::Unavailable,
                |loc| HTTP_TEXT.get(loc).upstream_request_failed,
                &[("service", "OpenRouter")],
            ));
        }
    }
    if let Some(content) = parsed.content
        && !content.is_empty()
    {
        guard.record_text(&content);
        if tx.send(Ok(ProviderEvent::Delta(content))).await.is_err() {
            return ControlFlow::Break(None);
        }
    }
    if let Some(refusal) = parsed.refusal
        && !refusal.is_empty()
    {
        guard.record_text(&refusal);
        if tx.send(Ok(ProviderEvent::Delta(refusal))).await.is_err() {
            return ControlFlow::Break(None);
        }
    }
    for img in parsed.images {
        let item = match img {
            StreamImagePayload::Decoded(item) => item,
            StreamImagePayload::RemoteUrl(url) => {
                if *remaining_img_bytes == 0 {
                    return ControlFlow::Break(Some(DomainError::i18n(
                        ErrorKind::InvalidInput,
                        |loc| HTTP_TEXT.get(loc).media_total_too_large,
                    )));
                }
                let (data, media_type) =
                    match fetch_media_limited(http, &url, "image", *remaining_img_bytes).await {
                        Ok(ok) => ok,
                        Err(err) => {
                            return ControlFlow::Break(Some(err));
                        }
                    };
                *remaining_img_bytes = remaining_img_bytes.saturating_sub(data.len());
                if !is_safe_raster_mime(&media_type) {
                    continue;
                }
                ImageFile { media_type, data }
            }
        };
        guard.record_image();
        if tx.send(Ok(ProviderEvent::Image(item))).await.is_err() {
            return ControlFlow::Break(None);
        }
    }
    if let Some(u) = parsed.usage
        && tx
            .send(Ok(ProviderEvent::Usage(u.into_domain())))
            .await
            .is_err()
    {
        return ControlFlow::Break(None);
    }
    ControlFlow::Continue(())
}

impl OpenRouterClient {
    pub fn new(api_key: impl Into<String>, http: HttpClients) -> Self {
        Self {
            api_key: Secret::new(api_key),
            base_url: DEFAULT_OPENROUTER_BASE_URL.to_string(),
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
            return Err(missing_api_key("OPENROUTER_API_KEY"));
        }
        Ok(())
    }

    fn serialize_chat_request(req: &OpenRouterRequest<'_>, stream: bool) -> Result<Vec<u8>> {
        let (norm_inst, norm_msgs) = normalize_transcript(req.instructions, req.messages);
        let norm_req = OpenRouterRequest {
            model: req.model,
            provider: req.provider,
            variant: req.variant,
            agent_mode: req.agent_mode,
            instructions: &norm_inst,
            messages: &norm_msgs,
        };
        let (body, extra_cap) = build_chat_request(&norm_req, stream)?;
        encode_json_with_capacity(&body, extra_cap, "OpenRouter")
    }

    /// Buffered chat completion (`/chat/completions`).
    pub async fn generate(&self, req: OpenRouterRequest<'_>) -> Result<GenerateOutput> {
        self.require_ready()?;
        let req_bytes = Self::serialize_chat_request(&req, false)?;
        let url = format!("{}/chat/completions", self.base_url);
        let resp = self
            .http
            .trusted
            .post(&url)
            .bearer_auth(self.api_key.as_str().trim())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(req_bytes)
            .send()
            .await
            .map_err(|e| map_transport_error("OpenRouter", &e))?;

        let status = resp.status();
        if !status.is_success() {
            let err_bytes = read_error_body(resp).await;
            return Err(map_http_status_error(
                "OpenRouter",
                status.as_u16(),
                &err_bytes,
            ));
        }
        let bytes = read_bytes_limited_for("OpenRouter", resp, MAX_OPENROUTER_RESP_BYTES).await?;

        let parsed: ChatCompletionResponse<'_> =
            serde_json::from_slice(&bytes).map_err(|e| map_decode_error("OpenRouter", e))?;
        if let Some(err_obj) = parsed.error {
            return Err(format_upstream_error_obj("OpenRouter", &err_obj));
        }
        let Some(choice) = parsed.choices.into_iter().next() else {
            return Err(DomainError::i18n_tpl(
                ErrorKind::Unavailable,
                |loc| HTTP_TEXT.get(loc).upstream_empty_reply,
                &[("service", "OpenRouter")],
            ));
        };
        if let Some(reason) = choice.finish_reason.as_deref() {
            if reason.eq_ignore_ascii_case("content_filter") {
                return Err(content_filtered_error());
            }
            if reason.eq_ignore_ascii_case("error") {
                return Err(DomainError::i18n_tpl(
                    ErrorKind::Unavailable,
                    |loc| HTTP_TEXT.get(loc).upstream_request_failed,
                    &[("service", "OpenRouter")],
                ));
            }
        }
        let mut text = extract_assistant_text(choice.message.content.as_ref());
        if text.is_empty()
            && let Some(refusal) = choice.message.refusal
        {
            text = refusal;
        }

        let mut remaining = DEFAULT_MAX_MEDIA_BYTES;
        let pending_images = resolve_image_items(choice.message.images, &mut remaining)?;
        let usage = parsed.usage.map_or_default(CompletionUsage::into_domain);
        let model_id = if parsed.model.is_empty() {
            req.model.to_string()
        } else {
            parsed.model
        };
        drop(bytes);

        let mut images = Vec::with_capacity(pending_images.len());
        for img in pending_images {
            match img {
                StreamImagePayload::Decoded(item) => images.push(item),
                StreamImagePayload::RemoteUrl(url) => {
                    if remaining == 0 {
                        return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                            HTTP_TEXT.get(loc).media_total_too_large
                        }));
                    }
                    let (data, media_type) =
                        fetch_media_limited(&self.http, &url, "image", remaining).await?;
                    remaining = remaining.saturating_sub(data.len());
                    if is_safe_raster_mime(&media_type) {
                        images.push(ImageFile { media_type, data });
                    }
                }
            }
        }

        if text.trim().is_empty() && images.is_empty() {
            return Err(DomainError::i18n_tpl(
                ErrorKind::Unavailable,
                |loc| HTTP_TEXT.get(loc).upstream_empty_reply,
                &[("service", "OpenRouter")],
            ));
        }
        Ok(GenerateOutput {
            text,
            images,
            usage,
            model_id,
        })
    }

    /// Streaming chat completion (`/chat/completions` with `stream: true`).
    pub async fn generate_stream(&self, req: OpenRouterRequest<'_>) -> Result<ProviderStream> {
        self.require_ready()?;
        let req_bytes = Self::serialize_chat_request(&req, true)?;
        let url = format!("{}/chat/completions", self.base_url);
        let resp = self
            .http
            .trusted
            .post(&url)
            .bearer_auth(self.api_key.as_str().trim())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(req_bytes)
            .send()
            .await
            .map_err(|e| map_transport_error("OpenRouter", &e))?;

        let status = resp.status();
        if !status.is_success() {
            let err_bytes = read_error_body(resp).await;
            return Err(map_http_status_error(
                "OpenRouter",
                status.as_u16(),
                &err_bytes,
            ));
        }

        let fallback_model = req.model.to_string();
        let http = self.http.clone();
        Ok(ChannelStream::spawn_channel(
            STREAM_CHANNEL_CAPACITY,
            move |tx| async move {
                let mut reader = SseBatchReader::new("OpenRouter", resp);
                let mut last_model = fallback_model;
                let mut remaining_img_bytes = DEFAULT_MAX_MEDIA_BYTES;
                let mut guard = StreamFinishGuard::default();
                let mut batch: Vec<DecodedStreamChunk> = Vec::with_capacity(8);

                loop {
                    match reader
                        .next_batch(&mut batch, |raw_json, out| {
                            out.push(decode_openrouter_chunk(raw_json, &mut remaining_img_bytes)?);
                            Ok(())
                        })
                        .await
                    {
                        Ok(true) => {
                            for parsed in batch.drain(..) {
                                if let ControlFlow::Break(maybe_err) = emit_openrouter_chunk(
                                    parsed,
                                    &tx,
                                    &http,
                                    &mut last_model,
                                    &mut remaining_img_bytes,
                                    &mut guard,
                                )
                                .await
                                {
                                    if let Some(err) = maybe_err {
                                        let _ = tx.send(Err(err)).await;
                                    }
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
                if let Err(err) = guard.finish(|| {
                    DomainError::i18n_tpl(
                        ErrorKind::Unavailable,
                        |loc| HTTP_TEXT.get(loc).upstream_empty_reply,
                        &[("service", "OpenRouter")],
                    )
                }) {
                    let _ = tx.send(Err(err)).await;
                    return;
                }
                let _ = tx.send(Ok(ProviderEvent::ModelId(last_model))).await;
            },
        ))
    }

    /// Evaluates structured YAML questions (`jev/<model>` via `/alpha/decisions`).
    pub async fn decide(
        &self,
        model: &str,
        state: &str,
        questions_yaml: &str,
        user: &str,
    ) -> Result<GenerateOutput> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct DecisionsUsage {
            #[serde(deserialize_with = "rb_core::deserialize_null_default")]
            input_tokens: u64,
            #[serde(deserialize_with = "rb_core::deserialize_null_default")]
            output_tokens: u64,
            cost: Option<f64>,
        }
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct DecisionsResp {
            #[serde(deserialize_with = "rb_core::deserialize_null_default")]
            model: String,
            answers: Value,
            #[serde(deserialize_with = "rb_core::deserialize_null_default")]
            usage: DecisionsUsage,
            error: Option<Value>,
        }
        self.require_ready()?;
        let questions: Value = serde_saphyr::from_str(questions_yaml)
            .map_err(|e| DomainError::bad_input(format!("invalid questions YAML: {e}")))?;
        if !questions.is_object() {
            return Err(DomainError::bad_input(
                "invalid questions schema: expected YAML mapping",
            ));
        }

        let mut req_body = serde_json::json!({
            "model": model,
            "state": state,
            "questions": questions,
        });
        if !user.is_empty()
            && let Some(obj) = req_body.as_object_mut()
        {
            obj.insert("user".to_string(), Value::String(user.to_string()));
        }

        let url = format!("{}/alpha/decisions", self.base_url);
        let resp = self
            .http
            .trusted
            .post(&url)
            .bearer_auth(self.api_key.as_str().trim())
            .json(&req_body)
            .send()
            .await
            .map_err(|e| map_transport_error("OpenRouter", &e))?;
        let status = resp.status();
        if !status.is_success() {
            let err_bytes = read_error_body(resp).await;
            return Err(map_http_status_error(
                "OpenRouter",
                status.as_u16(),
                &err_bytes,
            ));
        }
        let bytes = read_bytes_limited_for("OpenRouter", resp, MAX_OPENROUTER_RESP_BYTES).await?;

        let parsed: DecisionsResp =
            serde_json::from_slice(&bytes).map_err(|e| map_decode_error("OpenRouter", e))?;
        if let Some(err_obj) = parsed.error.as_ref().filter(|v| !v.is_null()) {
            return Err(format_upstream_error_obj("OpenRouter", err_obj));
        }
        if parsed.answers.is_null() {
            return Err(DomainError::i18n_tpl(
                ErrorKind::Unavailable,
                |loc| HTTP_TEXT.get(loc).upstream_empty_reply,
                &[("service", "OpenRouter")],
            ));
        }
        let yaml_text = serde_saphyr::to_string(&parsed.answers)
            .map_err(|e| DomainError::internal(format!("encode answers YAML: {e}")))?;

        let usage = Usage {
            input_tokens: parsed.usage.input_tokens,
            output_tokens: parsed.usage.output_tokens,
            reasoning_tokens: 0,
            total_tokens: parsed
                .usage
                .input_tokens
                .saturating_add(parsed.usage.output_tokens),
            cost: parsed.usage.cost,
        };
        Ok(GenerateOutput {
            text: yaml_text,
            images: Vec::new(),
            usage,
            model_id: parsed.model,
        })
    }

    /// Lists `OpenRouter` models (`/models`).
    pub async fn list_models(&self) -> Result<Vec<CatalogEntry>> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Pricing {
            #[serde(deserialize_with = "rb_core::deserialize_null_default")]
            prompt: String,
            #[serde(deserialize_with = "rb_core::deserialize_null_default")]
            completion: String,
        }
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct ModelRow {
            #[serde(deserialize_with = "rb_core::deserialize_null_default")]
            id: String,
            #[serde(deserialize_with = "rb_core::deserialize_null_default")]
            pricing: Pricing,
        }
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct ModelsResp {
            #[serde(deserialize_with = "rb_core::deserialize_null_default")]
            data: Vec<ModelRow>,
        }
        self.require_ready()?;
        let url = format!("{}/models", self.base_url);
        let resp = self
            .http
            .trusted
            .get(&url)
            .timeout(OPENROUTER_META_TIMEOUT)
            .bearer_auth(self.api_key.as_str().trim())
            .send()
            .await
            .map_err(|e| map_transport_error("OpenRouter", &e))?;
        let status = resp.status();
        if !status.is_success() {
            let err_bytes = read_error_body(resp).await;
            return Err(map_http_status_error(
                "OpenRouter",
                status.as_u16(),
                &err_bytes,
            ));
        }
        let bytes = read_bytes_limited_for("OpenRouter", resp, MAX_OPENROUTER_RESP_BYTES).await?;
        let parsed: ModelsResp =
            serde_json::from_slice(&bytes).map_err(|e| map_decode_error("OpenRouter", e))?;
        Ok(parsed
            .data
            .into_iter()
            .map(|m| CatalogEntry {
                id: m.id,
                prompt_price: m.pricing.prompt,
                completion_price: m.pricing.completion,
            })
            .collect())
    }

    /// Fetches `OpenRouter` account credits (`total_credits`, `total_usage`).
    pub async fn get_credits(&self) -> Result<(f64, f64)> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct CreditsData {
            #[serde(deserialize_with = "rb_core::deserialize_null_default")]
            total_credits: f64,
            #[serde(deserialize_with = "rb_core::deserialize_null_default")]
            total_usage: f64,
        }
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct CreditsResp {
            #[serde(deserialize_with = "rb_core::deserialize_null_default")]
            data: CreditsData,
        }
        self.require_ready()?;
        let url = format!("{}/credits", self.base_url);
        let resp = self
            .http
            .trusted
            .get(&url)
            .timeout(OPENROUTER_META_TIMEOUT)
            .bearer_auth(self.api_key.as_str().trim())
            .send()
            .await
            .map_err(|e| map_transport_error("OpenRouter", &e))?;
        let status = resp.status();
        if !status.is_success() {
            let err_bytes = read_error_body(resp).await;
            return Err(map_http_status_error(
                "OpenRouter",
                status.as_u16(),
                &err_bytes,
            ));
        }
        let bytes = read_bytes_limited_for("OpenRouter", resp, 1024 * 1024).await?;
        let parsed: CreditsResp =
            serde_json::from_slice(&bytes).map_err(|e| map_decode_error("OpenRouter", e))?;
        Ok((parsed.data.total_credits, parsed.data.total_usage))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use futures_util::StreamExt;
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn jev_yaml_mapping_roundtrip_via_serde_saphyr() {
        let yaml = "route:\n  type: string\n  enum: [fast, smart]\nconfidence:\n  type: number\n";
        let val: Value = serde_saphyr::from_str(yaml).unwrap();
        assert!(val.is_object());
        assert_eq!(val["route"]["enum"][0], "fast");

        let re_encoded = serde_saphyr::to_string(&val).unwrap();
        let reparsed: Value = serde_saphyr::from_str(&re_encoded).unwrap();
        assert_eq!(reparsed, val);

        let non_map: Value = serde_saphyr::from_str("- item1\n- item2\n").unwrap();
        assert!(!non_map.is_object());
    }

    #[tokio::test]
    async fn handles_null_wire_fields_finish_error_and_empty_images() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for idx in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let (ctype, body) = match idx {
                    0 => (
                        "application/json",
                        r#"{"data":[{"id":"m1","pricing":{"prompt":null,"completion":"0"}},{"id":"m2","pricing":null}]}"#,
                    ),
                    1 => (
                        "application/json",
                        r#"{"model":null,"usage":null,"answers":null,"error":{"message":"decision rejected"}}"#,
                    ),
                    2 => (
                        "text/event-stream",
                        "data: {\"model\":null,\"choices\":[{\"delta\":{\"content\":\"partial\",\"images\":null}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"error\"}]}\n\ndata: [DONE]\n\n",
                    ),
                    _ => (
                        "application/json",
                        r#"{"model":"openai/gpt-5","choices":[{"finish_reason":"stop","message":{"content":"ok","images":[{"image_url":{"url":""}},{"image_url":{"url":"data:image/png;base64,"}},{"image_url":{"url":"data:image/png;base64,AAAA"}}]}}]}"#,
                    ),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = OpenRouterClient::new("test-or-key", HttpClients::new().unwrap())
            .with_base_url(format!("http://{addr}"));
        let models = client.list_models().await.unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].completion_price, "0");
        assert_eq!(models[1].prompt_price, "");

        let dec_err = client
            .decide("openai/gpt-5", "state", "q:\n  type: string\n", "u1")
            .await
            .unwrap_err();
        assert!(dec_err.user_message().contains("decision rejected"));

        let msgs = vec![Message {
            role: rb_core::Role::User,
            parts: smallvec::smallvec![rb_core::Part::text("hi")],
        }];
        let mut st = client
            .generate_stream(OpenRouterRequest {
                model: "openai/gpt-5",
                provider: None,
                variant: None,
                agent_mode: false,
                instructions: &[],
                messages: &msgs,
            })
            .await
            .unwrap();
        let mut saw_err = None;
        while let Some(item) = st.next().await {
            if let Err(e) = item {
                saw_err = Some(e);
            }
        }
        assert_eq!(saw_err.unwrap().kind(), ErrorKind::Unavailable);

        let out = client
            .generate(OpenRouterRequest {
                model: "openai/gpt-5",
                provider: None,
                variant: None,
                agent_mode: false,
                instructions: &[],
                messages: &msgs,
            })
            .await
            .unwrap();
        assert_eq!(out.text, "ok");
        assert_eq!(out.images.len(), 1);

        srv.await.unwrap();
    }
}
