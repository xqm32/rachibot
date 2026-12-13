//! Wire-format request structs, response decoders, and SSE chunk parser for Google AI Studio (`Gemini`).

use std::borrow::Cow;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use rb_core::i18n::LocaleTable;
use rb_core::types::ImageOptions;
use rb_core::{DomainError, ErrorKind, ImageFile, Result, Usage};
use serde::{Deserialize, Serialize, Serializer};

use crate::infra::providers::transport::{Base64Json, map_decode_error};
use crate::infra::providers::{GenerateOutput, ProviderEvent};

struct GeminiText {
    prompt_blocked: &'static str,
    response_blocked: &'static str,
    stopped_without_text: &'static str,
    no_candidates: &'static str,
    no_text_or_images: &'static str,
}

static TEXT: LocaleTable<GeminiText> = LocaleTable {
    zh: &GeminiText {
        prompt_blocked: "Gemini 提示被拦截: {reason}",
        response_blocked: "Gemini 响应被内容安全策略拦截: {reason}",
        stopped_without_text: "Gemini 未生成文本即终止: {reason}",
        no_candidates: "Gemini 未返回候选结果",
        no_text_or_images: "Gemini 返回内容为空",
    },
    en: &GeminiText {
        prompt_blocked: "Gemini prompt blocked: {reason}",
        response_blocked: "Gemini response blocked: {reason}",
        stopped_without_text: "Gemini stopped without text: {reason}",
        no_candidates: "Gemini returned no candidates",
        no_text_or_images: "Gemini returned empty output",
    },
};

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

pub(super) enum GeminiBytes<'a> {
    Borrowed(&'a [u8]),
    Owned(Bytes),
}

