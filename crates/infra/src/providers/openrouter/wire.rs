//! Wire-format request builders and response decoders for `OpenRouter` Chat Completions.

use std::borrow::Cow;

use rb_core::media::{decode_data_url, normalize_mime, strip_data_url_prefix};
use rb_core::{DomainError, ErrorKind, Message, Part, Result, Role};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::OpenRouterRequest;
use crate::http::{DEFAULT_MAX_MEDIA_BYTES, HTTP_TEXT, resolve_mime_type};
use crate::providers::transport::{
    CompletionUsage, MediaBytes, MediaPayloadOut, StreamOptionsOut, estimate_base64_json_bytes,
    resolve_upload_filename,
};

#[derive(Serialize)]
pub(super) struct ChatRequestPayload<'a> {
    model: &'a str,
    messages: Vec<ChatMessageOut<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptionsOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<ProviderOnlyOut<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<[OpenRouterToolOut; 3]>,
}

#[derive(Serialize)]
struct ProviderOnlyOut<'a> {
    only: [&'a str; 1],
}

#[derive(Serialize)]
struct ReasoningOut {
    effort: &'static str,
}

#[derive(Serialize)]
struct OpenRouterToolOut {
    #[serde(rename = "type")]
    kind: &'static str,
}

const AGENT_TOOLS: [OpenRouterToolOut; 3] = [
    OpenRouterToolOut {
        kind: "openrouter:web_search",
    },
    OpenRouterToolOut {
        kind: "openrouter:web_fetch",
    },
    OpenRouterToolOut {
        kind: "openrouter:datetime",
    },
];

#[derive(Serialize)]
struct ChatMessageOut<'a> {
    role: &'a str,
    content: ChatMessageContentOut<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ChatMessageContentOut<'a> {
    Text(Cow<'a, str>),
    Parts(Vec<ChatContentPartOut<'a>>),
}

#[derive(Serialize)]
#[serde(tag = "type")]
enum ChatContentPartOut<'a> {
    #[serde(rename = "text")]
    Text { text: &'a str },
    #[serde(rename = "image_url")]
    ImageUrl { image_url: ImageUrlOut<'a> },
    #[serde(rename = "file")]
    File { file: FileDataOut<'a> },
}

#[derive(Serialize)]
struct ImageUrlOut<'a> {
    url: MediaPayloadOut<'a>,
}

#[derive(Serialize)]
struct FileDataOut<'a> {
    file_data: MediaPayloadOut<'a>,
    filename: Cow<'a, str>,
}

pub(super) fn build_chat_request<'a>(
    req: &'a OpenRouterRequest<'a>,
    stream: bool,
) -> Result<(ChatRequestPayload<'a>, usize)> {
    let mut messages = Vec::with_capacity(1 + req.messages.len());
    let mut text_est = 0usize;
    let mut media_est = 0usize;
    let mut remaining_media = DEFAULT_MAX_MEDIA_BYTES;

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
            messages.push(ChatMessageOut {
                role: "system",
                content: ChatMessageContentOut::Text(Cow::Borrowed(single)),
            });
        }
        many => {
            let joined = many.join("\n\n");
            text_est = text_est.saturating_add(joined.len());
            messages.push(ChatMessageOut {
                role: "system",
                content: ChatMessageContentOut::Text(Cow::Owned(joined)),
            });
        }
    }
    for m in req.messages {
        if let Some(msg) = to_chat_message(m, &mut remaining_media, &mut text_est, &mut media_est)?
        {
            messages.push(msg);
        }
    }

    let extra_cap = text_est.saturating_add(estimate_base64_json_bytes(media_est));
    Ok((
        ChatRequestPayload {
            model: req.model,
            messages,
            stream: stream.then_some(true),
            stream_options: stream.then_some(StreamOptionsOut {
                include_usage: true,
            }),
            provider: req
                .provider
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|p| ProviderOnlyOut { only: [p] }),
            reasoning: req
                .variant
                .and_then(parse_reasoning_effort)
                .map(|effort| ReasoningOut { effort }),
            tools: req.agent_mode.then_some(AGENT_TOOLS),
        },
        extra_cap,
    ))
}

