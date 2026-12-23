//! Transport-agnostic semantic error classification, deferred i18n rendering, and upstream extraction.

use std::borrow::Cow;
use std::fmt;

use serde_json::Value;

use crate::i18n::{self, Locale, LocaleSelect};

/// Normalized semantic error classes across transport and retry layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    Internal,
    InvalidInput,
    NotFound,
    Forbidden,
    Unprocessable,
    Unavailable,
    RateLimited,
}

/// Workspace-wide result alias defaulting error type to [`DomainError`].
pub type Result<T> = std::result::Result<T, DomainError>;

/// Transport, client-classification, and retry policy derived from [`ErrorKind`] or HTTP status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorSpec {
    pub kind: ErrorKind,
    pub http_status: u16,
    pub is_client: bool,
    pub retryable: bool,
}

impl ErrorKind {
    /// Returns the canonical [`ErrorSpec`] for this error kind.
    pub const fn spec(self) -> ErrorSpec {
        match self {
            Self::InvalidInput => ErrorSpec {
                kind: Self::InvalidInput,
                http_status: 400,
                is_client: true,
                retryable: false,
            },
            Self::Forbidden => ErrorSpec {
                kind: Self::Forbidden,
                http_status: 403,
                is_client: true,
                retryable: false,
            },
            Self::NotFound => ErrorSpec {
                kind: Self::NotFound,
                http_status: 404,
                is_client: true,
                retryable: false,
            },
            Self::Unprocessable => ErrorSpec {
                kind: Self::Unprocessable,
                http_status: 422,
                is_client: true,
                retryable: false,
            },
            Self::RateLimited => ErrorSpec {
                kind: Self::RateLimited,
                http_status: 429,
                is_client: true,
                retryable: true,
            },
            Self::Unavailable => ErrorSpec {
                kind: Self::Unavailable,
                http_status: 503,
                is_client: false,
                retryable: true,
            },
            Self::Internal => ErrorSpec {
                kind: Self::Internal,
                http_status: 500,
                is_client: false,
                retryable: false,
            },
        }
    }

    /// Maps an upstream HTTP status code to an [`ErrorSpec`].
    pub const fn from_http_status(code: u16) -> ErrorSpec {
        match code {
            429 => Self::RateLimited.spec(),
            408 => ErrorSpec {
                kind: Self::Unavailable,
                http_status: 504,
                is_client: false,
                retryable: true,
            },
            400 => Self::InvalidInput.spec(),
            401 | 403 => ErrorSpec {
                kind: Self::Forbidden,
                http_status: 502,
                is_client: false,
                retryable: false,
            },
            404 => Self::NotFound.spec(),
            422 => Self::Unprocessable.spec(),
            401..=499 => ErrorSpec {
                kind: Self::InvalidInput,
                http_status: 400,
                is_client: true,
                retryable: false,
            },
            501 | 505 => ErrorSpec {
                kind: Self::Unavailable,
                http_status: 502,
                is_client: false,
                retryable: false,
            },
            500..=599 => ErrorSpec {
                kind: Self::Unavailable,
                http_status: 502,
                is_client: false,
                retryable: true,
            },
            _ => Self::Internal.spec(),
        }
    }

    /// Canonical fallback description for this kind.
    pub const fn label(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid input",
            Self::NotFound => "not found",
            Self::Forbidden => "forbidden",
            Self::Unprocessable => "unprocessable",
            Self::Unavailable => "unavailable",
            Self::RateLimited => "unavailable: rate limited",
            Self::Internal => "domain error",
        }
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Boxed thread-safe error cause.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Clone)]
enum ErrorMessage {
    Raw(Box<str>),
    Static(LocaleSelect),
    Template(LocaleSelect, Box<[(&'static str, String)]>),
}

impl fmt::Debug for ErrorMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Raw(s) => f.debug_tuple("Raw").field(s).finish(),
            Self::Static(sel) => f.debug_tuple("Static").field(&sel(Locale::En)).finish(),
            Self::Template(select, args) => f
                .debug_struct("Template")
                .field("template", &select(Locale::En))
                .field("args", args)
                .finish(),
        }
    }
}

crate::locale_text!(CORE_ERR_TEXT => {
    internal: {
        zh: "服务内部错误，请稍后重试",
        en: "Internal server error; please try again later",
    },
});

#[derive(Debug)]
struct DomainErrorInner {
    kind: ErrorKind,
    message: ErrorMessage,
    diagnostic: Option<Box<str>>,
    locale: Locale,
    upstream_status: Option<u16>,
    source: Option<BoxError>,
}

