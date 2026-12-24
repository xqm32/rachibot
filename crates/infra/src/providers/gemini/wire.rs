//! Wire-format request structs, response decoders, and SSE chunk parser for Google AI Studio (`Gemini`).

use std::borrow::Cow;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use rb_core::types::ImageOptions;
use rb_core::{DomainError, ErrorKind, ImageFile, Result, Usage, json_struct, locale_text};
use serde::{Deserialize, Serialize};

use crate::providers::transport::{MediaBytes, StreamFinishGuard, map_decode_error};
use crate::providers::{GenerateOutput, ProviderEvent};

locale_text!(TEXT (GeminiText) => {
    prompt_blocked: {
        zh: "Gemini 提示被拦截: {reason}",
        en: "Gemini prompt blocked: {reason}",
    },
    response_blocked: {
        zh: "Gemini 响应被内容安全策略拦截: {reason}",
        en: "Gemini response blocked: {reason}",
    },
    stopped_without_text: {
        zh: "Gemini 未生成文本即终止: {reason}",
        en: "Gemini stopped without text: {reason}",
    },
    no_candidates: {
        zh: "Gemini 未返回候选结果",
        en: "Gemini returned no candidates",
    },
    no_text_or_images: {
        zh: "Gemini 返回内容为空",
        en: "Gemini returned empty output",
    },
});

pub(super) fn supports_image_search_grounding(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    if m.starts_with("gemini-2.5") {
        return false;
    }
    m.contains("nano-banana") || m.contains("gemini-3")
}

pub(super) fn parse_thinking_level(variant: &str) -> Option<&'static str> {
    match variant.trim().to_ascii_lowercase().as_str() {
        "minimal" => Some("MINIMAL"),
        "low" => Some("LOW"),
        "medium" => Some("MEDIUM"),
        "high" => Some("HIGH"),
        "xhigh" => Some("XHIGH"),
        _ => None,
    }
}

pub(super) fn build_image_config(opts: Option<&ImageOptions>) -> Option<GeminiImageConfig> {
    let opts = opts?;
    let mut cfg = GeminiImageConfig::default();
    let ar = opts.aspect_ratio.trim();
    if !ar.is_empty() {
        cfg.aspect_ratio = Some(ar.to_string());
    }
    let sz = opts.image_size.trim();
    if !sz.is_empty() {
        let up = sz.to_ascii_uppercase();
        cfg.image_size = Some(match up.as_str() {
            "1K" | "2K" | "4K" | "8K" => up,
            _ => sz.to_string(),
        });
    }
    match opts.background.trim().to_ascii_lowercase().as_str() {
        "transparent" => cfg.background = Some("TRANSPARENT".to_string()),
        "opaque" => cfg.background = Some("OPAQUE".to_string()),
        "auto" => cfg.background = Some("AUTO".to_string()),
        _ => {}
    }
    match opts.task.trim().to_ascii_lowercase().as_str() {
        "upscale" => cfg.task = Some("UPSCALE".to_string()),
        "svg" | "svg_layering" => cfg.task = Some("SVG_LAYERING".to_string()),
        _ => {}
    }
    (!cfg.is_empty()).then_some(cfg)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GeminiGenerateRequest<'a> {
    pub(super) contents: Vec<GeminiContentOut<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) system_instruction: Option<GeminiSystemInstruction<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tools: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) generation_config: Option<GeminiGenerationConfig>,
}

#[derive(Serialize)]
pub(super) struct GeminiSystemInstruction<'a> {
    pub(super) parts: Vec<GeminiPartOut<'a>>,
}

