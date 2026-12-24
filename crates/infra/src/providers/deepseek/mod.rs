//! Thin official `DeepSeek` REST & SSE adapter (`api.deepseek.com`), supporting thinking mode,
//! server-side web tools (`deepseek-flash`), vision inputs, `/files` document upload, `/models`,
//! and `/user/balance`.

mod wire;

use std::borrow::Cow;
use std::ops::ControlFlow;
use std::time::Duration;

use bytes::Bytes;
use rb_core::media::{normalize_mime, strip_data_url_prefix};
use rb_core::{DomainError, ErrorKind, Message, Part, Result, Role, json_struct};
use reqwest::multipart::{Form, Part as MultipartPart};
use tokio::sync::mpsc;

pub use self::wire::{DeepSeekBalance, DeepSeekBalanceInfo};
use self::wire::{
    DeepSeekCompletionResponse, DeepSeekContentOut, DeepSeekContentPartOut, DeepSeekImageUrlOut,
    DeepSeekMessageOut, DeepSeekStreamChunk, MediaBytes, MediaPayloadOut,
    build_chat_request_payload, default_filename_for_mime, file_upload_purpose,
    has_image_extension, is_deepseek_image_mime, resolve_upload_filename,
};
use crate::config::Secret;
use crate::http::{
    DEFAULT_MAX_MEDIA_BYTES, HTTP_TEXT, HttpClients, fetch_media_limited, resolve_mime_type,
    send_bytes,
};
use crate::providers::openai_compat::{
    classify_finish_reason, finalize_completion_text, post_chat_completions, unwrap_first_choice,
    upstream_empty_reply,
};
use crate::providers::transport::{
    CompletionUsage, StreamFinishGuard, drive_sse_stream, encode_json_with_capacity,
    estimate_base64_json_bytes, format_upstream_error_obj, map_decode_error, missing_api_key,
    normalize_transcript,
};
use crate::providers::{GenerateOutput, ProviderEvent, ProviderStream};
use crate::stream::{ChannelStream, STREAM_CHANNEL_CAPACITY};

