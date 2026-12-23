//! Core domain Algebraic Data Types (ADTs): Requests, Replies, Messages, Targets, and `TurnEvents`.

use std::borrow::Cow;
use std::sync::Arc;

use bytes::Bytes;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use smallvec::SmallVec;

use crate::error::{DomainError, ErrorKind, Result};
use crate::media::truncate_bytes_utf8;

crate::locale_text!(TEXT (TargetText) => {
    invalid_model_target: {
        zh: "模型配置无效，请检查 set 别名设置",
        en: "Invalid model target; check your set alias settings",
    },
    invalid_model_path: {
        zh: "模型路径格式无效：{path}",
        en: "Invalid model path format: {path}",
    },
    empty_model_name: {
        zh: "模型名不能为空",
        en: "Model name cannot be empty",
    },
    gemini_model_empty: {
        zh: "Gemini 模型名不能为空\n示例：gemini/gemini-2.5-pro",
        en: "Gemini model name cannot be empty\nExample: gemini/gemini-2.5-pro",
    },
    deepseek_model_empty: {
        zh: "DeepSeek 模型名不能为空\n示例：deepseek/deepseek-flash",
        en: "DeepSeek model name cannot be empty\nExample: deepseek/deepseek-flash",
    },
    openrouter_model_empty: {
        zh: "OpenRouter 模型名不能为空\n示例：openrouter/deepseek/deepseek-r1",
        en: "OpenRouter model name cannot be empty\nExample: openrouter/deepseek/deepseek-r1",
    },
    opencode_model_format: {
        zh: "OpenCode 模型格式需为 opencode/<provider>/<model>",
        en: "OpenCode target must be opencode/<provider>/<model>",
    },
    agent_model_empty: {
        zh: "Agent 模型名不能为空\n示例：agent/anthropic/claude-sonnet-4",
        en: "Agent model name cannot be empty\nExample: agent/anthropic/claude-sonnet-4",
    },
    jev_model_empty: {
        zh: "Jev 决策模型名不能为空\n示例：jev/openai/gpt-5",
        en: "Jev decision model name cannot be empty\nExample: jev/openai/gpt-5",
    },
});

/// Maximum UTF-8 byte length kept for each persisted `Part::Text` in conversation history.
pub const MAX_HISTORY_TEXT_BYTES: usize = 8192;

/// Originating chat surface for adaptive formatting (buttons, Markdown, length budgets).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Surface {
    #[default]
    Http,
    Telegram,
    Discord,
}

impl Surface {
    /// Returns `true` when this surface supports inline interactive buttons.
    pub const fn supports_buttons(self) -> bool {
        matches!(self, Self::Telegram | Self::Discord)
    }

    /// Returns the default UI/reply [`crate::i18n::Locale`] for this surface when no user/session
    /// preference or `#zh`/`#en` tag override is active (`En` on Discord, `Zh` elsewhere).
    pub const fn default_locale(self) -> crate::i18n::Locale {
        match self {
            Self::Discord => crate::i18n::Locale::En,
            Self::Http | Self::Telegram => crate::i18n::Locale::Zh,
        }
    }
}

/// Incoming bot or HTTP command request.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Request {
    #[serde(
        default,
        deserialize_with = "crate::deserialize_null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub qq: String,
    #[serde(
        default,
        deserialize_with = "crate::deserialize_null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub user_name: String,
    #[serde(
        default,
        deserialize_with = "crate::deserialize_null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub group: String,
    #[serde(skip)]
    pub surface: Surface,
    #[serde(default, deserialize_with = "crate::deserialize_null_default")]
    pub msg: String,
    #[serde(
        rename = "ref",
        default,
        deserialize_with = "crate::deserialize_null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub ref_text: String,
    #[serde(
        default,
        deserialize_with = "crate::deserialize_null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub ref_author: String,
    #[serde(
        default,
        deserialize_with = "crate::deserialize_null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub image: String,
    #[serde(skip)]
    pub image_data: Option<Bytes>,
    #[serde(skip)]
    pub image_mime: Option<String>,
    #[serde(skip)]
    pub trusted_cli: bool,
    #[serde(skip)]
    pub conversational: bool,
}

