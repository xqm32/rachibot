//! Thin official `DeepSeek` REST & SSE adapter (`api.deepseek.com`), supporting thinking mode,
//! server-side web tools (`deepseek-flash`), vision inputs, `/files` document upload, `/models`,
//! and `/user/balance`.

mod wire;

use std::borrow::Cow;
use std::ops::ControlFlow;
use std::time::Duration;

use bytes::Bytes;
use rb_core::i18n::LocaleTable;
use rb_core::media::{normalize_mime, strip_data_url_prefix};
use rb_core::{DomainError, ErrorKind, Message, Part, Result, Role};
use reqwest::multipart::{Form, Part as MultipartPart};
use serde::Deserialize;
use tokio::sync::mpsc;

use self::wire::{
    CompletionUsage, DeepSeekCompletionResponse, DeepSeekContentOut, DeepSeekContentPartOut,
    DeepSeekImageUrlOut, DeepSeekMessageOut, DeepSeekStreamChunk, MediaBytes, MediaPayloadOut,
    build_chat_request_payload, default_filename_for_mime, file_upload_purpose,
    has_image_extension, is_deepseek_image_mime, resolve_upload_filename,
};
pub use self::wire::{DeepSeekBalance, DeepSeekBalanceInfo};
use crate::config::Secret;
use crate::infra::http::{
    DEFAULT_MAX_MEDIA_BYTES, HTTP_TEXT, HttpClients, fetch_media_limited, read_bytes_limited_for,
    resolve_mime_type,
};
use crate::infra::providers::transport::{
    SseBatchReader, StreamFinishGuard, encode_json_with_capacity, estimate_base64_json_bytes,
    format_upstream_error_obj, map_decode_error, map_http_status_error, map_transport_error,
    missing_api_key, normalize_transcript, read_error_body,
};
use crate::infra::providers::{GenerateOutput, ProviderEvent, ProviderStream};
use crate::infra::stream::{ChannelStream, STREAM_CHANNEL_CAPACITY};

const DEFAULT_DEEPSEEK_BASE_URL: &str = "https://api.deepseek.com";
const MAX_DEEPSEEK_RESP_BYTES: usize = 32 << 20;
const DEEPSEEK_META_TIMEOUT: Duration = Duration::from_secs(30);

struct DeepSeekText {
    content_filtered: &'static str,
}

static TEXT: LocaleTable<DeepSeekText> = LocaleTable {
    zh: &DeepSeekText {
        content_filtered: "DeepSeek 响应被内容安全策略拦截",
    },
    en: &DeepSeekText {
        content_filtered: "DeepSeek response blocked by content safety filter",
    },
};

fn content_filtered_error() -> DomainError {
    DomainError::i18n(ErrorKind::InvalidInput, |loc| {
        TEXT.get(loc).content_filtered
    })
}

/// Generation request payload for [`DeepSeekClient`].
#[derive(Debug, Clone)]
pub struct DeepSeekRequest<'a> {
    pub model: &'a str,
    pub variant: Option<&'a str>,
    pub instructions: &'a [String],
    pub messages: &'a [Message],
}

/// Thin REST & SSE client for the official `DeepSeek` API.
#[derive(Debug, Clone)]
pub struct DeepSeekClient {
    api_key: Secret,
    base_url: String,
    http: HttpClients,
}