impl Serialize for GeminiBytes<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let raw = match self {
            Self::Borrowed(bytes) => *bytes,
            Self::Owned(bytes) => bytes.as_ref(),
        };
        Base64Json(raw).serialize(serializer)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GeminiInlineDataOut<'a> {
    pub(super) mime_type: String,
    pub(super) data: GeminiBytes<'a>,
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
#[serde(rename_all = "camelCase", default)]
pub(super) struct GeminiResponse<'a> {
    #[serde(borrow)]
    candidates: Vec<GeminiCandidate<'a>>,
    prompt_feedback: Option<GeminiPromptFeedback>,
    usage_metadata: Option<GeminiUsageMetadata>,
    model_version: String,
    error: Option<GeminiErrorPayload>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GeminiErrorPayload {
    message: String,
    status: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct GeminiPromptFeedback {
    block_reason: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct GeminiCandidate<'a> {
    #[serde(borrow)]
    content: Option<GeminiContentIn<'a>>,
    finish_reason: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct GeminiContentIn<'a> {
    #[serde(borrow)]
    parts: Vec<GeminiPartIn<'a>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct GeminiPartIn<'a> {
    thought: bool,
    #[serde(borrow)]
    text: Cow<'a, str>,
    #[serde(borrow)]
    inline_data: Option<GeminiInlineDataIn<'a>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct GeminiInlineDataIn<'a> {
    mime_type: String,
    #[serde(borrow)]
    data: Cow<'a, str>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
#[allow(clippy::struct_field_names)]
struct GeminiUsageMetadata {
    prompt_token_count: u64,
    candidates_token_count: u64,
    thoughts_token_count: u64,
    total_token_count: u64,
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
    pub(super) saw_candidate: bool,
    pub(super) saw_output: bool,
    pub(super) last_usage: Option<Usage>,
    pub(super) last_finish_reason: Option<String>,
    pub(super) is_image_model: bool,
}

impl SseChunkState {
    pub(super) fn new(model: String, is_image_model: bool) -> Self {
        Self {
            model,
            saw_candidate: false,
            saw_output: false,
            last_usage: None,
            last_finish_reason: None,
            is_image_model,
        }
    }
}

pub(super) fn parse_full_response(
    req_model: &str,
    resp: GeminiResponse<'_>,
) -> Result<GenerateOutput> {
    check_gemini_error(resp.error.as_ref())?;
    if resp.candidates.is_empty() {
        if let Some(fb) = resp.prompt_feedback
            && !fb.block_reason.is_empty()
        {
            return Err(DomainError::i18n_tpl(
                ErrorKind::InvalidInput,
                |loc| TEXT.get(loc).prompt_blocked,
                &[("reason", &fb.block_reason)],
            ));
        }
        return Err(DomainError::i18n(ErrorKind::Unavailable, |loc| {
            TEXT.get(loc).no_candidates
        }));
    }

    let is_image_model = rb_core::types::is_gemini_image_model(req_model);
    let cand = &resp.candidates[0];
    let mut text = String::new();
    let mut images = Vec::new();
    if let Some(content) = &cand.content {
        for part in &content.parts {
            if part.thought {
                continue;
            }
            if !part.text.is_empty() {
                text.push_str(&part.text);
            }
        }
        if is_image_model || text.trim().is_empty() {
            for part in &content.parts {
                if part.thought {
                    continue;
                }
                if let Some(inline) = &part.inline_data
                    && !inline.data.is_empty()
                {
                    let ct = rb_core::media::normalize_mime(&inline.mime_type);
                    if ct.starts_with("image/")
                        && let Ok(decoded) = STANDARD.decode(inline.data.as_bytes())
                    {
                        images.push(ImageFile {
                            media_type: ct,
                            data: Bytes::from(decoded),
                        });
                    }
                }
            }
        }
    }

    if text.is_empty() && images.is_empty() {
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
) -> Result<Vec<ProviderEvent>> {
    let chunk: GeminiResponse<'_> =
        serde_json::from_str(raw_json).map_err(|e| map_decode_error("Gemini", e))?;
    check_gemini_error(chunk.error.as_ref())?;
    if !chunk.model_version.is_empty() {
        st.model = chunk.model_version;
    }
    let mut events = Vec::new();
    if let Some(cand) = chunk.candidates.into_iter().next() {
        st.saw_candidate = true;
        if !cand.finish_reason.is_empty() {
            st.last_finish_reason = Some(cand.finish_reason);
        }
        if let Some(content) = cand.content {
            for part in content.parts {
                if part.thought {
                    continue;
                }
                if !part.text.is_empty() {
                    st.saw_output = true;
                    events.push(ProviderEvent::Delta(part.text.into_owned()));
                }
                if st.is_image_model
                    && let Some(inline) = part.inline_data
                    && !inline.data.is_empty()
                {
                    let ct = rb_core::media::normalize_mime(&inline.mime_type);
                    if ct.starts_with("image/")
                        && let Ok(decoded) = STANDARD.decode(inline.data.as_bytes())
                    {
                        st.saw_output = true;
                        events.push(ProviderEvent::Image(ImageFile {
                            media_type: ct,
                            data: Bytes::from(decoded),
                        }));
                    }
                }
            }
        }
    } else if !st.saw_candidate
        && let Some(fb) = chunk.prompt_feedback
        && !fb.block_reason.is_empty()
    {
        return Err(DomainError::i18n_tpl(
            ErrorKind::InvalidInput,
            |loc| TEXT.get(loc).prompt_blocked,
            &[("reason", &fb.block_reason)],
        ));
    }

    if let Some(u) = chunk.usage_metadata {
        st.last_usage = Some(u.into_domain());
    }
    Ok(events)
}

pub(super) fn classify_finish_reason(reason: &str) -> DomainError {
    match reason {
        "SAFETY"
        | "PROHIBITED_CONTENT"
        | "BLOCKLIST"
        | "SPII"
        | "IMAGE_SAFETY"
        | "IMAGE_PROHIBITED_CONTENT"
        | "RECITATION" => DomainError::i18n_tpl(
            ErrorKind::InvalidInput,
            |loc| TEXT.get(loc).response_blocked,
            &[("reason", reason)],
        ),
        _ => DomainError::i18n_tpl(
            ErrorKind::Unavailable,
            |loc| TEXT.get(loc).stopped_without_text,
            &[("reason", reason)],
        ),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parse_sse_and_thinking_config() {
        assert_eq!(parse_thinking_level("xhigh"), Some("XHIGH"));
        assert!(supports_image_search_grounding("gemini-nano-banana-3"));
        assert!(!supports_image_search_grounding("gemini-2.5-flash-image"));

        let mut st = SseChunkState::new("gemini-2.5-pro".to_string(), false);
        let evs = parse_sse_chunk(
            r#"{"candidates":[{"content":{"parts":[{"thought":true,"text":"hmm"},{"text":"hello!"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2,"totalTokenCount":7},"modelVersion":"gemini-2.5-pro-001"}"#,
            &mut st,
        )
        .unwrap();
        assert_eq!(st.model, "gemini-2.5-pro-001");
        assert!(st.saw_output);
        assert_eq!(st.last_finish_reason.as_deref(), Some("STOP"));
        assert_eq!(evs.len(), 1);
        assert!(matches!(&evs[0], ProviderEvent::Delta(t) if t == "hello!"));
        assert_eq!(st.last_usage.as_ref().unwrap().total_tokens, 7);

        let err = parse_sse_chunk(
            r#"{"error":{"code":429,"message":"quota exceeded","status":"RESOURCE_EXHAUSTED"}}"#,
            &mut st,
        )
        .unwrap_err();
        assert!(err.user_message().contains("quota exceeded"));
    }
}