/// Interactive inline action button attached to a Telegram or Discord reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionButton {
    pub label: String,
    pub data: String,
}

/// Semantic text format carried by [`Reply::Text`] and [`Reply::Images`].
///
/// Surfaces render `Markdown` natively (HTML on Telegram, clean text on QQ HTTP, Markdown on Discord)
/// while keeping `Plain` outputs (e.g., `/xm`, `cron`, `echo`, `kv`) completely verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextFormat {
    #[default]
    Plain,
    Markdown,
}

/// Unified result produced by a skill or the AI engine.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Text {
        text: Cow<'static, str>,
        buttons: Vec<Vec<ActionButton>>,
        format: TextFormat,
    },
    Json(serde_json::Value),
    Images {
        urls: Vec<String>,
        text: String,
        format: TextFormat,
    },
}

impl Reply {
    pub fn text(text: impl Into<Cow<'static, str>>) -> Self {
        Self::Text {
            text: text.into(),
            buttons: Vec::new(),
            format: TextFormat::Plain,
        }
    }

    pub fn markdown(text: impl Into<Cow<'static, str>>) -> Self {
        Self::Text {
            text: text.into(),
            buttons: Vec::new(),
            format: TextFormat::Markdown,
        }
    }

    pub fn text_with_buttons(
        text: impl Into<Cow<'static, str>>,
        buttons: Vec<Vec<ActionButton>>,
    ) -> Self {
        Self::Text {
            text: text.into(),
            buttons,
            format: TextFormat::Plain,
        }
    }

    pub fn images(urls: Vec<String>, text: String) -> Self {
        Self::Images {
            urls,
            text,
            format: TextFormat::Plain,
        }
    }

    pub fn images_with_format(urls: Vec<String>, text: String, format: TextFormat) -> Self {
        Self::Images { urls, text, format }
    }

    /// Extracts a plain-text representation suitable for text-only surfaces (e.g., Memos).
    pub fn plain_text(&self) -> Cow<'_, str> {
        match self {
            Self::Text { text, .. } => Cow::Borrowed(text.as_ref()),
            Self::Images { urls, text, .. } => {
                let txt = text.trim();
                if txt.is_empty() && urls.len() == 1 {
                    return Cow::Borrowed(urls[0].as_str());
                }
                let urls_joined = urls.join("\n");
                if txt.is_empty() {
                    Cow::Owned(urls_joined)
                } else if urls_joined.is_empty() {
                    Cow::Borrowed(txt)
                } else {
                    Cow::Owned(format!("{urls_joined}\n\n{txt}"))
                }
            }
            Self::Json(val) => Cow::Owned(serde_json::to_string(val).unwrap_or_default()),
        }
    }
}

/// Conversation speaker role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    #[default]
    User,
    Assistant,
    System,
    Tool,
}

impl Role {
    /// Parses a wire role string, accepting legacy Gemini `"model"` as [`Role::Assistant`].
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("user") {
            Ok(Self::User)
        } else if trimmed.eq_ignore_ascii_case("assistant") || trimmed.eq_ignore_ascii_case("model")
        {
            Ok(Self::Assistant)
        } else if trimmed.eq_ignore_ascii_case("system") {
            Ok(Self::System)
        } else if trimmed.eq_ignore_ascii_case("tool") {
            Ok(Self::Tool)
        } else {
            Err(DomainError::bad_input(format!(
                "unknown message role {trimmed:?}"
            )))
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::System => "system",
            Self::Tool => "tool",
        }
    }
}

/// Remote file attachment referenced by URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePart {
    pub url: String,
    pub media_type: String,
}

/// In-memory binary attachment payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineFilePart {
    pub data: Bytes,
    pub media_type: String,
}

/// A single multimodal content part inside a [`Message`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    Text(Arc<str>),
    File(Box<FilePart>),
    InlineFile(Box<InlineFilePart>),
}

impl Part {
    pub fn text(s: impl Into<Arc<str>>) -> Self {
        Self::Text(s.into())
    }

    pub fn file(url: impl Into<String>, media_type: impl Into<String>) -> Self {
        Self::File(Box::new(FilePart {
            url: url.into(),
            media_type: media_type.into(),
        }))
    }