/// Thin pointer-sized (8-byte) domain error with deferred i18n rendering, optional operator
/// diagnostic, and optional cause.
///
/// `Display` emits [`DomainError::diagnostic`] for operator logs and CLI stderr, while
/// [`DomainError::render`] and [`DomainError::user_message`] are safe-by-default for chat/HTTP
/// surfaces (redacting [`ErrorKind::Internal`] details to localized generic copy).
#[derive(Debug)]
pub struct DomainError(Box<DomainErrorInner>);

impl fmt::Display for DomainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.diagnostic())
    }
}

impl std::error::Error for DomainError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0
            .source
            .as_deref()
            .map(|e| e as &(dyn std::error::Error + 'static))
    }
}

impl DomainError {
    /// Returns the semantic [`ErrorKind`] classifying this error.
    pub fn kind(&self) -> ErrorKind {
        self.0.kind
    }

    /// Returns the deferred rendering locale stamped on this error.
    pub fn locale(&self) -> Locale {
        self.0.locale
    }

    /// Constructs a raw [`DomainError`] with no wrapped cause.
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self(Box::new(DomainErrorInner {
            kind,
            message: ErrorMessage::Raw(message.into().into_boxed_str()),
            diagnostic: None,
            locale: Locale::default(),
            upstream_status: None,
            source: None,
        }))
    }

    /// Wraps an arbitrary error source with a raw message.
    pub fn wrap<E>(kind: ErrorKind, message: impl Into<String>, source: E) -> Self
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        Self(Box::new(DomainErrorInner {
            kind,
            message: ErrorMessage::Raw(message.into().into_boxed_str()),
            diagnostic: None,
            locale: Locale::default(),
            upstream_status: None,
            source: Some(Box::new(source)),
        }))
    }

    /// Constructs a deferred-translation [`DomainError`] using a stateless [`LocaleSelect`].
    pub fn i18n(kind: ErrorKind, select: LocaleSelect) -> Self {
        Self(Box::new(DomainErrorInner {
            kind,
            message: ErrorMessage::Static(select),
            diagnostic: None,
            locale: Locale::default(),
            upstream_status: None,
            source: None,
        }))
    }

    /// Constructs a deferred-translation [`DomainError`] with `{key}` template arguments.
    pub fn i18n_tpl(kind: ErrorKind, select: LocaleSelect, args: &[(&'static str, &str)]) -> Self {
        let boxed: Box<[(&'static str, String)]> = args
            .iter()
            .map(|&(k, v)| (k, v.to_string()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self(Box::new(DomainErrorInner {
            kind,
            message: ErrorMessage::Template(select, boxed),
            diagnostic: None,
            locale: Locale::default(),
            upstream_status: None,
            source: None,
        }))
    }

    /// Wraps an underlying error source with a deferred-translation [`LocaleSelect`] template.
    pub fn i18n_wrap<E>(
        kind: ErrorKind,
        select: LocaleSelect,
        args: &[(&'static str, &str)],
        source: E,
    ) -> Self
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        let boxed: Box<[(&'static str, String)]> = args
            .iter()
            .map(|&(k, v)| (k, v.to_string()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self(Box::new(DomainErrorInner {
            kind,
            message: ErrorMessage::Template(select, boxed),
            diagnostic: None,
            locale: Locale::default(),
            upstream_status: None,
            source: Some(Box::new(source)),
        }))
    }

    /// Attaches an operator-only diagnostic string emitted by [`std::fmt::Display`] and
    /// [`DomainError::diagnostic`], without exposing it to chat/HTTP replies.
    pub fn with_diagnostic(mut self, diag: impl Into<String>) -> Self {
        self.0.diagnostic = Some(diag.into().into_boxed_str());
        self
    }

    /// Attaches an underlying error source cause.
    pub fn with_source<E>(mut self, source: E) -> Self
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        self.0.source = Some(Box::new(source));
        self
    }

    /// Returns `true` when this error carries an explicit operator diagnostic distinct from user copy.
    pub fn has_diagnostic(&self) -> bool {
        self.0.diagnostic.is_some()
    }

    /// Returns the unredacted operator diagnostic string (or rendered message if none was attached).
    pub fn diagnostic(&self) -> Cow<'_, str> {
        if let Some(ref diag) = self.0.diagnostic {
            Cow::Borrowed(diag)
        } else {
            self.render_unredacted(self.0.locale)
        }
    }

    /// Stamps `loc` onto this error so boundary `user_message()` / `Display` renders in `loc`.
    pub fn with_locale(mut self, loc: Locale) -> Self {
        self.0.locale = loc;
        self
    }

    pub fn bad_input(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, msg)
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotFound, msg)
    }

    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Forbidden, msg)
    }

    pub fn unprocessable(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unprocessable, msg)
    }

    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unavailable, msg)
    }

    pub fn rate_limited(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::RateLimited, msg)
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Internal, msg)
    }

    /// Records an upstream HTTP status code on this error for retry classification and diagnostics.
    pub fn with_http_status(mut self, status: u16) -> Self {
        self.0.upstream_status = Some(status);
        self
    }

    /// Returns the raw upstream HTTP status code if recorded.
    pub fn upstream_status(&self) -> Option<u16> {
        self.0.upstream_status
    }

    /// Returns the transport [`ErrorSpec`] for this error.
    pub fn spec(&self) -> ErrorSpec {
        let mut spec = self.0.kind.spec();
        if let Some(status) = self.0.upstream_status {
            let upstream = ErrorKind::from_http_status(status);
            spec.retryable = upstream.retryable;
            if matches!(status, 401 | 403 | 408 | 500..=599) {
                spec.http_status = upstream.http_status;
                spec.is_client = false;
            }
        }
        spec
    }

    fn render_unredacted(&self, loc: Locale) -> Cow<'_, str> {
        match &self.0.message {
            ErrorMessage::Static(select) => Cow::Borrowed(select(loc)),
            ErrorMessage::Template(select, args) => {
                let mut pairs: Vec<(&str, &str)> = Vec::with_capacity(args.len());
                for (k, v) in args {
                    pairs.push((*k, v.as_str()));
                }
                Cow::Owned(i18n::render(select(loc), &pairs))
            }
            ErrorMessage::Raw(raw) => {
                if !raw.is_empty() {
                    return Cow::Borrowed(raw);
                }
                if let Some(src) = &self.0.source {
                    let src_str = src.to_string();
                    if !src_str.is_empty() {
                        return Cow::Owned(src_str);
                    }
                }
                Cow::Borrowed(self.0.kind.label())
            }
        }
    }

    /// Renders a clean plain-text message localized to `loc` (never raw JSON).
    ///
    /// [`ErrorKind::Internal`] details are always redacted to localized generic copy;
    /// use [`DomainError::diagnostic`] or `Display` for operator logs and CLI stderr.
    pub fn render(&self, loc: Locale) -> Cow<'_, str> {
        if self.0.kind == ErrorKind::Internal {
            return Cow::Borrowed(CORE_ERR_TEXT.get(loc).internal);
        }
        self.render_unredacted(loc)
    }

    /// Returns a clean plain-text message using `self.locale`.
    pub fn user_message(&self) -> Cow<'_, str> {
        self.render(self.0.locale)
    }
}