#[derive(Serialize)]
pub(super) struct GeminiContentOut<'a> {
    pub(super) role: &'a str,
    pub(super) parts: Vec<GeminiPartOut<'a>>,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum GeminiPartOut<'a> {
    Text {
        text: &'a str,
    },
    #[serde(rename_all = "camelCase")]
    InlineData {
        inline_data: GeminiInlineDataOut<'a>,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GeminiInlineDataOut<'a> {
    pub(super) mime_type: String,
    pub(super) data: MediaBytes<'a>,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub(super) struct GeminiGenerationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) response_modalities: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) image_config: Option<GeminiImageConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) thinking_config: Option<GeminiThinkingConfig>,
}

impl GeminiGenerationConfig {
    pub(super) const fn is_empty(&self) -> bool {
        self.response_modalities.is_none()
            && self.image_config.is_none()
            && self.thinking_config.is_none()
    }
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub(super) struct GeminiImageConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    aspect_ratio: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    background: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) task: Option<String>,
}

impl GeminiImageConfig {
    const fn is_empty(&self) -> bool {
        self.aspect_ratio.is_none()
            && self.image_size.is_none()
            && self.background.is_none()
            && self.task.is_none()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GeminiThinkingConfig {
    pub(super) thinking_level: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, bound(deserialize = "'de: 'a"))]
pub(super) struct GeminiResponse<'a> {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    candidates: Vec<GeminiCandidate<'a>>,
    prompt_feedback: Option<GeminiPromptFeedback>,
    usage_metadata: Option<GeminiUsageMetadata>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    model_version: String,
    error: Option<GeminiErrorPayload>,
}

json_struct! {
    struct GeminiErrorPayload {
        message: String,
        status: String,
    }
}

json_struct! {
    #[serde(rename_all = "camelCase")]
    struct GeminiPromptFeedback {
        block_reason: String,
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, bound(deserialize = "'de: 'a"))]
struct GeminiCandidate<'a> {
    #[serde(borrow)]
    content: Option<GeminiContentIn<'a>>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    finish_reason: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, bound(deserialize = "'de: 'a"))]
struct GeminiContentIn<'a> {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    parts: Vec<GeminiPartIn<'a>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, bound(deserialize = "'de: 'a"))]
struct GeminiPartIn<'a> {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    thought: bool,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    text: Cow<'a, str>,
    #[serde(borrow)]
    inline_data: Option<GeminiInlineDataIn<'a>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, bound(deserialize = "'de: 'a"))]
struct GeminiInlineDataIn<'a> {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    mime_type: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    data: Cow<'a, str>,
}

json_struct! {
    #[serde(rename_all = "camelCase")]
    #[allow(clippy::struct_field_names, reason = "matches Gemini usageMetadata JSON schema")]
    struct GeminiUsageMetadata {
        prompt_token_count: u64,
        candidates_token_count: u64,
        thoughts_token_count: u64,
        total_token_count: u64,
    }
}

impl GeminiUsageMetadata {
    const fn into_domain(self) -> Usage {
        Usage {
            input_tokens: self.prompt_token_count,
            output_tokens: self.candidates_token_count,
            reasoning_tokens: self.thoughts_token_count,
            total_tokens: self.total_token_count,
            cost: None,
        }
    }
}

fn check_gemini_error(err: Option<&GeminiErrorPayload>) -> Result<()> {
    let Some(err) = err else {
        return Ok(());
    };
    let msg = err.message.trim();
    if msg.is_empty() && err.status.trim().is_empty() {
        return Ok(());
    }
    let detail = if msg.is_empty() {
        err.status.trim().to_string()
    } else if err.status.trim().is_empty() {
        msg.to_string()
    } else {
        format!("{}: {msg}", err.status.trim())
    };
    if matches!(
        err.status.trim(),
        "INVALID_ARGUMENT" | "FAILED_PRECONDITION" | "OUT_OF_RANGE"
    ) {
        Err(DomainError::bad_input(detail))
    } else {
        Err(DomainError::unavailable(detail))
    }
}

pub(super) struct SseChunkState {
    pub(super) model: String,
    pub(super) allow_images: bool,
    pub(super) saw_candidate: bool,
    pub(super) guard: StreamFinishGuard,
    pub(super) last_usage: Option<Usage>,
    pub(super) last_finish_reason: Option<String>,
    pub(super) remaining_image_bytes: usize,
}

