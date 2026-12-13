//! Wire-format request builders and response decoders for the official `DeepSeek` API.

use std::borrow::Cow;
use std::path::Path;

use bytes::Bytes;
use rb_core::Usage;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use url::Url;

use crate::infra::providers::transport::DataUrlBase64Json;

#[derive(Serialize)]
pub(super) struct ThinkingOut {
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
}

#[derive(Serialize)]
pub(super) struct StreamOptionsOut {
    include_usage: bool,
}

#[derive(Serialize)]
pub(super) struct DeepSeekToolOut {
    #[serde(rename = "type")]
    kind: &'static str,
}

const DEEPSEEK_WEB_TOOLS: [DeepSeekToolOut; 2] = [
    DeepSeekToolOut {
        kind: "deepseek_web_search",
    },
    DeepSeekToolOut {
        kind: "deepseek_read_url",
    },
];

/// `DeepSeek`'s server-side web search and URL reading tools are supported by `deepseek-flash`.
pub(super) fn supports_deepseek_web_tools(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower == "deepseek-flash" || lower.starts_with("deepseek-v4-flash")
}

pub(super) fn parse_thinking_variant(variant: &str) -> Option<(ThinkingOut, Option<&'static str>)> {
    match variant.trim().to_ascii_lowercase().as_str() {
        "none" | "off" | "disabled" | "false" => Some((ThinkingOut { kind: "disabled" }, None)),
        "minimal" | "low" => Some((ThinkingOut { kind: "enabled" }, Some("low"))),
        "medium" | "high" | "xhigh" => Some((ThinkingOut { kind: "enabled" }, Some("high"))),
        "max" | "ultra" => Some((ThinkingOut { kind: "enabled" }, Some("max"))),
        "on" | "enabled" | "true" | "think" => Some((ThinkingOut { kind: "enabled" }, None)),
        _ => None,
    }
}

#[derive(Serialize)]
pub(super) struct DeepSeekChatRequest<'a> {
    model: &'a str,
    messages: Vec<DeepSeekMessageOut<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptionsOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkingOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'static [DeepSeekToolOut]>,
}

pub(super) fn build_chat_request_payload<'a>(
    model: &'a str,
    variant: Option<&str>,
    messages: Vec<DeepSeekMessageOut<'a>>,
    stream: bool,
) -> DeepSeekChatRequest<'a> {
    let (thinking, reasoning_effort) = match variant.and_then(parse_thinking_variant) {
        Some((t, effort)) => (Some(t), effort),
        None => (None, None),
    };
    DeepSeekChatRequest {
        model,
        messages,
        stream: stream.then_some(true),
        stream_options: stream.then_some(StreamOptionsOut {
            include_usage: true,
        }),
        thinking,
        reasoning_effort,
        tools: supports_deepseek_web_tools(model).then_some(&DEEPSEEK_WEB_TOOLS[..]),
    }
}

#[derive(Serialize)]
pub(super) struct DeepSeekMessageOut<'a> {
    pub(super) role: &'static str,
    pub(super) content: DeepSeekContentOut<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum DeepSeekContentOut<'a> {
    Text(Cow<'a, str>),
    Parts(Vec<DeepSeekContentPartOut<'a>>),
}

#[derive(Serialize)]
#[serde(tag = "type")]
pub(super) enum DeepSeekContentPartOut<'a> {
    #[serde(rename = "text")]
    Text { text: &'a str },
    #[serde(rename = "image_url")]
    ImageUrl { image_url: DeepSeekImageUrlOut<'a> },
    #[serde(rename = "file")]
    File { file_id: String },
}

#[derive(Serialize)]
pub(super) struct DeepSeekImageUrlOut<'a> {
    pub(super) url: MediaPayloadOut<'a>,
}

pub(super) enum MediaBytes<'a> {
    Borrowed(&'a [u8]),
    Owned(Bytes),
}

impl MediaBytes<'_> {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Borrowed(b) => b,
            Self::Owned(b) => b.as_ref(),
        }
    }
}

pub(super) enum MediaPayloadOut<'a> {
    Url(&'a str),
    InlineDataUrl {
        media_type: String,
        data: MediaBytes<'a>,
    },
}

impl Serialize for MediaPayloadOut<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Url(u) => serializer.serialize_str(u),
            Self::InlineDataUrl { media_type, data } => DataUrlBase64Json {
                media_type,
                data: data.as_slice(),
            }
            .serialize(serializer),
        }
    }
}

pub(super) fn is_deepseek_image_mime(mime: &str) -> bool {
    matches!(
        mime,
        "image/jpeg" | "image/png" | "image/gif" | "image/webp"
    )
}