    pub fn inline_file(data: Bytes, media_type: impl Into<String>) -> Self {
        Self::InlineFile(Box::new(InlineFilePart {
            data,
            media_type: media_type.into(),
        }))
    }
}

#[derive(Debug, Deserialize)]
struct WirePartDe<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(default, borrow)]
    text: Cow<'a, str>,
    #[serde(default)]
    url: String,
    #[serde(rename = "mediaType", default)]
    media_type: String,
}

impl Serialize for Part {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Text(text) => {
                let mut st = serializer.serialize_struct("Part", 2)?;
                st.serialize_field("type", "text")?;
                st.serialize_field("text", text.as_ref())?;
                st.end()
            }
            Self::File(file) => {
                let fields = 2 + usize::from(!file.media_type.is_empty());
                let mut st = serializer.serialize_struct("Part", fields)?;
                st.serialize_field("type", "file")?;
                st.serialize_field("url", &file.url)?;
                if !file.media_type.is_empty() {
                    st.serialize_field("mediaType", &file.media_type)?;
                }
                st.end()
            }
            Self::InlineFile(_) => {
                // Binary uploads are never persisted inline into history.
                let mut st = serializer.serialize_struct("Part", 2)?;
                st.serialize_field("type", "text")?;
                st.serialize_field("text", "[attachment omitted from history]")?;
                st.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Part {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let wp = WirePartDe::deserialize(deserializer)?;
        match wp.kind.as_ref() {
            "text" => Ok(Self::Text(Arc::from(wp.text.as_ref()))),
            "file" => Ok(Self::file(wp.url, wp.media_type)),
            other => Err(serde::de::Error::custom(format!(
                "unknown message part type {other:?}"
            ))),
        }
    }
}

/// Normalized conversation turn message persisted in SQLite session history as JSON `{"role":...,"parts":[...]}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Message {
    pub role: Role,
    pub parts: SmallVec<[Part; 1]>,
}

impl Message {
    /// Returns a sanitized copy safe for SQLite history persistence:
    /// strips binary/file attachments and caps `Part::Text` at `max_text_bytes` UTF-8 bytes.
    pub fn sanitize_for_history(&self, max_text_bytes: usize) -> Self {
        let mut out_parts = SmallVec::with_capacity(self.parts.len());
        for part in &self.parts {
            match part {
                Part::Text(text) => {
                    let trimmed = truncate_bytes_utf8(text, max_text_bytes);
                    out_parts.push(Part::Text(if trimmed.len() == text.len() {
                        Arc::clone(text)
                    } else {
                        Arc::from(trimmed)
                    }));
                }
                Part::File(_) | Part::InlineFile(_) => {
                    out_parts.push(Part::Text(Arc::from("[attachment omitted from history]")));
                }
            }
        }
        Self {
            role: self.role,
            parts: out_parts,
        }
    }
}

#[derive(Debug, Deserialize)]
struct MessageWireDe<'a> {
    #[serde(borrow)]
    role: Cow<'a, str>,
    #[serde(default)]
    parts: SmallVec<[Part; 1]>,
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = MessageWireDe::deserialize(deserializer)?;
        let role = Role::parse(&raw.role).map_err(serde::de::Error::custom)?;
        Ok(Self {
            role,
            parts: raw.parts,
        })
    }
}

/// Generated image bytes returned by an AI provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageFile {
    pub media_type: String,
    pub data: Bytes,
}

/// Model pricing entry returned by a catalog provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    pub prompt_price: String,
    pub completion_price: String,
}

/// Token consumption and optional credit cost reported by AI providers.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub cost: Option<f64>,
}

impl Usage {
    pub const fn is_zero(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.reasoning_tokens == 0
            && self.total_tokens == 0
            && self.cost.is_none()
    }

    pub const fn effective_total(&self) -> u64 {
        if self.total_tokens > 0 {
            self.total_tokens
        } else {
            self.input_tokens.saturating_add(self.output_tokens)
        }
    }