fn parse_reasoning_effort(variant: &str) -> Option<&'static str> {
    match variant.trim().to_ascii_lowercase().as_str() {
        "minimal" => Some("minimal"),
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "none" => Some("none"),
        _ => None,
    }
}

fn combine_text_parts(parts: &[Part]) -> Cow<'_, str> {
    if let [Part::Text(single)] = parts {
        return Cow::Borrowed(single.as_ref());
    }
    let mut combined = String::new();
    for p in parts {
        if let Part::Text(t) = p
            && !t.is_empty()
        {
            if !combined.is_empty() {
                combined.push_str("\n\n");
            }
            combined.push_str(t);
        }
    }
    Cow::Owned(combined)
}

fn inspect_data_url_header(
    after_data_prefix: &str,
    full_url: &str,
    max_decoded: usize,
) -> Result<(String, usize, Vec<u8>)> {
    let Some((meta, payload)) = after_data_prefix.split_once(',') else {
        return Err(DomainError::bad_input("invalid data url: missing comma"));
    };
    let mut declared_mime = String::new();
    let mut is_base64 = false;
    for (idx, seg) in meta.split(';').enumerate() {
        let seg = seg.trim();
        if idx == 0 && seg.contains('/') {
            declared_mime = seg.to_string();
        } else if seg.eq_ignore_ascii_case("base64") {
            is_base64 = true;
        }
    }
    if !is_base64 {
        let (decoded, mime) = decode_data_url(full_url, max_decoded).map_err(|e| {
            if e.user_message().contains("exceeds") {
                DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                    HTTP_TEXT.get(loc).media_total_too_large
                })
            } else {
                e
            }
        })?;
        return Ok((mime, decoded.len(), decoded));
    }

    let mut non_ws = 0usize;
    let mut pad = 0usize;
    let mut prefix_b64 = Vec::with_capacity(768);
    for &b in payload.as_bytes() {
        if matches!(b, b'\r' | b'\n' | b' ' | b'\t') {
            continue;
        }
        non_ws += 1;
        if b == b'=' {
            pad += 1;
        } else {
            pad = 0;
        }
        if prefix_b64.len() < 768 {
            prefix_b64.push(b);
        }
    }
    let decoded_len = (non_ws / 4)
        .saturating_mul(3)
        .saturating_add(match non_ws % 4 {
            2 => 1,
            3 => 2,
            _ => 0,
        })
        .saturating_sub(pad.min(2));
    if decoded_len > max_decoded {
        return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
            HTTP_TEXT.get(loc).media_total_too_large
        }));
    }
    // Truncate prefix to a 4-byte quantum so standard/url-safe base64 decodes cleanly for MIME sniffing.
    let aligned_len = (prefix_b64.len() / 4) * 4;
    let sample = prefix_b64.get(..aligned_len).unwrap_or(&[]);
    let magic = if sample.is_empty() {
        Vec::new()
    } else {
        use base64::Engine as _;
        let is_url_safe = sample.iter().any(|&b| b == b'-' || b == b'_');
        let res = if is_url_safe {
            base64::engine::general_purpose::URL_SAFE
                .decode(sample)
                .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(sample))
        } else {
            base64::engine::general_purpose::STANDARD
                .decode(sample)
                .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(sample))
        };
        res.unwrap_or_default()
    };
    Ok((declared_mime, decoded_len, magic))
}