const DEFAULT_DEEPSEEK_BASE_URL: &str = "https://api.deepseek.com";
const MAX_DEEPSEEK_RESP_BYTES: usize = 32 << 20;
const DEEPSEEK_META_TIMEOUT: Duration = Duration::from_secs(30);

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
        if let Some(reason) = choice.finish_reason.as_deref() {
            if !reason.trim().is_empty() {
                guard.record_terminal();
            }
            if let Some(err) = classify_finish_reason("DeepSeek", reason) {
                guard.record_safety_block(err);
            }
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
        json_struct! {
            struct UploadedFileResp {
                id: String,
            }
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
        let req = self
            .http
            .trusted
            .post(&url)
            .bearer_auth(self.api_key.as_str().trim())
            .multipart(form);
        let bytes = send_bytes("DeepSeek", req, 1024 * 1024).await?;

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
                Part::File(f) => !f.url.is_empty(),
                Part::InlineFile(f) => !f.data.is_empty(),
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
                    Part::File(file) if !file.url.is_empty() => {
                        let url = &file.url;
                        let media_type = &file.media_type;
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
                    Part::InlineFile(file) if !file.data.is_empty() => {
                        let data = &file.data;
                        let media_type = &file.media_type;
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
        let resp = post_chat_completions(
            &self.http,
            &self.base_url,
            self.api_key.as_str(),
            "DeepSeek",
            req_bytes,
        )
        .await?;
        let bytes = crate::http::read_bytes_limited_with_idle(
            "DeepSeek",
            resp,
            MAX_DEEPSEEK_RESP_BYTES,
            Duration::from_secs(180),
        )
        .await?;

        let parsed: DeepSeekCompletionResponse =
            serde_json::from_slice(&bytes).map_err(|e| map_decode_error("DeepSeek", e))?;
        drop(bytes);
        let (msg, model_id, usage) = unwrap_first_choice("DeepSeek", parsed, req.model)?;
        let text = finalize_completion_text(
            "DeepSeek",
            msg.content.unwrap_or_default(),
            msg.refusal,
            false,
        )?;
        Ok(GenerateOutput {
            text,
            images: Vec::new(),
            usage: usage.map_or_default(CompletionUsage::into_domain),
            model_id,
        })
    }

    /// Real-time SSE streaming chat completion (`/chat/completions` with `stream: true`).
    pub async fn generate_stream(&self, req: DeepSeekRequest<'_>) -> Result<ProviderStream> {
        self.require_ready()?;
        let req_bytes = self.serialize_chat_request(&req, true).await?;
        let resp = post_chat_completions(
            &self.http,
            &self.base_url,
            self.api_key.as_str(),
            "DeepSeek",
            req_bytes,
        )
        .await?;

        let fallback_model = req.model.to_string();
        Ok(ChannelStream::spawn_channel(
            STREAM_CHANNEL_CAPACITY,
            move |tx| async move {
                struct DsHandler {
                    last_model: String,
                    guard: StreamFinishGuard,
                }
                impl crate::providers::transport::SseHandler for DsHandler {
                    type Item = DeepSeekStreamChunk;
                    fn parse(&mut self, raw_json: &str, out: &mut Vec<Self::Item>) -> Result<()> {
                        let parsed = serde_json::from_str(raw_json)
                            .map_err(|e| map_decode_error("DeepSeek", e))?;
                        out.push(parsed);
                        Ok(())
                    }
                    async fn emit(
                        &mut self,
                        item: Self::Item,
                        tx: &mpsc::Sender<Result<ProviderEvent>>,
                    ) -> ControlFlow<Option<DomainError>> {
                        emit_deepseek_chunk(item, tx, &mut self.last_model, &mut self.guard).await
                    }
                }
                let mut handler = DsHandler {
                    last_model: fallback_model,
                    guard: StreamFinishGuard::default(),
                };
                let Some(saw_done) = drive_sse_stream("DeepSeek", resp, &tx, &mut handler).await
                else {
                    return;
                };
                if saw_done {
                    handler.guard.record_terminal();
                }
                if let Err(err) = handler
                    .guard
                    .finish("DeepSeek", || upstream_empty_reply("DeepSeek"))
                {
                    let _ = tx.send(Err(err)).await;
                    return;
                }
                let _ = tx
                    .send(Ok(ProviderEvent::ModelId(handler.last_model)))
                    .await;
            },
        ))
    }

    /// Lists available models from the `DeepSeek` `/models` endpoint.
    pub async fn list_models(&self) -> Result<Vec<String>> {
        json_struct! {
            struct ModelRow {
                id: String,
            }
        }
        json_struct! {
            struct ModelsResp {
                data: Vec<ModelRow>,
            }
        }
        self.require_ready()?;
        let url = format!("{}/models", self.base_url);
        let req = self
            .http
            .trusted
            .get(&url)
            .timeout(DEEPSEEK_META_TIMEOUT)
            .bearer_auth(self.api_key.as_str().trim());
        let bytes = send_bytes("DeepSeek", req, MAX_DEEPSEEK_RESP_BYTES).await?;
        let parsed: ModelsResp =
            serde_json::from_slice(&bytes).map_err(|e| map_decode_error("DeepSeek", e))?;
        Ok(parsed.data.into_iter().map(|m| m.id).collect())
    }

    /// Queries account balance from the `DeepSeek` `/user/balance` endpoint.
    pub async fn get_balance(&self) -> Result<DeepSeekBalance> {
        self.require_ready()?;
        let url = format!("{}/user/balance", self.base_url);
        let req = self
            .http
            .trusted
            .get(&url)
            .timeout(DEEPSEEK_META_TIMEOUT)
            .bearer_auth(self.api_key.as_str().trim());
        let bytes = send_bytes("DeepSeek", req, 1024 * 1024).await?;
        serde_json::from_slice(&bytes).map_err(|e| map_decode_error("DeepSeek", e))
    }
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;

    use super::*;
    use crate::test_support::{MockHttpServer, MockResponse, shared_http};

    #[tokio::test]
    async fn sse_stream_ignores_keepalive_reasoning_and_handles_inband_errors() {
        let srv = MockHttpServer::spawn_sequence(vec![
            MockResponse::sse(concat!(
                ": keep-alive\n\n",
                "data: {\"model\":\"deepseek-flash\",\"choices\":[{\"delta\":{\"reasoning_content\":\"hmm \"}}]}\n\n",
                "data: {\"model\":\"deepseek-flash\",\"choices\":[{\"delta\":{\"content\":\"Hello \"}}]}\n\n",
                "data: {\"model\":\"deepseek-flash\",\"choices\":[{\"delta\":{\"content\":\"world\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":12,\"total_tokens\":17,\"completion_tokens_details\":{\"reasoning_tokens\":9}}}\n\n",
                "data: [DONE]\n\n"
            )),
            MockResponse::sse("data: {\"error\":{\"message\":\"rate limit hit\"}}\n\n"),
        ])
        .await
        .unwrap();

        let client = DeepSeekClient::new("test-ds-key", srv.url(), shared_http().unwrap());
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
    }

    #[tokio::test]
    async fn pdf_inline_file_uploads_via_files_api_with_purpose_first() {
        let srv = MockHttpServer::spawn_sequence(vec![
            MockResponse::json(
                r#"{"id":"file-api-pdf99","object":"file","bytes":9,"created_at":1,"filename":"document.pdf","purpose":"rich_layout_recognition"}"#,
            ),
            MockResponse::json(
                r#"{"model":"deepseek-flash","choices":[{"finish_reason":"stop","message":{"content":"PDF summary"}}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#,
            ),
        ])
        .await
        .unwrap();

        let client = DeepSeekClient::new("test-ds-key", srv.url(), shared_http().unwrap());
        let msgs = vec![Message {
            role: Role::User,
            parts: smallvec::smallvec![
                Part::text("summarize"),
                Part::inline_file(Bytes::from_static(b"%PDF-1.7\n"), "application/pdf"),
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

        let reqs = srv.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].method(), "POST");
        assert_eq!(reqs[0].path(), "/files");
        let pos_purpose = reqs[0].body.find("name=\"purpose\"").unwrap();
        let pos_file = reqs[0].body.find("name=\"file\"").unwrap();
        assert!(
            pos_purpose < pos_file,
            "purpose field must precede file field"
        );
        assert!(reqs[0].body.contains("rich_layout_recognition"));
        assert_eq!(reqs[1].method(), "POST");
        assert_eq!(reqs[1].path(), "/chat/completions");
        assert!(reqs[1].body.contains("\"file_id\":\"file-api-pdf99\""));
        assert!(reqs[1].body.contains("deepseek_web_search"));
    }

    #[tokio::test]
    async fn list_models_and_get_balance_roundtrip() {
        let srv = MockHttpServer::spawn_sequence(vec![
            MockResponse::json(
                r#"{"object":"list","data":[{"id":"deepseek-flash"},{"id":"deepseek-v4-pro"}]}"#,
            ),
            MockResponse::json(
                r#"{"is_available":true,"balance_infos":[{"currency":"CNY","total_balance":"110.00","granted_balance":"10.00","topped_up_balance":"100.00"}]}"#,
            ),
        ])
        .await
        .unwrap();

        let client = DeepSeekClient::new("test-ds-key", srv.url(), shared_http().unwrap());
        let models = client.list_models().await.unwrap();
        assert_eq!(models, vec!["deepseek-flash", "deepseek-v4-pro"]);
        let bal = client.get_balance().await.unwrap();
        assert!(bal.is_available);
        assert_eq!(bal.balance_infos[0].total_balance, "110.00");

        let reqs = srv.requests();
        assert_eq!(reqs[0].path(), "/models");
        assert_eq!(reqs[1].path(), "/user/balance");
    }

    #[tokio::test]
    async fn separates_multi_text_parts_and_handles_null_response_fields() {
        let srv = MockHttpServer::spawn_sequence(vec![
            MockResponse::json(
                r#"{"model":null,"choices":[{"finish_reason":"stop","message":{"content":"ok"}}]}"#,
            ),
            MockResponse::sse(concat!(
                "data: {\"model\":null,\"choices\":null}\n\n",
                "data: {\"model\":\"deepseek-flash\",\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )),
        ])
        .await
        .unwrap();

        let client = DeepSeekClient::new("test-ds-key", srv.url(), shared_http().unwrap());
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

        let reqs = srv.requests();
        assert!(reqs[0].body.contains("part one\\n\\npart two"));
        assert!(reqs[0].body.contains("reply one\\n\\nreply two"));
    }
}