    pub fn add(&self, other: &Self) -> Self {
        let a = self.cost.filter(|c| c.is_finite() && *c >= 0.0);
        let b = other.cost.filter(|c| c.is_finite() && *c >= 0.0);
        let cost = match (a, b) {
            (Some(x), Some(y)) => Some(x + y).filter(|c| c.is_finite()),
            (Some(x), None) => Some(x),
            (None, Some(y)) => Some(y),
            (None, None) => None,
        };
        Self {
            input_tokens: self.input_tokens.saturating_add(other.input_tokens),
            output_tokens: self.output_tokens.saturating_add(other.output_tokens),
            reasoning_tokens: self.reasoning_tokens.saturating_add(other.reasoning_tokens),
            total_tokens: self
                .effective_total()
                .saturating_add(other.effective_total()),
            cost,
        }
    }
}

/// Native image generation options (`#ratio:`, `#size:`, `#bg:`, `#task:`, `#search`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageOptions {
    pub aspect_ratio: String,
    pub image_size: String,
    pub background: String,
    pub task: String,
    pub search: bool,
}

impl ImageOptions {
    pub fn is_zero(&self) -> bool {
        self.aspect_ratio.is_empty()
            && self.image_size.is_empty()
            && self.background.is_empty()
            && self.task.is_empty()
            && !self.search
    }
}

/// Reports whether `model` identifies a Gemini native image generation model.
pub fn is_gemini_image_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower.contains("nano-banana") || lower.contains("-image")
}

/// Parsed AI backend routing target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Gemini {
        raw: String,
        model: String,
        variant: Option<String>,
    },
    DeepSeek {
        raw: String,
        model: String,
        variant: Option<String>,
    },
    OpenRouter {
        raw: String,
        model: String,
        provider: Option<String>,
        variant: Option<String>,
        agent_mode: bool,
    },
    OpenCode {
        raw: String,
        provider: String,
        model: String,
        variant: Option<String>,
    },
    Jev {
        raw: String,
        model: String,
    },
}