fn to_chat_message<'a>(
    m: &'a Message,
    remaining_media: &mut usize,
    text_est: &mut usize,
    media_est: &mut usize,
) -> Result<Option<ChatMessageOut<'a>>> {
    if m.role == Role::Assistant {
        let text = combine_text_parts(&m.parts);
        if text.is_empty() {
            return Ok(None);
        }
        *text_est = text_est.saturating_add(text.len());
        return Ok(Some(ChatMessageOut {
            role: "assistant",
            content: ChatMessageContentOut::Text(text),
        }));
    }

    let has_media = m.parts.iter().any(|p| match p {
        Part::File(f) => !f.url.is_empty(),
        Part::InlineFile(f) => !f.data.is_empty(),
        Part::Text(_) => false,
    });
    if !has_media {
        let text = combine_text_parts(&m.parts);
        if text.is_empty() {
            return Ok(None);
        }
        *text_est = text_est.saturating_add(text.len());
        return Ok(Some(ChatMessageOut {
            role: m.role.as_str(),
            content: ChatMessageContentOut::Text(text),
        }));
    }

    let mut items = Vec::with_capacity(m.parts.len());
    for part in &m.parts {
        match part {
            Part::Text(t) if !t.is_empty() => {
                *text_est = text_est.saturating_add(t.len());
                items.push(ChatContentPartOut::Text { text: t.as_ref() });
            }
            Part::File(file) if !file.url.is_empty() => {
                let url = &file.url;
                let media_type = &file.media_type;
                let effective_mime = if let Some(rest) = strip_data_url_prefix(url) {
                    if *remaining_media == 0 {
                        return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                            HTTP_TEXT.get(loc).media_total_too_large
                        }));
                    }
                    let (declared_mime, decoded_len, magic_prefix) =
                        inspect_data_url_header(rest, url, *remaining_media)?;
                    *remaining_media = remaining_media.saturating_sub(decoded_len);
                    resolve_mime_type(&declared_mime, media_type, &magic_prefix)
                } else {
                    normalize_mime(media_type)
                };
                *text_est = text_est.saturating_add(url.len());
                if effective_mime == "application/pdf" {
                    let fname = resolve_upload_filename(url, "application/pdf");
                    items.push(ChatContentPartOut::File {
                        file: FileDataOut {
                            file_data: MediaPayloadOut::Url(Cow::Borrowed(url.as_str())),
                            filename: Cow::Owned(fname),
                        },
                    });
                } else {
                    items.push(ChatContentPartOut::ImageUrl {
                        image_url: ImageUrlOut {
                            url: MediaPayloadOut::Url(Cow::Borrowed(url.as_str())),
                        },
                    });
                }
            }
            Part::InlineFile(file) if !file.data.is_empty() => {
                let data = &file.data;
                let media_type = &file.media_type;
                let mt = resolve_mime_type("", media_type, data);
                if mt == "application/pdf" {
                    if data.len() > *remaining_media {
                        return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                            HTTP_TEXT.get(loc).media_total_too_large
                        }));
                    }
                    *remaining_media -= data.len();
                    *media_est = media_est.saturating_add(data.len());
                    let payload = MediaPayloadOut::InlineDataUrl {
                        media_type: mt,
                        data: MediaBytes::Borrowed(data.as_ref()),
                    };
                    items.push(ChatContentPartOut::File {
                        file: FileDataOut {
                            file_data: payload,
                            filename: Cow::Borrowed("document.pdf"),
                        },
                    });
                } else if rb_core::media::is_safe_raster_mime(&mt) {
                    if data.len() > *remaining_media {
                        return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                            HTTP_TEXT.get(loc).media_total_too_large
                        }));
                    }
                    *remaining_media -= data.len();
                    *media_est = media_est.saturating_add(data.len());
                    let payload = MediaPayloadOut::InlineDataUrl {
                        media_type: mt,
                        data: MediaBytes::Borrowed(data.as_ref()),
                    };
                    items.push(ChatContentPartOut::ImageUrl {
                        image_url: ImageUrlOut { url: payload },
                    });
                } else if mt.starts_with("text/") || mt == "application/json" {
                    let text = std::str::from_utf8(data.as_ref()).map_err(|_| {
                        DomainError::bad_input(format!(
                            "inline attachment with MIME type {mt} is not valid UTF-8"
                        ))
                    })?;
                    if !text.is_empty() {
                        *text_est = text_est.saturating_add(text.len());
                        items.push(ChatContentPartOut::Text { text });
                    }
                } else {
                    return Err(DomainError::bad_input(format!(
                        "unsupported inline attachment MIME type: {mt}"
                    )));
                }
            }
            _ => {}
        }
    }
    if items.is_empty() {
        return Ok(None);
    }
    Ok(Some(ChatMessageOut {
        role: m.role.as_str(),
        content: ChatMessageContentOut::Parts(items),
    }))
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatCompletionResponse<'a> {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) model: String,
    #[serde(borrow, deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) choices: Vec<ChatChoice<'a>>,
    pub(super) usage: Option<CompletionUsage>,
    pub(super) error: Option<Value>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatChoice<'a> {
    #[serde(borrow, deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) message: ChatAssistantMessage<'a>,
    pub(super) finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatAssistantMessage<'a> {
    pub(super) content: Option<Value>,
    pub(super) refusal: Option<String>,
    #[serde(borrow, deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) images: Vec<ChatImageItem<'a>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatImageItem<'a> {
    #[serde(borrow, deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) image_url: ChatImageUrl<'a>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatImageUrl<'a> {
    #[serde(borrow, deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) url: Cow<'a, str>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatStreamChunk<'a> {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) model: String,
    #[serde(borrow, deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) choices: Vec<ChatStreamChoice<'a>>,
    pub(super) usage: Option<CompletionUsage>,
    pub(super) error: Option<Value>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatStreamChoice<'a> {
    #[serde(borrow, deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) delta: ChatStreamDelta<'a>,
    pub(super) finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatStreamDelta<'a> {
    pub(super) content: Option<String>,
    pub(super) refusal: Option<String>,
    #[serde(borrow, deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) images: Vec<ChatImageItem<'a>>,
}