/// Extracts a concise plain-text message from a decoded upstream JSON error value.
pub fn extract_error_message_from_value(v: &Value) -> String {
    extract_from_json_value(v, 1)
}

/// Extracts a clean plain-text message from raw upstream error text,
/// stripping embedded JSON containers while preserving ordinary plain-text errors.
pub fn extract_error_message(raw: &str) -> Cow<'_, str> {
    const MAX_SCAN_BYTES: usize = 64 * 1024;
    const MAX_JSON_PROBES: usize = 16;

    let mut s = raw.trim();
    if s.is_empty() {
        return Cow::Borrowed("");
    }
    if s.len() > MAX_SCAN_BYTES {
        let cap = s.floor_char_boundary(MAX_SCAN_BYTES);
        s = s.get(..cap).unwrap_or(s);
    }

    let mut i = 0;
    let mut probes = 0usize;
    while i < s.len() && probes < MAX_JSON_PROBES {
        let Some(tail) = s.get(i..) else {
            break;
        };
        let Some(rel) = tail.find(['{', '[']) else {
            break;
        };
        let idx = i + rel;
        probes += 1;
        if let Some(json_slice) = s.get(idx..)
            && let Some((parsed, offset, trailing_non_empty)) = decode_json_container(json_slice)
        {
            let msg = extract_from_json_value(&parsed, 0);
            if msg.is_empty() && (parsed.is_array() || trailing_non_empty) {
                i = idx + offset;
                continue;
            }
            let prefix = s
                .get(..idx)
                .unwrap_or("")
                .trim_end_matches([':', ' ', '\t', '\r', '\n'])
                .trim();
            if !msg.is_empty() {
                if !prefix.is_empty() && !prefix.starts_with("API error occurred") {
                    return Cow::Owned(format!("{prefix}: {msg}"));
                }
                return Cow::Owned(msg);
            }
            if !prefix.is_empty() {
                if prefix.starts_with("API error occurred") {
                    return Cow::Borrowed("upstream request failed");
                }
                i = idx + offset;
                continue;
            }
            return Cow::Borrowed(s);
        }
        // Advance to next UTF-8 boundary past `{` or `[` (both are 1 ASCII byte).
        i = idx + 1;
    }

    Cow::Borrowed(s)
}

