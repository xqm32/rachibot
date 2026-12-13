//! Wire-format request builders and response decoders for `OpenRouter` Chat Completions.

use std::borrow::Cow;
use std::path::Path;

use rb_core::media::normalize_mime;
use rb_core::{Message, Part, Role, Usage};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use url::Url;

use super::OpenRouterRequest;
use crate::infra::http::sniff_magic_mime;
use crate::infra::providers::transport::DataUrlBase64Json;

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
struct StreamOptionsOut {
    include_usage: bool,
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

enum MediaPayloadOut<'a> {
    Url(&'a str),
    InlineDataUrl { media_type: String, data: &'a [u8] },
}

impl Serialize for MediaPayloadOut<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Url(u) => serializer.serialize_str(u),
            Self::InlineDataUrl { media_type, data } => {
                DataUrlBase64Json { media_type, data }.serialize(serializer)
            }
        }
    }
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
) -> ChatRequestPayload<'a> {
    let mut messages = Vec::with_capacity(req.instructions.len() + req.messages.len());
    for inst in req.instructions {
        if !inst.is_empty() {
            messages.push(ChatMessageOut {
                role: "system",
                content: ChatMessageContentOut::Text(Cow::Borrowed(inst.as_str())),
            });
        }
    }
    for m in req.messages {
        messages.push(to_chat_message(m));
    }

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
    }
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

fn to_chat_message(m: &Message) -> ChatMessageOut<'_> {
    if m.role == Role::Assistant {
        let text = if let [Part::Text(single)] = m.parts.as_slice() {
            Cow::Borrowed(single.as_ref())
        } else {
            let mut combined = String::new();
            for p in &m.parts {
                if let Part::Text(t) = p {
                    combined.push_str(t);
                }
            }
            Cow::Owned(combined)
        };
        return ChatMessageOut {
            role: "assistant",
            content: ChatMessageContentOut::Text(text),
        };
    }

    let mut items = Vec::with_capacity(m.parts.len());
    for part in &m.parts {
        match part {
            Part::Text(t) if !t.is_empty() => {
                items.push(ChatContentPartOut::Text { text: t.as_ref() });
            }
            Part::File { url, media_type } if !url.is_empty() => {
                if normalize_mime(media_type) == "application/pdf" {
                    let fname = filename_from_url(url, "document.pdf");
                    items.push(ChatContentPartOut::File {
                        file: FileDataOut {
                            file_data: MediaPayloadOut::Url(url.as_str()),
                            filename: Cow::Owned(fname),
                        },
                    });
                } else {
                    items.push(ChatContentPartOut::ImageUrl {
                        image_url: ImageUrlOut {
                            url: MediaPayloadOut::Url(url.as_str()),
                        },
                    });
                }
            }
            Part::InlineFile { data, media_type } if !data.is_empty() => {
                let mut mt = normalize_mime(media_type);
                if mt.is_empty() {
                    mt = sniff_magic_mime(data).to_string();
                }
                let is_pdf = mt == "application/pdf";
                let payload = MediaPayloadOut::InlineDataUrl {
                    media_type: mt,
                    data: data.as_ref(),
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
    ChatMessageOut {
        role: m.role.as_str(),
        content: ChatMessageContentOut::Parts(items),
    }
}

fn filename_from_url(raw_url: &str, fallback: &str) -> String {
    let Ok(parsed) = Url::parse(raw_url) else {
        return fallback.to_string();
    };
    let name = Path::new(parsed.path())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if name.is_empty() || name == "." || name == "/" {
        fallback.to_string()
    } else {
        name.to_string()
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatCompletionResponse<'a> {
    pub(super) model: String,
    #[serde(borrow)]
    pub(super) choices: Vec<ChatChoice<'a>>,
    pub(super) usage: Option<ChatUsage>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatChoice<'a> {
    #[serde(borrow)]
    pub(super) message: ChatAssistantMessage<'a>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatAssistantMessage<'a> {
    pub(super) content: Option<Value>,
    pub(super) refusal: Option<String>,
    #[serde(borrow)]
    pub(super) images: Vec<ChatImageItem<'a>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatImageItem<'a> {
    #[serde(borrow)]
    pub(super) image_url: ChatImageUrl<'a>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatImageUrl<'a> {
    #[serde(borrow)]
    pub(super) url: Cow<'a, str>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    completion_tokens_details: Option<CompletionTokensDetails>,
    cost: Option<f64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CompletionTokensDetails {
    reasoning_tokens: Option<u64>,
}

impl ChatUsage {
    pub(super) fn into_domain(self) -> Usage {
        Usage {
            input_tokens: self.prompt_tokens,
            output_tokens: self.completion_tokens,
            reasoning_tokens: self
                .completion_tokens_details
                .and_then(|d| d.reasoning_tokens)
                .unwrap_or(0),
            total_tokens: self.total_tokens,
            cost: self.cost,
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatStreamChunk<'a> {
    pub(super) model: String,
    #[serde(borrow)]
    pub(super) choices: Vec<ChatStreamChoice<'a>>,
    pub(super) usage: Option<ChatUsage>,
    pub(super) error: Option<Value>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatStreamChoice<'a> {
    #[serde(borrow)]
    pub(super) delta: ChatStreamDelta<'a>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatStreamDelta<'a> {
    pub(super) content: Option<String>,
    pub(super) refusal: Option<String>,
    #[serde(borrow)]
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
        let payload = serde_json::to_value(build_chat_request(&req, true)).unwrap();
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
    fn inline_file_serializes_streaming_data_urls() {
        let inst: Vec<String> = Vec::new();
        let pdf_bytes = b"%PDF-1.7\n";
        let png_bytes = b"\x89PNG\r\n\x1a\nfake";
        let msgs = vec![Message {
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
        }];
        let req = OpenRouterRequest {
            model: "google/gemini-2.5-pro",
            provider: None,
            variant: None,
            agent_mode: false,
            instructions: &inst,
            messages: &msgs,
        };
        let payload = serde_json::to_value(build_chat_request(&req, false)).unwrap();
        let file_url = payload["messages"][0]["content"][0]["file"]["file_data"]
            .as_str()
            .unwrap();
        let img_url = payload["messages"][0]["content"][1]["image_url"]["url"]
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
    }
}