async fn emit_deepseek_chunk(
    parsed: DeepSeekStreamChunk,
    tx: &mpsc::Sender<Result<ProviderEvent>>,
    last_model: &mut String,
    guard: &mut StreamFinishGuard,
) -> ControlFlow<Option<DomainError>> {
    if !parsed.model.is_empty() {
        *last_model = parsed.model;
    }
    if let Some(err_obj) = parsed.error {
        return ControlFlow::Break(Some(format_upstream_error_obj("DeepSeek", &err_obj)));
    }
    if let Some(choice) = parsed.choices.into_iter().next() {
        if choice.finish_reason.as_deref() == Some("content_filter") {
            guard.record_safety_block(content_filtered_error());
        }
        if let Some(content) = choice.delta.content
            && !content.is_empty()
        {
            guard.record_text(&content);
            if tx.send(Ok(ProviderEvent::Delta(content))).await.is_err() {
                return ControlFlow::Break(None);
            }
        }
        if let Some(refusal) = choice.delta.refusal
            && !refusal.is_empty()
        {
            guard.record_text(&refusal);
            if tx.send(Ok(ProviderEvent::Delta(refusal))).await.is_err() {
                return ControlFlow::Break(None);
            }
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

impl DeepSeekClient {
    pub fn new(api_key: impl Into<String>, base_url: &str, http: HttpClients) -> Self {
        let trimmed = base_url.trim().trim_end_matches('/');
        Self {
            api_key: Secret::new(api_key),
            base_url: if trimmed.is_empty() {
                DEFAULT_DEEPSEEK_BASE_URL.to_string()
            } else {
                trimmed.to_string()
            },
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
            return Err(missing_api_key("DEEPSEEK_API_KEY"));
        }
        Ok(())
    }

    async fn upload_document_file(
        &self,
        data: Bytes,
        filename: &str,
        purpose: &str,
    ) -> Result<String> {
        #[derive(Deserialize, Default)]
        struct UploadedFileResp {
            #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
            id: String,
        }

        let _media_permit = self.http.acquire_media_permit().await?;
        let len = u64::try_from(data.len()).unwrap_or(u64::MAX);
        // DeepSeek requires `purpose` to appear before `file` in multipart forms for documents.
        let form = Form::new()
            .text("purpose", purpose.to_string())
            .text("expires_after[anchor]", "created_at")
            .text("expires_after[seconds]", "3600")
            .part(
                "file",
                MultipartPart::stream_with_length(data, len).file_name(filename.to_string()),
            );

        let url = format!("{}/files", self.base_url);
        let resp = self
            .http
            .trusted
            .post(&url)
            .bearer_auth(self.api_key.as_str().trim())
            .multipart(form)
            .send()
            .await
            .map_err(|e| map_transport_error("DeepSeek", &e))?;

        let status = resp.status();
        if !status.is_success() {
            let err_bytes = read_error_body(resp).await;
            return Err(map_http_status_error(
                "DeepSeek",
                status.as_u16(),
                &err_bytes,
            ));
        }
        let bytes = read_bytes_limited_for("DeepSeek", resp, 1024 * 1024).await?;

        let parsed: UploadedFileResp =
            serde_json::from_slice(&bytes).map_err(|e| map_decode_error("DeepSeek", e))?;
        if parsed.id.trim().is_empty() {
            return Err(DomainError::unavailable(
                "DeepSeek /files returned empty file id",
            ));
        }
        Ok(parsed.id)
    }

    async fn build_messages<'a>(
        &self,
        req: &'a DeepSeekRequest<'_>,
    ) -> Result<(Vec<DeepSeekMessageOut<'a>>, usize)> {
        let mut out = Vec::with_capacity(1 + req.messages.len());
        let mut text_est = 0usize;
        let mut media_est = 0usize;

        let non_empty_inst: Vec<&str> = req
            .instructions
            .iter()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .collect();
        match non_empty_inst.as_slice() {
            [] => {}
            [single] => {
                text_est = text_est.saturating_add(single.len());
                out.push(DeepSeekMessageOut {
                    role: "system",
                    content: DeepSeekContentOut::Text(Cow::Borrowed(single)),
                });
            }
            many => {
                let joined = many.join("\n\n");
                text_est = text_est.saturating_add(joined.len());
                out.push(DeepSeekMessageOut {
                    role: "system",
                    content: DeepSeekContentOut::Text(Cow::Owned(joined)),
                });
            }
        }

        let mut remaining = DEFAULT_MAX_MEDIA_BYTES;
        for msg in req.messages {
            if msg.role == Role::Assistant {
                let text = if let [Part::Text(single)] = msg.parts.as_slice() {
                    Cow::Borrowed(single.as_ref())
                } else {
                    let mut combined = String::new();
                    for part in &msg.parts {
                        if let Part::Text(t) = part
                            && !t.is_empty()
                        {
                            if !combined.is_empty() {
                                combined.push_str("\n\n");
                            }
                            combined.push_str(t);
                        }
                    }
                    Cow::Owned(combined)
                };
                if !text.is_empty() {
                    text_est = text_est.saturating_add(text.len());
                    out.push(DeepSeekMessageOut {
                        role: "assistant",
                        content: DeepSeekContentOut::Text(text),
                    });
                }
                continue;
            }

            let role = if msg.role == Role::System {
                "system"
            } else {
                "user"
            };
            let has_media = msg.parts.iter().any(|p| match p {
                Part::File { url, .. } => !url.is_empty(),
                Part::InlineFile { data, .. } => !data.is_empty(),
                Part::Text(_) => false,
            });
            if !has_media {
                let text = if let [Part::Text(single)] = msg.parts.as_slice() {
                    Cow::Borrowed(single.as_ref())
                } else {
                    let mut combined = String::new();
                    for part in &msg.parts {
                        if let Part::Text(t) = part
                            && !t.is_empty()
                        {
                            if !combined.is_empty() {
                                combined.push_str("\n\n");
                            }
                            combined.push_str(t);
                        }
                    }
                    Cow::Owned(combined)
                };
                if !text.is_empty() {
                    text_est = text_est.saturating_add(text.len());
                    out.push(DeepSeekMessageOut {
                        role,
                        content: DeepSeekContentOut::Text(text),
                    });
                }
                continue;
            }

            let mut items = Vec::with_capacity(msg.parts.len());
            for part in &msg.parts {
                match part {
                    Part::Text(t) if !t.is_empty() => {
                        text_est = text_est.saturating_add(t.len());
                        items.push(DeepSeekContentPartOut::Text { text: t.as_ref() });
                    }
                    Part::File { url, media_type } if !url.is_empty() => {
                        let mt = normalize_mime(media_type);
                        let is_data_url = strip_data_url_prefix(url).is_some();
                        let direct_image = !is_data_url
                            && (is_deepseek_image_mime(&mt)
                                || ((mt.is_empty() || mt == "image") && has_image_extension(url)))
                            && url.len() <= 8192;
                        if direct_image {
                            text_est = text_est.saturating_add(url.len());
                            items.push(DeepSeekContentPartOut::ImageUrl {
                                image_url: DeepSeekImageUrlOut {
                                    url: MediaPayloadOut::Url(Cow::Borrowed(url.as_str())),
                                },
                            });
                            continue;
                        }

                        if remaining == 0 {
                            return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                                HTTP_TEXT.get(loc).media_total_too_large
                            }));
                        }
                        let (data, fetched_mime) =
                            fetch_media_limited(&self.http, url, media_type, remaining).await?;
                        remaining = remaining.saturating_sub(data.len());
                        let resolved_mime = resolve_mime_type(&fetched_mime, media_type, &data);
                        if is_deepseek_image_mime(&resolved_mime) {
                            media_est = media_est.saturating_add(data.len());
                            items.push(DeepSeekContentPartOut::ImageUrl {
                                image_url: DeepSeekImageUrlOut {
                                    url: MediaPayloadOut::InlineDataUrl {
                                        media_type: resolved_mime,
                                        data: MediaBytes::Owned(data),
                                    },
                                },
                            });
                        } else {
                            let filename = resolve_upload_filename(url, &resolved_mime);
                            let purpose = file_upload_purpose(&resolved_mime);
                            let file_id =
                                self.upload_document_file(data, &filename, purpose).await?;
                            items.push(DeepSeekContentPartOut::File { file_id });
                        }
                    }
                    Part::InlineFile { data, media_type } if !data.is_empty() => {
                        if data.len() > remaining {
                            return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                                HTTP_TEXT.get(loc).media_total_too_large
                            }));
                        }
                        remaining -= data.len();
                        let resolved_mime = resolve_mime_type("", media_type, data);
                        if is_deepseek_image_mime(&resolved_mime) {
                            media_est = media_est.saturating_add(data.len());
                            items.push(DeepSeekContentPartOut::ImageUrl {
                                image_url: DeepSeekImageUrlOut {
                                    url: MediaPayloadOut::InlineDataUrl {
                                        media_type: resolved_mime,
                                        data: MediaBytes::Borrowed(data.as_ref()),
                                    },
                                },
                            });
                        } else {
                            let filename = default_filename_for_mime(&resolved_mime);
                            let purpose = file_upload_purpose(&resolved_mime);
                            let file_id = self
                                .upload_document_file(data.clone(), filename, purpose)
                                .await?;
                            items.push(DeepSeekContentPartOut::File { file_id });
                        }
                    }
                    _ => {}
                }
            }
            if !items.is_empty() {
                out.push(DeepSeekMessageOut {
                    role,
                    content: DeepSeekContentOut::Parts(items),
                });
            }
        }
        let extra_cap = text_est.saturating_add(estimate_base64_json_bytes(media_est));
        Ok((out, extra_cap))
    }

    async fn serialize_chat_request(
        &self,
        req: &DeepSeekRequest<'_>,
        stream: bool,
    ) -> Result<Vec<u8>> {
        let (norm_inst, norm_msgs) = normalize_transcript(req.instructions, req.messages);
        let norm_req = DeepSeekRequest {
            model: req.model,
            variant: req.variant,
            instructions: &norm_inst,
            messages: &norm_msgs,
        };
        let (messages, extra_cap) = self.build_messages(&norm_req).await?;
        let body = build_chat_request_payload(req.model, req.variant, messages, stream);
        encode_json_with_capacity(&body, extra_cap, "DeepSeek")
    }

    /// Buffered chat completion (`/chat/completions`).
    pub async fn generate(&self, req: DeepSeekRequest<'_>) -> Result<GenerateOutput> {
        self.require_ready()?;
        let req_bytes = self.serialize_chat_request(&req, false).await?;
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
            .map_err(|e| map_transport_error("DeepSeek", &e))?;

        let status = resp.status();
        if !status.is_success() {
            let err_bytes = read_error_body(resp).await;
            return Err(map_http_status_error(
                "DeepSeek",
                status.as_u16(),
                &err_bytes,
            ));
        }
        let bytes = read_bytes_limited_for("DeepSeek", resp, MAX_DEEPSEEK_RESP_BYTES).await?;

        let parsed: DeepSeekCompletionResponse =
            serde_json::from_slice(&bytes).map_err(|e| map_decode_error("DeepSeek", e))?;
        drop(bytes);
        if let Some(err_obj) = parsed.error {
            return Err(format_upstream_error_obj("DeepSeek", &err_obj));
        }
        let Some(choice) = parsed.choices.into_iter().next() else {
            return Err(DomainError::i18n_tpl(
                ErrorKind::Unavailable,
                |loc| HTTP_TEXT.get(loc).upstream_empty_reply,
                &[("service", "DeepSeek")],
            ));
        };
        if choice.finish_reason.as_deref() == Some("content_filter") {
            return Err(content_filtered_error());
        }
        let mut text = choice.message.content.unwrap_or_default();
        if text.is_empty()
            && let Some(refusal) = choice.message.refusal
        {
            text = refusal;
        }
        if text.trim().is_empty() {
            return Err(DomainError::i18n_tpl(
                ErrorKind::Unavailable,
                |loc| HTTP_TEXT.get(loc).upstream_empty_reply,
                &[("service", "DeepSeek")],
            ));
        }

        let usage = parsed.usage.map_or_default(CompletionUsage::into_domain);
        let model_id = if parsed.model.is_empty() {
            req.model.to_string()
        } else {
            parsed.model
        };
        Ok(GenerateOutput {
            text,
            images: Vec::new(),
            usage,
            model_id,
        })
    }

    /// Real-time SSE streaming chat completion (`/chat/completions` with `stream: true`).
    pub async fn generate_stream(&self, req: DeepSeekRequest<'_>) -> Result<ProviderStream> {
        self.require_ready()?;
        let req_bytes = self.serialize_chat_request(&req, true).await?;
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
            .map_err(|e| map_transport_error("DeepSeek", &e))?;

        let status = resp.status();
        if !status.is_success() {
            let err_bytes = read_error_body(resp).await;
            return Err(map_http_status_error(
                "DeepSeek",
                status.as_u16(),
                &err_bytes,
            ));
        }

        let fallback_model = req.model.to_string();
        Ok(ChannelStream::spawn_channel(
            STREAM_CHANNEL_CAPACITY,
            move |tx| async move {
                let mut reader = SseBatchReader::new("DeepSeek", resp);
                let mut last_model = fallback_model;
                let mut guard = StreamFinishGuard::default();
                let mut batch: Vec<DeepSeekStreamChunk> = Vec::with_capacity(8);

                loop {
                    match reader
                        .next_batch(&mut batch, |raw_json, out| {
                            let parsed: DeepSeekStreamChunk = serde_json::from_str(raw_json)
                                .map_err(|e| map_decode_error("DeepSeek", e))?;
                            out.push(parsed);
                            Ok(())
                        })
                        .await
                    {
                        Ok(true) => {
                            for parsed in batch.drain(..) {
                                if let ControlFlow::Break(maybe_err) =
                                    emit_deepseek_chunk(parsed, &tx, &mut last_model, &mut guard)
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
                        &[("service", "DeepSeek")],
                    )
                }) {
                    let _ = tx.send(Err(err)).await;
                    return;
                }
                let _ = tx.send(Ok(ProviderEvent::ModelId(last_model))).await;
            },
        ))
    }

    /// Lists available models from the `DeepSeek` `/models` endpoint.
    pub async fn list_models(&self) -> Result<Vec<String>> {
        #[derive(Deserialize, Default)]
        struct ModelRow {
            #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
            id: String,
        }
        #[derive(Deserialize, Default)]
        struct ModelsResp {
            #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
            data: Vec<ModelRow>,
        }
        self.require_ready()?;
        let url = format!("{}/models", self.base_url);
        let resp = self
            .http
            .trusted
            .get(&url)
            .timeout(DEEPSEEK_META_TIMEOUT)
            .bearer_auth(self.api_key.as_str().trim())
            .send()
            .await
            .map_err(|e| map_transport_error("DeepSeek", &e))?;
        let status = resp.status();
        if !status.is_success() {
            let err_bytes = read_error_body(resp).await;
            return Err(map_http_status_error(
                "DeepSeek",
                status.as_u16(),
                &err_bytes,
            ));
        }
        let bytes = read_bytes_limited_for("DeepSeek", resp, MAX_DEEPSEEK_RESP_BYTES).await?;
        let parsed: ModelsResp =
            serde_json::from_slice(&bytes).map_err(|e| map_decode_error("DeepSeek", e))?;
        Ok(parsed.data.into_iter().map(|m| m.id).collect())
    }

    /// Queries account balance from the `DeepSeek` `/user/balance` endpoint.
    pub async fn get_balance(&self) -> Result<DeepSeekBalance> {
        self.require_ready()?;
        let url = format!("{}/user/balance", self.base_url);
        let resp = self
            .http
            .trusted
            .get(&url)
            .timeout(DEEPSEEK_META_TIMEOUT)
            .bearer_auth(self.api_key.as_str().trim())
            .send()
            .await
            .map_err(|e| map_transport_error("DeepSeek", &e))?;
        let status = resp.status();
        if !status.is_success() {
            let err_bytes = read_error_body(resp).await;
            return Err(map_http_status_error(
                "DeepSeek",
                status.as_u16(),
                &err_bytes,
            ));
        }
        let bytes = read_bytes_limited_for("DeepSeek", resp, 1024 * 1024).await?;
        serde_json::from_slice(&bytes).map_err(|e| map_decode_error("DeepSeek", e))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use futures_util::StreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    async fn read_http_request(sock: &mut tokio::net::TcpStream) -> Vec<u8> {
        let mut raw = Vec::new();
        let mut buf = [0_u8; 4096];
        let mut content_len = None;
        let mut hdr_end = None;
        loop {
            let n = sock.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if hdr_end.is_none()
                && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let end = pos + 4;
                hdr_end = Some(end);
                let hdrs = String::from_utf8_lossy(&raw[..end]);
                for line in hdrs.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse::<usize>().ok();
                    }
                }
            }
            if let Some(end) = hdr_end {
                let want = end + content_len.unwrap_or(0);
                if raw.len() >= want {
                    break;
                }
            }
        }
        raw
    }

    #[tokio::test]
    async fn sse_stream_ignores_keepalive_reasoning_and_handles_inband_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for idx in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = read_http_request(&mut sock).await;
                let body = if idx == 0 {
                    concat!(
                        ": keep-alive\n\n",
                        "data: {\"model\":\"deepseek-flash\",\"choices\":[{\"delta\":{\"reasoning_content\":\"hmm \"}}]}\n\n",
                        "data: {\"model\":\"deepseek-flash\",\"choices\":[{\"delta\":{\"content\":\"Hello \"}}]}\n\n",
                        "data: {\"model\":\"deepseek-flash\",\"choices\":[{\"delta\":{\"content\":\"world\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":12,\"total_tokens\":17,\"completion_tokens_details\":{\"reasoning_tokens\":9}}}\n\n",
                        "data: [DONE]\n\n"
                    )
                } else {
                    "data: {\"error\":{\"message\":\"rate limit hit\"}}\n\n"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = DeepSeekClient::new(
            "test-ds-key",
            &format!("http://{addr}"),
            HttpClients::new().unwrap(),
        );
        let msgs = vec![Message {
            role: Role::User,
            parts: smallvec::smallvec![Part::text("hi")],
        }];
        let mut st1 = client
            .generate_stream(DeepSeekRequest {
                model: "deepseek-flash",
                variant: None,
                instructions: &[],
                messages: &msgs,
            })
            .await
            .unwrap();
        let mut events = Vec::new();
        while let Some(ev) = st1.next().await {
            events.push(ev.unwrap());
        }
        let text: String = events
            .iter()
            .filter_map(|e| match e {
                ProviderEvent::Delta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hello world");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ProviderEvent::Usage(u) if u.reasoning_tokens == 9))
        );

        let mut st2 = client
            .generate_stream(DeepSeekRequest {
                model: "deepseek-flash",
                variant: None,
                instructions: &[],
                messages: &msgs,
            })
            .await
            .unwrap();
        let mut saw_err = None;
        while let Some(ev) = st2.next().await {
            if let Err(err) = ev {
                saw_err = Some(err);
                break;
            }
        }
        assert!(saw_err.unwrap().user_message().contains("rate limit hit"));
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn pdf_inline_file_uploads_via_files_api_with_purpose_first() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock_upload, _) = listener.accept().await.unwrap();
            let raw_upload = read_http_request(&mut sock_upload).await;
            let upload_str = String::from_utf8_lossy(&raw_upload);
            assert!(upload_str.starts_with("POST /files "));
            let pos_purpose = upload_str.find("name=\"purpose\"").unwrap();
            let pos_file = upload_str.find("name=\"file\"").unwrap();
            assert!(
                pos_purpose < pos_file,
                "purpose field must precede file field"
            );
            assert!(upload_str.contains("rich_layout_recognition"));
            let upload_body = r#"{"id":"file-api-pdf99","object":"file","bytes":9,"created_at":1,"filename":"document.pdf","purpose":"rich_layout_recognition"}"#;
            let upload_resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{upload_body}",
                upload_body.len()
            );
            sock_upload.write_all(upload_resp.as_bytes()).await.unwrap();

            let (mut sock_chat, _) = listener.accept().await.unwrap();
            let raw_chat = read_http_request(&mut sock_chat).await;
            let chat_str = String::from_utf8_lossy(&raw_chat);
            assert!(chat_str.starts_with("POST /chat/completions "));
            assert!(chat_str.contains("\"file_id\":\"file-api-pdf99\""));
            assert!(chat_str.contains("deepseek_web_search"));
            let chat_body = r#"{"model":"deepseek-flash","choices":[{"finish_reason":"stop","message":{"content":"PDF summary"}}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#;
            let chat_resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{chat_body}",
                chat_body.len()
            );
            sock_chat.write_all(chat_resp.as_bytes()).await.unwrap();
        });

        let client = DeepSeekClient::new(
            "test-ds-key",
            &format!("http://{addr}"),
            HttpClients::new().unwrap(),
        );
        let msgs = vec![Message {
            role: Role::User,
            parts: smallvec::smallvec![
                Part::text("summarize"),
                Part::InlineFile {
                    data: Bytes::from_static(b"%PDF-1.7\n"),
                    media_type: "application/pdf".to_string(),
                },
            ],
        }];
        let out = client
            .generate(DeepSeekRequest {
                model: "deepseek-flash",
                variant: None,
                instructions: &[],
                messages: &msgs,
            })
            .await
            .unwrap();
        assert_eq!(out.text, "PDF summary");
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn list_models_and_get_balance_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for idx in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let raw = read_http_request(&mut sock).await;
                let s = String::from_utf8_lossy(&raw);
                let body = if idx == 0 {
                    assert!(s.starts_with("GET /models "));
                    r#"{"object":"list","data":[{"id":"deepseek-flash"},{"id":"deepseek-v4-pro"}]}"#
                } else {
                    assert!(s.starts_with("GET /user/balance "));
                    r#"{"is_available":true,"balance_infos":[{"currency":"CNY","total_balance":"110.00","granted_balance":"10.00","topped_up_balance":"100.00"}]}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = DeepSeekClient::new(
            "test-ds-key",
            &format!("http://{addr}"),
            HttpClients::new().unwrap(),
        );
        let models = client.list_models().await.unwrap();
        assert_eq!(models, vec!["deepseek-flash", "deepseek-v4-pro"]);
        let bal = client.get_balance().await.unwrap();
        assert!(bal.is_available);
        assert_eq!(bal.balance_infos[0].total_balance, "110.00");
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn separates_multi_text_parts_and_handles_null_response_fields() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock1, _) = listener.accept().await.unwrap();
            let raw1 = read_http_request(&mut sock1).await;
            let body1 = String::from_utf8_lossy(&raw1);
            assert!(body1.contains("part one\\n\\npart two"), "{body1}");
            assert!(body1.contains("reply one\\n\\nreply two"), "{body1}");
            let ok_body =
                r#"{"model":null,"choices":[{"finish_reason":"stop","message":{"content":"ok"}}]}"#;
            let resp1 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{ok_body}",
                ok_body.len()
            );
            sock1.write_all(resp1.as_bytes()).await.unwrap();

            let (mut sock2, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut sock2).await;
            let sse_body = concat!(
                "data: {\"model\":null,\"choices\":null}\n\n",
                "data: {\"model\":\"deepseek-flash\",\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            let resp2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{sse_body}",
                sse_body.len()
            );
            sock2.write_all(resp2.as_bytes()).await.unwrap();
        });

        let client = DeepSeekClient::new(
            "test-ds-key",
            &format!("http://{addr}"),
            HttpClients::new().unwrap(),
        );
        let msgs = vec![
            Message {
                role: Role::User,
                parts: smallvec::smallvec![Part::text("part one"), Part::text("part two")],
            },
            Message {
                role: Role::Assistant,
                parts: smallvec::smallvec![Part::text("reply one"), Part::text("reply two")],
            },
            Message {
                role: Role::User,
                parts: smallvec::smallvec![Part::text("follow up")],
            },
        ];
        let out = client
            .generate(DeepSeekRequest {
                model: "deepseek-flash",
                variant: None,
                instructions: &[],
                messages: &msgs,
            })
            .await
            .unwrap();
        assert_eq!(out.text, "ok");
        assert_eq!(out.model_id, "deepseek-flash");

        let mut st = client
            .generate_stream(DeepSeekRequest {
                model: "deepseek-flash",
                variant: None,
                instructions: &[],
                messages: &msgs[..1],
            })
            .await
            .unwrap();
        let mut text = String::new();
        while let Some(item) = st.next().await {
            if let ProviderEvent::Delta(d) = item.unwrap() {
                text.push_str(&d);
            }
        }
        assert_eq!(text, "hi");
        srv.await.unwrap();
    }
}