impl Target {
    pub const fn backend(&self) -> &'static str {
        match self {
            Self::Gemini { .. } => "gemini",
            Self::DeepSeek { .. } => "deepseek",
            Self::OpenRouter {
                agent_mode: true, ..
            } => "agent",
            Self::OpenRouter {
                agent_mode: false, ..
            } => "openrouter",
            Self::OpenCode { .. } => "opencode",
            Self::Jev { .. } => "jev",
        }
    }

    pub fn model_id(&self) -> &str {
        match self {
            Self::Gemini { model, .. }
            | Self::DeepSeek { model, .. }
            | Self::OpenRouter { model, .. }
            | Self::OpenCode { model, .. }
            | Self::Jev { model, .. } => model,
        }
    }

    pub fn raw_spec(&self) -> &str {
        match self {
            Self::Gemini { raw, .. }
            | Self::DeepSeek { raw, .. }
            | Self::OpenRouter { raw, .. }
            | Self::OpenCode { raw, .. }
            | Self::Jev { raw, .. } => raw,
        }
    }

    /// Parses a model target specification (locale-independent; render errors at boundary):
    /// - `gemini/<model>[$variant]`
    /// - `deepseek/<model>[$variant]` (`@provider` routes to `OpenRouter`)
    /// - `openrouter/<model>[@provider][$variant]`
    /// - `opencode/<provider>/<model>[$variant]` (legacy `/<variant>` also supported)
    /// - `agent/<model>[@provider][$variant]`
    /// - `jev/<model>`
    /// - `<model>[@provider][$variant]`
    pub fn parse(raw: &str) -> Result<Self> {
        let cleaned = raw.trim().trim_start_matches('/');
        if cleaned.is_empty() || cleaned.chars().any(char::is_whitespace) {
            return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                TEXT.get(loc).invalid_model_target
            }));
        }
        if cleaned.ends_with('/') || cleaned.contains("//") {
            return Err(DomainError::i18n_tpl(
                ErrorKind::InvalidInput,
                |loc| TEXT.get(loc).invalid_model_path,
                &[("path", cleaned)],
            ));
        }
        if let Some(rest) = cleaned.strip_prefix("gemini/") {
            let Ok((m, variant)) = split_variant(rest) else {
                return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                    TEXT.get(loc).gemini_model_empty
                }));
            };
            if !is_valid_segment(m) || m.contains('/') {
                return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                    TEXT.get(loc).gemini_model_empty
                }));
            }
            return Ok(Self::Gemini {
                raw: cleaned.to_string(),
                model: m.to_string(),
                variant,
            });
        }
        if let Some(rest) = cleaned.strip_prefix("openrouter/") {
            let Ok((m, provider, variant)) = split_model_provider_variant(rest) else {
                return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                    TEXT.get(loc).openrouter_model_empty
                }));
            };
            if !is_valid_segment(m) || provider.as_deref().is_some_and(|p| !is_valid_segment(p)) {
                return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                    TEXT.get(loc).openrouter_model_empty
                }));
            }
            return Ok(Self::OpenRouter {
                raw: cleaned.to_string(),
                model: m.to_string(),
                provider,
                variant,
                agent_mode: false,
            });
        }
        if let Some(rest) = cleaned.strip_prefix("deepseek/") {
            let Ok((m, provider, variant)) = split_model_provider_variant(rest) else {
                return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                    TEXT.get(loc).deepseek_model_empty
                }));
            };
            if !is_valid_segment(m) || provider.as_deref().is_some_and(|p| !is_valid_segment(p)) {
                return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                    TEXT.get(loc).deepseek_model_empty
                }));
            }
            if provider.is_some() {
                return Ok(Self::OpenRouter {
                    raw: cleaned.to_string(),
                    model: format!("deepseek/{m}"),
                    provider,
                    variant,
                    agent_mode: false,
                });
            }
            return Ok(Self::DeepSeek {
                raw: cleaned.to_string(),
                model: m.to_string(),
                variant,
            });
        }
        if let Some(rest) = cleaned.strip_prefix("opencode/") {
            let Ok((base, mut variant)) = split_variant(rest) else {
                return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                    TEXT.get(loc).opencode_model_format
                }));
            };
            let (provider, model) = if variant.is_some() {
                match base.split_once('/') {
                    Some((p, m)) => (p.to_string(), m.to_string()),
                    None => (base.to_string(), String::new()),
                }
            } else {
                let parts: Vec<&str> = base.split('/').collect();
                match parts.as_slice() {
                    [p] => ((*p).to_string(), String::new()),
                    [p, m] => ((*p).to_string(), (*m).to_string()),
                    [p, m, v] if is_known_reasoning_variant(v) => {
                        variant = Some((*v).to_string());
                        ((*p).to_string(), (*m).to_string())
                    }
                    _ => (parts[0].to_string(), parts[1..].join("/")),
                }
            };
            if !is_valid_segment(&provider) || !is_valid_segment(&model) {
                return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                    TEXT.get(loc).opencode_model_format
                }));
            }
            return Ok(Self::OpenCode {
                raw: cleaned.to_string(),
                provider,
                model,
                variant,
            });
        }
        if let Some(rest) = cleaned.strip_prefix("agent/") {
            let Ok((m, provider, variant)) = split_model_provider_variant(rest) else {
                return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                    TEXT.get(loc).agent_model_empty
                }));
            };
            if !is_valid_segment(m) || provider.as_deref().is_some_and(|p| !is_valid_segment(p)) {
                return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                    TEXT.get(loc).agent_model_empty
                }));
            }
            return Ok(Self::OpenRouter {
                raw: cleaned.to_string(),
                model: m.to_string(),
                provider,
                variant,
                agent_mode: true,
            });
        }
        if let Some(rest) = cleaned.strip_prefix("jev/") {
            if !is_valid_segment(rest) || rest.contains('$') {
                return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                    TEXT.get(loc).jev_model_empty
                }));
            }
            return Ok(Self::Jev {
                raw: cleaned.to_string(),
                model: rest.to_string(),
            });
        }

        let Ok((m, provider, variant)) = split_model_provider_variant(cleaned) else {
            return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                TEXT.get(loc).empty_model_name
            }));
        };
        if !is_valid_segment(m) || provider.as_deref().is_some_and(|p| !is_valid_segment(p)) {
            return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                TEXT.get(loc).empty_model_name
            }));
        }
        Ok(Self::OpenRouter {
            raw: cleaned.to_string(),
            model: m.to_string(),
            provider,
            variant,
            agent_mode: false,
        })
    }
}