pub(super) fn has_image_extension(raw_url: &str) -> bool {
    let path_str = Url::parse(raw_url).map_or_else(
        |_| {
            raw_url
                .split(['?', '#'])
                .next()
                .unwrap_or(raw_url)
                .to_string()
        },
        |u| u.path().to_string(),
    );
    let Some(ext) = Path::new(&path_str).extension().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "png" | "gif" | "webp"
    )
}

pub(super) fn file_upload_purpose(mime: &str) -> &'static str {
    if mime.starts_with("text/")
        || matches!(
            mime,
            "application/json"
                | "application/csv"
                | "application/xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/typescript"
                | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
                | "application/vnd.ms-excel"
                | "application/epub+zip"
                | "application/x-mobipocket-ebook"
        )
    {
        "user_data"
    } else {
        "rich_layout_recognition"
    }
}

pub(super) fn default_filename_for_mime(mime: &str) -> &'static str {
    match mime {
        "application/pdf" => "document.pdf",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => {
            "document.docx"
        }
        "application/msword" => "document.doc",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => {
            "document.pptx"
        }
        "application/vnd.ms-powerpoint" => "document.ppt",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "spreadsheet.xlsx",
        "application/vnd.ms-excel" => "spreadsheet.xls",
        "application/json" => "data.json",
        "text/csv" | "application/csv" => "data.csv",
        "text/markdown" => "document.md",
        "application/epub+zip" => "book.epub",
        "application/x-mobipocket-ebook" => "book.mobi",
        "image/jpeg" => "image.jpg",
        "image/png" => "image.png",
        "image/gif" => "image.gif",
        "image/webp" => "image.webp",
        "image/bmp" => "image.bmp",
        "image/tiff" => "image.tiff",
        m if m.starts_with("text/") => "document.txt",
        _ => "document.bin",
    }
}