fn decode_json_container(s: &str) -> Option<(Value, usize, bool)> {
    let mut stream = serde_json::Deserializer::from_str(s).into_iter::<Value>();
    let value = stream.next()?.ok()?;
    if !matches!(value, Value::Object(_) | Value::Array(_)) {
        return None;
    }
    let mut offset = stream.byte_offset().min(s.len());
    while offset < s.len() && !s.is_char_boundary(offset) {
        offset += 1;
    }
    let trailing_non_empty = s.get(offset..).is_some_and(|tail| !tail.trim().is_empty());
    Some((value, offset.max(1), trailing_non_empty))
}

fn extract_from_json_value(v: &Value, depth: u8) -> String {
    if depth > 8 {
        return String::new();
    }
    match v {
        Value::String(text) => {
            if depth == 0 {
                return String::new();
            }
            let s = text.trim();
            if s.is_empty() {
                return String::new();
            }
            if (s.starts_with('{') || s.starts_with('['))
                && let Some((parsed, _, false)) = decode_json_container(s)
            {
                let inner = extract_from_json_value(&parsed, depth + 1);
                if !inner.is_empty() {
                    return inner;
                }
            }
            s.to_string()
        }
        Value::Object(map) => {
            if let Some(err_obj) = map.get("error") {
                let msg = extract_from_json_value(err_obj, depth + 1);
                if !msg.is_empty() {
                    return msg;
                }
            }
            if let Some(msg_val) = map.get("message") {
                let msg = extract_from_json_value(msg_val, depth + 1);
                if !msg.is_empty() {
                    if msg == "Provider returned error"
                        && let Some(raw_meta) = map.get("metadata").and_then(|m| m.get("raw"))
                    {
                        let raw_msg = extract_from_json_value(raw_meta, depth + 1);
                        if !raw_msg.is_empty() {
                            return raw_msg;
                        }
                    }
                    return msg;
                }
            }
            for key in [
                "errors",
                "Message",
                "msg",
                "detail",
                "error_description",
                "title",
                "reason",
                "status",
            ] {
                if let Some(sub) = map.get(key) {
                    let msg = extract_from_json_value(sub, depth + 1);
                    if !msg.is_empty() {
                        return msg;
                    }
                }
            }
            String::new()
        }
        Value::Array(items) => {
            for item in items {
                // Avoid extracting scalar strings from plain-text bracket lists such as `["foo"]`.
                if depth == 0 && !matches!(item, Value::Object(_) | Value::Array(_)) {
                    continue;
                }
                let msg = extract_from_json_value(item, depth + 1);
                if !msg.is_empty() {
                    return msg;
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn extract_nested_provider_error_and_fallbacks() {
        let raw = r#"API error occurred: {"error":{"message":"Provider returned error","metadata":{"raw":"{\"error\":{\"message\":\"quota exceeded\"}}"}}}"#;
        assert_eq!(extract_error_message(raw), "quota exceeded");

        let errors_array = r#"{"errors":[{"message":"bad token"}]}"#;
        assert_eq!(extract_error_message(errors_array), "bad token");

        let empty_inner = r#"{"error":"[]"}"#;
        assert_eq!(extract_error_message(empty_inner), "[]");

        let unwrapped_str = r#"{"error":"upstream overloaded"}"#;
        assert_eq!(extract_error_message(unwrapped_str), "upstream overloaded");

        let unwrapped_arr = r#"{"error":["rate limit hit"]}"#;
        assert_eq!(extract_error_message(unwrapped_arr), "rate limit hit");

        assert_eq!(
            extract_error_message_from_value(&serde_json::json!("upstream overloaded")),
            "upstream overloaded"
        );
        assert_eq!(
            extract_error_message_from_value(&serde_json::json!(["rate limit hit"])),
            "rate limit hit"
        );
    }

    #[test]
    fn extract_preserves_prefix_and_plain_text() {
        assert_eq!(
            extract_error_message(r#"OpenRouter 429: {"error":{"detail":"slow down"}}"#),
            "OpenRouter 429: slow down"
        );
        assert_eq!(
            extract_error_message("plain connection reset"),
            "plain connection reset"
        );
        assert_eq!(
            extract_error_message("[warn] upstream timeout"),
            "[warn] upstream timeout"
        );
        assert_eq!(
            extract_error_message("expected items, got []"),
            "expected items, got []"
        );
        assert_eq!(extract_error_message("got {}"), "got {}");
        assert_eq!(extract_error_message("{}"), "{}");
        assert_eq!(
            extract_error_message(r#"invalid tag ["foo"] in field x"#),
            r#"invalid tag ["foo"] in field x"#
        );
        assert_eq!(
            extract_error_message(r#"HTTP 400: {"payload":{"detail":"inner"}}"#),
            r#"HTTP 400: {"payload":{"detail":"inner"}}"#
        );
        assert_eq!(
            extract_error_message(r#"HTTP 400: {"a":{"status":"ok"}} trailing"#),
            r#"HTTP 400: {"a":{"status":"ok"}} trailing"#
        );
        assert!(!ErrorKind::Internal.spec().retryable);
        let pathological = "{".repeat(100_000);
        let res = extract_error_message(&pathological);
        assert!(res.len() <= 64 * 1024);
    }

    #[test]
    fn http_status_mapping() {
        assert_eq!(
            ErrorKind::from_http_status(429).kind,
            ErrorKind::RateLimited
        );
        assert!(ErrorKind::from_http_status(429).retryable);
        assert!(!ErrorKind::from_http_status(400).retryable);
        assert!(ErrorKind::from_http_status(502).retryable);
        assert!(!ErrorKind::from_http_status(501).retryable);
        assert!(!ErrorKind::from_http_status(505).retryable);
        assert_eq!(ErrorKind::from_http_status(408).http_status, 504);
        assert!(ErrorKind::from_http_status(408).retryable);

        let err_401 =
            DomainError::new(ErrorKind::Forbidden, "bad upstream key").with_http_status(401);
        assert_eq!(err_401.upstream_status(), Some(401));
        assert_eq!(err_401.spec().http_status, 502);
        assert!(!err_401.spec().is_client);
        assert!(!err_401.spec().retryable);

        let err_501 =
            DomainError::new(ErrorKind::Unavailable, "not implemented").with_http_status(501);
        assert_eq!(err_501.upstream_status(), Some(501));
        assert_eq!(err_501.spec().http_status, 502);
        assert!(!err_501.spec().retryable);
    }

    #[test]
    fn deferred_i18n_renders_in_target_locale() {
        static TEST_TEXT: crate::i18n::LocaleTable<&'static str> = crate::i18n::LocaleTable {
            zh: &"未找到键 {key}",
            en: &"Key {key} not found",
        };
        let err = DomainError::i18n_tpl(
            ErrorKind::NotFound,
            |loc| *TEST_TEXT.get(loc),
            &[("key", "/fast")],
        );
        assert_eq!(err.render(Locale::Zh), "未找到键 /fast");
        assert_eq!(err.render(Locale::En), "Key /fast not found");
        assert_eq!(
            err.with_locale(Locale::En).user_message(),
            "Key /fast not found"
        );
    }

    #[test]
    fn internal_redacts_user_render_and_diagnostic_channel_separates_logs() {
        let internal = DomainError::internal("sqlite /secret/path/db failed");
        assert!(!internal.render(Locale::En).contains("/secret/path"));
        assert!(!internal.render(Locale::Zh).contains("/secret/path"));
        assert!(!internal.user_message().contains("/secret/path"));
        assert_eq!(internal.diagnostic(), "sqlite /secret/path/db failed");
        assert_eq!(internal.to_string(), "sqlite /secret/path/db failed");
        assert!(!internal.has_diagnostic());

        let diag = DomainError::unavailable("Storage temporarily unavailable")
            .with_diagnostic("open sqlite: SQLITE_CANTOPEN /data/rachibot.db");
        assert!(diag.has_diagnostic());
        assert_eq!(diag.user_message(), "Storage temporarily unavailable");
        assert!(diag.to_string().contains("SQLITE_CANTOPEN"));
        assert!(diag.diagnostic().contains("/data/rachibot.db"));
    }

    proptest! {
        #[test]
        fn extract_error_message_never_panics_on_arbitrary_utf8(raw in "\\PC{0,160}") {
            let _ = extract_error_message(&raw);
        }
    }
}
