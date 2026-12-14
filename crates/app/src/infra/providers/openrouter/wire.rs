//! Wire-format request builders and response decoders for `OpenRouter` Chat Completions.

use std::borrow::Cow;

use rb_core::media::{decode_data_url, normalize_mime, strip_data_url_prefix};
use rb_core::{DomainError, ErrorKind, Message, Part, Result, Role};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::OpenRouterRequest;
use crate::infra::http::{DEFAULT_MAX_MEDIA_BYTES, HTTP_TEXT, resolve_mime_type};
use crate::infra::providers::transport::{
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
    let mut messages = Vec::with_capacity(req.instructions.len() + req.messages.len());
    let mut text_est = 0usize;
    let mut media_est = 0usize;
    let mut remaining_media = DEFAULT_MAX_MEDIA_BYTES;

    for inst in req.instructions {
        if !inst.is_empty() {
            text_est = text_est.saturating_add(inst.len());
            messages.push(ChatMessageOut {
                role: "system",
                content: ChatMessageContentOut::Text(Cow::Borrowed(inst.as_str())),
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
        Part::File { url, .. } => !url.is_empty(),
        Part::InlineFile { data, .. } => !data.is_empty(),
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
            Part::File { url, media_type } if !url.is_empty() => {
                let effective_mime = if strip_data_url_prefix(url).is_some() {
                    if *remaining_media == 0 {
                        return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                            HTTP_TEXT.get(loc).media_total_too_large
                        }));
                    }
                    let (decoded, declared_mime) =
                        decode_data_url(url, *remaining_media).map_err(|e| {
                            if e.user_message().contains("exceeds") {
                                DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                                    HTTP_TEXT.get(loc).media_total_too_large
                                })
                            } else {
                                e
                            }
                        })?;
                    *remaining_media = remaining_media.saturating_sub(decoded.len());
                    resolve_mime_type(&declared_mime, media_type, &decoded)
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
            Part::InlineFile { data, media_type } if !data.is_empty() => {
                if data.len() > *remaining_media {
                    return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                        HTTP_TEXT.get(loc).media_total_too_large
                    }));
                }
                *remaining_media -= data.len();
                *media_est = media_est.saturating_add(data.len());
                let mt = resolve_mime_type("", media_type, data);
                let is_pdf = mt == "application/pdf";
                let payload = MediaPayloadOut::InlineDataUrl {
                    media_type: mt,
                    data: MediaBytes::Borrowed(data.as_ref()),
                };
                if is_pdf {
                    items.push(ChatContentPartOut::File {
                        file: FileDataOut {
                            file_data: payload,
                            filename: Cow::Borrowed("document.pdf"),
                        },
                    });
                } else {
                    items.push(ChatContentPartOut::ImageUrl {
                        image_url: ImageUrlOut { url: payload },
                    });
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
                Part::File {
                    url: "https://arxiv.org/pdf/2401.00001.pdf".to_string(),
                    media_type: "application/pdf".to_string(),
                },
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
                    Part::InlineFile {
                        data: bytes::Bytes::from_static(pdf_bytes),
                        media_type: "application/pdf".to_string(),
                    },
                    Part::InlineFile {
                        data: bytes::Bytes::from_static(png_bytes),
                        media_type: String::new(),
                    },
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
            parts: smallvec::smallvec![Part::File {
                url: oversized_data_url,
                media_type: "image/png".to_string(),
            }],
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
                Part::File {
                    url: "data:application/pdf;base64,JVBERi0x".to_string(),
                    media_type: "application/pdf".to_string(),
                },
                Part::InlineFile {
                    data: bytes::Bytes::from_static(pdf_bytes),
                    media_type: "application/octet-stream".to_string(),
                },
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
                parts: smallvec::smallvec![Part::File {
                    url: "https://example.com/img.png".to_string(),
                    media_type: "image/png".to_string(),
                }],
            },
            Message {
                role: Role::User,
                parts: smallvec::smallvec![Part::File {
                    url: "data:application/pdf;base64,JVBERi0xLjcK".to_string(),
                    media_type: String::new(),
                }],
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
