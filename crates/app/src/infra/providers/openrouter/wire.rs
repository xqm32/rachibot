//! Wire-format request builders and response decoders for `OpenRouter` Chat Completions.

use std::borrow::Cow;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rb_core::media::normalize_mime;
use rb_core::{Message, Part, Role, Usage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use super::OpenRouterRequest;
use crate::infra::http::sniff_magic_mime;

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

#[derive(Serialize)]
struct ImageUrlOut<'a> {
    url: Cow<'a, str>,
}

#[derive(Serialize)]
struct FileDataOut<'a> {
    file_data: Cow<'a, str>,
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
                            file_data: Cow::Borrowed(url.as_str()),
                            filename: Cow::Owned(fname),
                        },
                    });
                } else {
                    items.push(ChatContentPartOut::ImageUrl {
                        image_url: ImageUrlOut {
                            url: Cow::Borrowed(url.as_str()),
                        },
                    });
                }
            }
            Part::InlineFile { data, media_type } if !data.is_empty() => {
                let mut mt = normalize_mime(media_type);
                if mt.is_empty() {
                    mt = sniff_magic_mime(data).to_string();
                }
                let data_url = format!("data:{mt};base64,{}", STANDARD.encode(data));
                if mt == "application/pdf" {
                    items.push(ChatContentPartOut::File {
                        file: FileDataOut {
                            file_data: Cow::Owned(data_url),
                            filename: Cow::Borrowed("document.pdf"),
                        },
                    });
                } else {
                    items.push(ChatContentPartOut::ImageUrl {
                        image_url: ImageUrlOut {
                            url: Cow::Owned(data_url),
                        },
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
pub(super) struct ChatCompletionResponse {
    pub(super) model: String,
    pub(super) choices: Vec<ChatChoice>,
    pub(super) usage: Option<ChatUsage>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatChoice {
    pub(super) message: ChatAssistantMessage,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatAssistantMessage {
    pub(super) content: Option<Value>,
    pub(super) refusal: Option<String>,
    pub(super) images: Vec<ChatImageItem>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatImageItem {
    pub(super) image_url: ChatImageUrl,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatImageUrl {
    pub(super) url: String,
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
pub(super) struct ChatStreamChunk {
    pub(super) model: String,
    pub(super) choices: Vec<ChatStreamChoice>,
    pub(super) usage: Option<ChatUsage>,
    pub(super) error: Option<Value>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatStreamChoice {
    pub(super) delta: ChatStreamDelta,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ChatStreamDelta {
    pub(super) content: Option<String>,
    pub(super) refusal: Option<String>,
    pub(super) images: Vec<ChatImageItem>,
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
}