impl SseChunkState {
    pub(super) fn new(model: String, allow_images: bool) -> Self {
        Self {
            model,
            allow_images,
            saw_candidate: false,
            guard: StreamFinishGuard::default(),
            last_usage: None,
            last_finish_reason: None,
            remaining_image_bytes: crate::http::DEFAULT_MAX_MEDIA_BYTES,
        }
    }

    pub(super) fn finish(self) -> Result<(String, Option<Usage>)> {
        let saw_candidate = self.saw_candidate;
        let last_finish_reason = self.last_finish_reason;
        let model = self.model;
        let usage = self.last_usage;
        let mut guard = self.guard;
        if last_finish_reason.is_some() {
            guard.record_terminal();
        }
        guard.finish("Gemini", || {
            if let Some(reason) = last_finish_reason.as_deref()
                && reason != "STOP"
            {
                return classify_finish_reason(reason);
            }
            if saw_candidate {
                DomainError::i18n(ErrorKind::Unavailable, |loc| {
                    TEXT.get(loc).no_text_or_images
                })
            } else {
                DomainError::i18n(ErrorKind::Unavailable, |loc| TEXT.get(loc).no_candidates)
            }
        })?;
        Ok((model, usage))
    }
}

impl crate::providers::transport::SseHandler for SseChunkState {
    type Item = ProviderEvent;

    fn parse(&mut self, raw: &str, out: &mut Vec<Self::Item>) -> Result<()> {
        parse_sse_chunk(raw, self, out)
    }

    async fn emit(
        &mut self,
        ev: Self::Item,
        tx: &tokio::sync::mpsc::Sender<Result<ProviderEvent>>,
    ) -> std::ops::ControlFlow<Option<DomainError>> {
        if tx.send(Ok(ev)).await.is_err() {
            std::ops::ControlFlow::Break(None)
        } else {
            std::ops::ControlFlow::Continue(())
        }
    }
}

pub(super) fn parse_full_response(
    req_model: &str,
    resp: GeminiResponse<'_>,
    allow_images: bool,
) -> Result<GenerateOutput> {
    check_gemini_error(resp.error.as_ref())?;
    if let Some(fb) = resp.prompt_feedback.as_ref()
        && !fb.block_reason.is_empty()
    {
        return Err(DomainError::i18n_tpl(
            ErrorKind::InvalidInput,
            |loc| TEXT.get(loc).prompt_blocked,
            &[("reason", &fb.block_reason)],
        ));
    }
    let Some(cand) = resp.candidates.first() else {
        return Err(DomainError::i18n(ErrorKind::Unavailable, |loc| {
            TEXT.get(loc).no_candidates
        }));
    };
    if is_safety_finish_reason(&cand.finish_reason) {
        return Err(classify_finish_reason(&cand.finish_reason));
    }

    let mut text = String::new();
    let mut images = Vec::new();
    let mut remaining_image_bytes = crate::http::DEFAULT_MAX_MEDIA_BYTES;
    if let Some(content) = &cand.content {
        for part in &content.parts {
            if part.thought {
                continue;
            }
            if !part.text.is_empty() {
                text.push_str(&part.text);
            }
            if allow_images
                && let Some(inline) = &part.inline_data
                && !inline.data.is_empty()
                && let Ok(decoded) = STANDARD.decode(inline.data.as_bytes())
                && !decoded.is_empty()
            {
                let ct = crate::http::resolve_mime_type(&inline.mime_type, "image", &decoded);
                if rb_core::media::is_safe_raster_mime(&ct) {
                    if decoded.len() > remaining_image_bytes {
                        return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                            crate::http::HTTP_TEXT.get(loc).media_total_too_large
                        }));
                    }
                    remaining_image_bytes -= decoded.len();
                    images.push(ImageFile {
                        media_type: ct,
                        data: Bytes::from(decoded),
                    });
                }
            }
        }
    }

    if text.trim().is_empty() && images.is_empty() {
        if !cand.finish_reason.is_empty() && cand.finish_reason != "STOP" {
            return Err(classify_finish_reason(&cand.finish_reason));
        }
        return Err(DomainError::i18n(ErrorKind::Unavailable, |loc| {
            TEXT.get(loc).no_text_or_images
        }));
    }

    let usage = resp
        .usage_metadata
        .map_or_default(GeminiUsageMetadata::into_domain);

    let model_id = if resp.model_version.is_empty() {
        req_model.to_string()
    } else {
        resp.model_version
    };

    Ok(GenerateOutput {
        text,
        images,
        usage,
        model_id,
    })
}