pub(super) fn extract_assistant_text(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    if let Some(arr) = val.as_array() {
        let mut out = String::new();
        for item in arr {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                out.push_str(text);
            }
        }
        return out;
    }
    String::new()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn chat_request_payload_with_agent_and_provider() {
        let inst = vec!["be concise".to_string()];
        let msgs = vec![Message {
            role: Role::User,
            parts: smallvec::smallvec![
                Part::text("hello"),
                Part::file(
                    "https://arxiv.org/pdf/2401.00001.pdf".to_string(),
                    "application/pdf".to_string()
                ),
            ],
        }];
        let req = OpenRouterRequest {
            model: "anthropic/claude-sonnet-4",
            provider: Some("anthropic"),
            variant: Some("high"),
            agent_mode: true,
            instructions: &inst,
            messages: &msgs,
        };
        let (built, _) = build_chat_request(&req, true).unwrap();
        let payload = serde_json::to_value(built).unwrap();
        assert_eq!(payload["stream"], true);
        assert_eq!(payload["provider"]["only"][0], "anthropic");
        assert_eq!(payload["reasoning"]["effort"], "high");
        assert_eq!(payload["tools"][0]["type"], "openrouter:web_search");
        assert_eq!(
            payload["messages"][1]["content"][1]["file"]["filename"],
            "2401.00001.pdf"
        );
    }

    #[test]
    fn inline_file_serializes_streaming_data_urls_and_enforces_budget() {
        let inst: Vec<String> = Vec::new();
        let pdf_bytes = b"%PDF-1.7\n";
        let png_bytes = b"\x89PNG\r\n\x1a\nfake";
        let msgs = vec![
            Message {
                role: Role::User,
                parts: smallvec::smallvec![Part::text("plain text")],
            },
            Message {
                role: Role::User,
                parts: smallvec::smallvec![
                    Part::inline_file(
                        bytes::Bytes::from_static(pdf_bytes),
                        "application/pdf".to_string()
                    ),
                    Part::inline_file(bytes::Bytes::from_static(png_bytes), String::new()),
                ],
            },
        ];
        let req = OpenRouterRequest {
            model: "google/gemini-2.5-pro",
            provider: None,
            variant: None,
            agent_mode: false,
            instructions: &inst,
            messages: &msgs,
        };
        let (built, _) = build_chat_request(&req, false).unwrap();
        let payload = serde_json::to_value(built).unwrap();
        assert_eq!(payload["messages"][0]["content"], "plain text");
        let file_url = payload["messages"][1]["content"][0]["file"]["file_data"]
            .as_str()
            .unwrap();
        let img_url = payload["messages"][1]["content"][1]["image_url"]["url"]
            .as_str()
            .unwrap();
        assert!(file_url.starts_with("data:application/pdf;base64,"));
        assert!(img_url.starts_with("data:image/png;base64,"));
        assert_eq!(
            rb_core::media::decode_data_url(file_url, 1024).unwrap().0,
            pdf_bytes
        );
        assert_eq!(
            rb_core::media::decode_data_url(img_url, 1024).unwrap().0,
            png_bytes
        );

        let oversized_data_url = format!("data:image/png;base64,{}", "AAAA".repeat(9_000_000));
        let bad_msgs = vec![Message {
            role: Role::User,
            parts: smallvec::smallvec![Part::file(oversized_data_url, "image/png".to_string())],
        }];
        let bad_req = OpenRouterRequest {
            model: "google/gemini-2.5-pro",
            provider: None,
            variant: None,
            agent_mode: false,
            instructions: &inst,
            messages: &bad_msgs,
        };
        assert!(build_chat_request(&bad_req, false).is_err());

        let edge_msgs = vec![Message {
            role: Role::User,
            parts: smallvec::smallvec![
                Part::file("data:application/pdf;base64,JVBERi0x", "application/pdf"),
                Part::inline_file(
                    bytes::Bytes::from_static(pdf_bytes),
                    "application/octet-stream".to_string()
                ),
            ],
        }];
        let edge_req = OpenRouterRequest {
            model: "google/gemini-2.5-pro",
            provider: None,
            variant: None,
            agent_mode: false,
            instructions: &inst,
            messages: &edge_msgs,
        };
        let (edge_built, _) = build_chat_request(&edge_req, false).unwrap();
        let edge_json = serde_json::to_value(edge_built).unwrap();
        assert_eq!(edge_json["messages"][0]["content"][0]["type"], "file");
        assert_eq!(
            edge_json["messages"][0]["content"][0]["file"]["filename"],
            "document.pdf"
        );
        assert_eq!(edge_json["messages"][0]["content"][1]["type"], "file");
        assert!(
            edge_json["messages"][0]["content"][1]["file"]["file_data"]
                .as_str()
                .unwrap()
                .starts_with("data:application/pdf;base64,")
        );

        let multi_and_empty_msgs = vec![
            Message {
                role: Role::User,
                parts: smallvec::smallvec![Part::text("[quote]"), Part::text("explain"),],
            },
            Message {
                role: Role::Assistant,
                parts: smallvec::smallvec![Part::file(
                    "https://example.com/img.png".to_string(),
                    "image/png".to_string()
                )],
            },
            Message {
                role: Role::User,
                parts: smallvec::smallvec![Part::file(
                    "data:application/pdf;base64,JVBERi0xLjcK",
                    ""
                )],
            },
        ];
        let edge_req2 = OpenRouterRequest {
            model: "google/gemini-2.5-pro",
            provider: None,
            variant: None,
            agent_mode: false,
            instructions: &inst,
            messages: &multi_and_empty_msgs,
        };
        let (built2, _) = build_chat_request(&edge_req2, false).unwrap();
        let json2 = serde_json::to_value(built2).unwrap();
        assert_eq!(json2["messages"][0]["content"], "[quote]\n\nexplain");
        // Empty media-only assistant turn omitted; second user turn becomes messages[1]
        assert_eq!(json2["messages"].as_array().unwrap().len(), 2);
        assert_eq!(json2["messages"][1]["content"][0]["type"], "file");
        assert_eq!(
            json2["messages"][1]["content"][0]["file"]["filename"],
            "document.pdf"
        );
    }
}