fn is_valid_segment(s: &str) -> bool {
    let trimmed = s.trim();
    !trimmed.is_empty()
        && !trimmed.ends_with('/')
        && !trimmed.starts_with('$')
        && !trimmed.contains(['?', '#', '\\'])
        && !trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
        && !trimmed.split('/').any(|part| matches!(part, "." | ".."))
}

fn is_known_reasoning_variant(s: &str) -> bool {
    matches!(
        s,
        "minimal" | "low" | "medium" | "high" | "xhigh" | "none" | "max"
    )
}

fn split_variant(s: &str) -> std::result::Result<(&str, Option<String>), ()> {
    match s.split_once('$') {
        Some((model_name, variant)) => {
            if variant.is_empty() || variant.contains(['$', '@', '/']) {
                return Err(());
            }
            Ok((model_name, Some(variant.to_string())))
        }
        None => Ok((s, None)),
    }
}

fn split_model_provider_variant(
    s: &str,
) -> std::result::Result<(&str, Option<String>, Option<String>), ()> {
    let (base, variant) = split_variant(s)?;
    match base.split_once('@') {
        Some((m, p)) => {
            if p.is_empty() || p.contains(['@', '/']) {
                return Err(());
            }
            Ok((m, Some(p.to_string()), variant))
        }
        None => Ok((base, None, variant)),
    }
}

/// Streaming-first output events emitted by the engine and consumed by HTTP/SSE, Telegram, and Discord edges.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnEvent {
    Delta(String),
    ImageUploaded(String),
    Detached { memo_url: String },
    Done(Box<Reply>),
}