pub(super) fn parse_sse_chunk(
    raw_json: &str,
    st: &mut SseChunkState,
    events: &mut Vec<ProviderEvent>,
) -> Result<()> {
    let chunk: GeminiResponse<'_> =
        serde_json::from_str(raw_json).map_err(|e| map_decode_error("Gemini", e))?;
    check_gemini_error(chunk.error.as_ref())?;
    if !chunk.model_version.is_empty() {
        st.model = chunk.model_version;
    }
    if let Some(fb) = chunk.prompt_feedback
        && !fb.block_reason.is_empty()
    {
        return Err(DomainError::i18n_tpl(
            ErrorKind::InvalidInput,
            |loc| TEXT.get(loc).prompt_blocked,
            &[("reason", &fb.block_reason)],
        ));
    }
    if let Some(cand) = chunk.candidates.into_iter().next() {
        st.saw_candidate = true;
        if !cand.finish_reason.is_empty() {
            if is_safety_finish_reason(&cand.finish_reason) {
                st.guard
                    .record_safety_block(classify_finish_reason(&cand.finish_reason));
            }
            st.last_finish_reason = Some(cand.finish_reason);
        }
        if let Some(content) = cand.content {
            for part in content.parts {
                if part.thought {
                    continue;
                }
                if !part.text.is_empty() {
                    st.guard.record_text(&part.text);
                    events.push(ProviderEvent::Delta(part.text.into_owned()));
                }
                if st.allow_images
                    && let Some(inline) = part.inline_data
                    && !inline.data.is_empty()
                    && let Ok(decoded) = STANDARD.decode(inline.data.as_bytes())
                    && !decoded.is_empty()
                {
                    let ct = crate::http::resolve_mime_type(&inline.mime_type, "image", &decoded);
                    if rb_core::media::is_safe_raster_mime(&ct) {
                        if decoded.len() > st.remaining_image_bytes {
                            return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                                crate::http::HTTP_TEXT.get(loc).media_total_too_large
                            }));
                        }
                        st.remaining_image_bytes -= decoded.len();
                        st.guard.record_image();
                        events.push(ProviderEvent::Image(ImageFile {
                            media_type: ct,
                            data: Bytes::from(decoded),
                        }));
                    }
                }
            }
        }
    }

    if let Some(u) = chunk.usage_metadata {
        let next = u.into_domain();
        st.last_usage = Some(match st.last_usage.take() {
            Some(prev) => Usage {
                input_tokens: prev.input_tokens.max(next.input_tokens),
                output_tokens: prev.output_tokens.max(next.output_tokens),
                reasoning_tokens: prev.reasoning_tokens.max(next.reasoning_tokens),
                total_tokens: prev.total_tokens.max(next.total_tokens),
                cost: next.cost.or(prev.cost),
            },
            None => next,
        });
    }
    Ok(())
}

pub(super) fn is_safety_finish_reason(reason: &str) -> bool {
    matches!(
        reason,
        "SAFETY"
            | "PROHIBITED_CONTENT"
            | "BLOCKLIST"
            | "SPII"
            | "IMAGE_SAFETY"
            | "IMAGE_PROHIBITED_CONTENT"
            | "RECITATION"
    )
}