pub(super) fn filename_from_url_or_mime(raw_url: &str, mime: &str) -> String {
    if let Ok(parsed) = Url::parse(raw_url)
        && let Some(name) = Path::new(parsed.path())
            .file_name()
            .and_then(|s| s.to_str())
        && !name.is_empty()
        && name != "."
        && name != "/"
        && name.contains('.')
    {
        return name.to_string();
    }
    default_filename_for_mime(mime).to_string()
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct DeepSeekCompletionResponse {
    pub(super) model: String,
    pub(super) choices: Vec<DeepSeekChoice>,
    pub(super) usage: Option<DeepSeekUsage>,
    pub(super) error: Option<Value>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct DeepSeekChoice {
    pub(super) message: DeepSeekAssistantMessage,
    pub(super) finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct DeepSeekAssistantMessage {
    pub(super) content: Option<String>,
    pub(super) refusal: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct DeepSeekStreamChunk {
    pub(super) model: String,
    pub(super) choices: Vec<DeepSeekStreamChoice>,
    pub(super) usage: Option<DeepSeekUsage>,
    pub(super) error: Option<Value>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct DeepSeekStreamChoice {
    pub(super) delta: DeepSeekStreamDelta,
    pub(super) finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct DeepSeekStreamDelta {
    pub(super) content: Option<String>,
    pub(super) refusal: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct DeepSeekUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    completion_tokens_details: Option<DeepSeekCompletionTokensDetails>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DeepSeekCompletionTokensDetails {
    reasoning_tokens: Option<u64>,
}

impl DeepSeekUsage {
    pub(super) fn into_domain(self) -> Usage {
        Usage {
            input_tokens: self.prompt_tokens,
            output_tokens: self.completion_tokens,
            reasoning_tokens: self
                .completion_tokens_details
                .and_then(|d| d.reasoning_tokens)
                .unwrap_or(0),
            total_tokens: self.total_tokens,
            cost: None,
        }
    }
}

/// Account balance entry for a single currency returned by `DeepSeek` `/user/balance`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct DeepSeekBalanceInfo {
    pub currency: String,
    pub total_balance: String,
    pub granted_balance: String,
    pub topped_up_balance: String,
}

/// `DeepSeek` `/user/balance` response payload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct DeepSeekBalance {
    pub is_available: bool,
    pub balance_infos: Vec<DeepSeekBalanceInfo>,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn request_enables_web_tools_on_flash_and_maps_thinking_variants() {
        let msgs = vec![DeepSeekMessageOut {
            role: "user",
            content: DeepSeekContentOut::Text(Cow::Borrowed("hi")),
        }];
        let flash_payload = serde_json::to_value(build_chat_request_payload(
            "deepseek-flash",
            None,
            msgs,
            false,
        ))
        .unwrap();
        assert_eq!(flash_payload["tools"][0]["type"], "deepseek_web_search");
        assert_eq!(flash_payload["tools"][1]["type"], "deepseek_read_url");
        assert!(flash_payload.get("thinking").is_none());
        assert!(flash_payload.get("stream").is_none());
        assert!(flash_payload.get("stream_options").is_none());

        let legacy_flash = serde_json::to_value(build_chat_request_payload(
            "deepseek-v4-flash",
            Some("none"),
            vec![DeepSeekMessageOut {
                role: "user",
                content: DeepSeekContentOut::Text(Cow::Borrowed("hi")),
            }],
            true,
        ))
        .unwrap();
        assert_eq!(legacy_flash["tools"][0]["type"], "deepseek_web_search");
        assert_eq!(legacy_flash["thinking"]["type"], "disabled");
        assert!(legacy_flash.get("reasoning_effort").is_none());
        assert_eq!(legacy_flash["stream"], true);
        assert_eq!(legacy_flash["stream_options"]["include_usage"], true);

        let pro_payload = serde_json::to_value(build_chat_request_payload(
            "deepseek-v4-pro",
            Some("max"),
            vec![DeepSeekMessageOut {
                role: "user",
                content: DeepSeekContentOut::Text(Cow::Borrowed("solve")),
            }],
            false,
        ))
        .unwrap();
        assert!(pro_payload.get("tools").is_none());
        assert_eq!(pro_payload["thinking"]["type"], "enabled");
        assert_eq!(pro_payload["reasoning_effort"], "max");

        let min_mapped = parse_thinking_variant("minimal").unwrap();
        assert_eq!(min_mapped.0.kind, "enabled");
        assert_eq!(min_mapped.1, Some("low"));

        let xhigh_mapped = parse_thinking_variant("xhigh").unwrap();
        assert_eq!(xhigh_mapped.0.kind, "enabled");
        assert_eq!(xhigh_mapped.1, Some("high"));

        let on_mapped = parse_thinking_variant("on").unwrap();
        assert_eq!(on_mapped.0.kind, "enabled");
        assert_eq!(on_mapped.1, None);
    }

    #[test]
    fn multimodal_parts_stream_inline_images_and_file_ids() {
        let png = b"\x89PNG\r\n\x1a\nfake";
        let msg = DeepSeekMessageOut {
            role: "user",
            content: DeepSeekContentOut::Parts(vec![
                DeepSeekContentPartOut::Text { text: "inspect" },
                DeepSeekContentPartOut::ImageUrl {
                    image_url: DeepSeekImageUrlOut {
                        url: MediaPayloadOut::InlineDataUrl {
                            media_type: "image/png".to_string(),
                            data: MediaBytes::Borrowed(png),
                        },
                    },
                },
                DeepSeekContentPartOut::File {
                    file_id: "file-api-123".to_string(),
                },
            ]),
        };
        let payload = serde_json::to_value(msg).unwrap();
        let img_url = payload["content"][1]["image_url"]["url"].as_str().unwrap();
        assert!(img_url.starts_with("data:image/png;base64,"));
        assert_eq!(
            rb_core::media::decode_data_url(img_url, 1024).unwrap().0,
            png
        );
        assert_eq!(payload["content"][2]["type"], "file");
        assert_eq!(payload["content"][2]["file_id"], "file-api-123");
    }

    #[test]
    fn response_and_balance_decoding_ignore_reasoning_content() {
        let raw = r#"{
            "model": "deepseek-flash",
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "role": "assistant",
                    "reasoning_content": "secret chain of thought",
                    "content": "Final answer"
                }
            }],
            "usage": {
                "prompt_tokens": 12,
                "completion_tokens": 30,
                "total_tokens": 42,
                "completion_tokens_details": { "reasoning_tokens": 20 }
            }
        }"#;
        let parsed: DeepSeekCompletionResponse = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed.model, "deepseek-flash");
        assert_eq!(
            parsed.choices[0].message.content.as_deref(),
            Some("Final answer")
        );
        let usage = parsed.usage.unwrap().into_domain();
        assert_eq!(usage.reasoning_tokens, 20);
        assert_eq!(usage.total_tokens, 42);

        let bal_raw = r#"{
            "is_available": true,
            "balance_infos": [{
                "currency": "CNY",
                "total_balance": "110.00",
                "granted_balance": "10.00",
                "topped_up_balance": "100.00"
            }]
        }"#;
        let bal: DeepSeekBalance = serde_json::from_str(bal_raw).unwrap();
        assert!(bal.is_available);
        assert_eq!(bal.balance_infos[0].currency, "CNY");
        assert_eq!(bal.balance_infos[0].total_balance, "110.00");
    }
}