impl TurnEvent {
    /// Wraps a terminal [`Reply`] on the heap so streaming `Delta` slots stay compact.
    pub fn done(reply: Reply) -> Self {
        Self::Done(Box::new(reply))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn message_json_roundtrip_and_sanitization() {
        let raw = r#"{"role":"model","parts":[{"type":"text","text":"hi"},{"type":"file","url":"https://a.com/x.png","mediaType":"image/png"}]}"#;
        let msg: Message = serde_json::from_str(raw).unwrap();
        assert_eq!(msg.role, Role::Assistant);
        assert_eq!(msg.parts.len(), 2);

        let sanitized = msg.sanitize_for_history(8);
        assert_eq!(
            sanitized.parts[1],
            Part::Text(Arc::from("[attachment omitted from history]"))
        );

        let long_msg = Message {
            role: Role::User,
            parts: smallvec::smallvec![Part::text("你好世界abc")],
        };
        let capped = long_msg.sanitize_for_history(6);
        assert_eq!(capped.parts[0], Part::Text(Arc::from("你好")));
    }

    #[test]
    fn target_parse_variants() {
        assert_eq!(
            Target::parse("gemini/gemini-2.5-pro$high").unwrap(),
            Target::Gemini {
                raw: "gemini/gemini-2.5-pro$high".to_string(),
                model: "gemini-2.5-pro".to_string(),
                variant: Some("high".to_string()),
            }
        );
        assert_eq!(
            Target::parse("opencode/openai/gpt-5/xhigh").unwrap(),
            Target::OpenCode {
                raw: "opencode/openai/gpt-5/xhigh".to_string(),
                provider: "openai".to_string(),
                model: "gpt-5".to_string(),
                variant: Some("xhigh".to_string()),
            }
        );
        assert_eq!(
            Target::parse("agent/anthropic/claude-sonnet-4@anthropic$medium")
                .unwrap()
                .backend(),
            "agent"
        );
        assert_eq!(
            Target::parse("deepseek/deepseek-flash").unwrap(),
            Target::DeepSeek {
                raw: "deepseek/deepseek-flash".to_string(),
                model: "deepseek-flash".to_string(),
                variant: None,
            }
        );
        assert_eq!(
            Target::parse("deepseek/deepseek-v4-pro$max").unwrap(),
            Target::DeepSeek {
                raw: "deepseek/deepseek-v4-pro$max".to_string(),
                model: "deepseek-v4-pro".to_string(),
                variant: Some("max".to_string()),
            }
        );
        assert_eq!(
            Target::parse("deepseek/deepseek-flash$none")
                .unwrap()
                .backend(),
            "deepseek"
        );
        assert_eq!(
            Target::parse("deepseek/deepseek-r1@together$high").unwrap(),
            Target::OpenRouter {
                raw: "deepseek/deepseek-r1@together$high".to_string(),
                model: "deepseek/deepseek-r1".to_string(),
                provider: Some("together".to_string()),
                variant: Some("high".to_string()),
                agent_mode: false,
            }
        );
        assert_eq!(
            Target::parse("openrouter/deepseek/deepseek-r1$high").unwrap(),
            Target::OpenRouter {
                raw: "openrouter/deepseek/deepseek-r1$high".to_string(),
                model: "deepseek/deepseek-r1".to_string(),
                provider: None,
                variant: Some("high".to_string()),
                agent_mode: false,
            }
        );
        assert_eq!(
            Target::parse("agent/deepseek/deepseek-r1")
                .unwrap()
                .backend(),
            "agent"
        );
        let err_path = Target::parse("gemini/").unwrap_err();
        assert!(
            err_path
                .render(crate::i18n::Locale::En)
                .contains("Invalid model path format")
        );
        let err_empty = Target::parse("gemini/$high").unwrap_err();
        assert!(
            err_empty
                .render(crate::i18n::Locale::En)
                .contains("cannot be empty")
        );
        assert!(Target::parse("deepseek/").is_err());
        assert!(
            Target::parse("deepseek/$high")
                .unwrap_err()
                .render(crate::i18n::Locale::En)
                .contains("DeepSeek model name cannot be empty")
        );
        assert!(Target::parse("deepseek/@together").is_err());
        assert!(Target::parse("deepseek/deepseek-r1@").is_err());
        assert!(Target::parse("deepseek/deepseek-r1$").is_err());
        assert!(Target::parse("deepseek/deepseek-r1$high@together").is_err());
        assert!(Target::parse("openai/gpt-5@").is_err());
        assert!(Target::parse("gemini/gemini-2.5-pro$").is_err());
        assert!(Target::parse("gemini/foo/$high").is_err());
        assert!(Target::parse("openrouter/openai/@together").is_err());
        assert!(Target::parse("opencode/openai/gpt-5/$high").is_err());
        assert!(Target::parse("jev/$high").is_err());
        assert!(Target::parse("openrouter/").is_err());
        assert!(Target::parse("opencode/onlyprov").is_err());
        assert!(Target::parse("gemini/a/b").is_err());
        assert!(Target::parse("openrouter/openai/gpt?x=1").is_err());
        assert!(Target::parse("openrouter/openai/gpt#frag").is_err());
        assert!(Target::parse("openrouter/../secret").is_err());
        assert!(Target::parse("openrouter/openai/gpt 5").is_err());
        assert!(Target::parse("openrouter/openai/gpt\n5").is_err());

        let u_max = Usage {
            input_tokens: u64::MAX,
            output_tokens: 10,
            reasoning_tokens: 5,
            total_tokens: 0,
            cost: Some(f64::NAN),
        };
        assert_eq!(u_max.effective_total(), u64::MAX);
        let added = u_max.add(&Usage {
            input_tokens: 5,
            cost: Some(1.5),
            ..Default::default()
        });
        assert_eq!(added.input_tokens, u64::MAX);
        assert_eq!(added.cost, Some(1.5));
    }

    #[test]
    fn request_deserializes_null_fields_to_defaults() {
        let json = r#"{
            "qq": null,
            "user_name": null,
            "group": null,
            "surface": null,
            "msg": null,
            "ref": null,
            "ref_author": null,
            "image": null
        }"#;
        let req: Request = serde_json::from_str(json).unwrap();
        assert!(!req.trusted_cli);
        assert_eq!(req, Request::default());
        assert_eq!(Surface::Discord.default_locale(), crate::i18n::Locale::En);
        assert_eq!(Surface::Http.default_locale(), crate::i18n::Locale::Zh);
        assert_eq!(Surface::Telegram.default_locale(), crate::i18n::Locale::Zh);
    }

    proptest! {
        #[test]
        fn target_parse_never_panics_on_arbitrary_utf8(raw in "\\PC{0,96}") {
            let _ = Target::parse(&raw);
        }
    }
}