pub(super) fn classify_finish_reason(reason: &str) -> DomainError {
    if is_safety_finish_reason(reason) {
        DomainError::i18n_tpl(
            ErrorKind::InvalidInput,
            |loc| TEXT.get(loc).response_blocked,
            &[("reason", reason)],
        )
    } else {
        DomainError::i18n_tpl(
            ErrorKind::Unavailable,
            |loc| TEXT.get(loc).stopped_without_text,
            &[("reason", reason)],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_sse_and_thinking_config() {
        assert_eq!(parse_thinking_level("xhigh"), Some("XHIGH"));
        assert!(supports_image_search_grounding("gemini-nano-banana-3"));
        assert!(!supports_image_search_grounding("gemini-2.5-flash-image"));

        let mut st = SseChunkState::new("gemini-2.5-pro".to_string(), false);
        let mut evs = Vec::new();
        parse_sse_chunk(
            r#"{"candidates":[{"content":{"parts":[{"thought":true,"text":"hmm"},{"text":"hello!"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2,"totalTokenCount":7},"modelVersion":"gemini-2.5-pro-001"}"#,
            &mut st,
            &mut evs,
        )
        .unwrap();
        assert_eq!(st.model, "gemini-2.5-pro-001");
        assert_eq!(st.last_finish_reason.as_deref(), Some("STOP"));
        assert_eq!(evs.len(), 1);
        assert!(matches!(&evs[0], ProviderEvent::Delta(t) if t == "hello!"));
        assert_eq!(st.last_usage.as_ref().unwrap().total_tokens, 7);
        assert!(st.finish().is_ok());

        let mut err_st = SseChunkState::new("gemini-2.5-pro".to_string(), false);
        let err = parse_sse_chunk(
            r#"{"error":{"code":429,"message":"quota exceeded","status":"RESOURCE_EXHAUSTED"}}"#,
            &mut err_st,
            &mut evs,
        )
        .unwrap_err();
        assert!(err.user_message().contains("quota exceeded"));
    }

    #[test]
    fn mid_stream_and_buffered_safety_blocks_override_partial_text() {
        let mut st = SseChunkState::new("gemini-2.5-flash".to_string(), false);
        let mut evs = Vec::new();
        parse_sse_chunk(
            r#"{"candidates":[{"content":{"parts":[{"text":"partial answer "}]}}]}"#,
            &mut st,
            &mut evs,
        )
        .unwrap();
        parse_sse_chunk(
            r#"{"candidates":[{"finishReason":"SAFETY"}]}"#,
            &mut st,
            &mut evs,
        )
        .unwrap();
        let err = st.finish().unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);

        let full: GeminiResponse<'_> = serde_json::from_str(
            r#"{"candidates":[{"content":{"parts":[{"text":"partial"}]},"finishReason":"RECITATION"}]}"#,
        )
        .unwrap();
        let full_err = parse_full_response("gemini-2.5-flash", full, false).unwrap_err();
        assert_eq!(full_err.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn gemini_response_tolerates_null_fields() {
        let parsed: GeminiResponse<'_> = serde_json::from_str(
            r#"{
                "candidates": [{
                    "content": {
                        "parts": [
                            {"thought": null, "text": null, "inlineData": {"mimeType": null, "data": null}},
                            {"text": "ok"}
                        ]
                    },
                    "finishReason": null
                }],
                "promptFeedback": {"blockReason": null},
                "usageMetadata": {
                    "promptTokenCount": null,
                    "candidatesTokenCount": null,
                    "thoughtsTokenCount": null,
                    "totalTokenCount": null
                },
                "modelVersion": null
            }"#,
        )
        .unwrap();
        let out = parse_full_response("gemini-2.5-flash", parsed, false).unwrap();
        assert_eq!(out.text, "ok");
    }
}
