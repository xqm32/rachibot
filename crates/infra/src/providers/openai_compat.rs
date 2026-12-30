//! Shared OpenAI-compatible `/chat/completions` helpers used by `DeepSeek` and `OpenRouter`.

use std::borrow::Cow;
use std::ops::ControlFlow;

use rb_core::{DomainError, ErrorKind, Part, Result, locale_text};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::http::{HTTP_TEXT, HttpClients, send_raw};
use crate::providers::ProviderEvent;
use crate::providers::transport::{CompletionUsage, StreamFinishGuard, format_upstream_error_obj};

locale_text!(TEXT (OpenAiCompatText) => {
    content_filtered: {
        zh: "{service} 响应被内容安全策略拦截",
        en: "{service} response blocked by content safety filter",
    },
});

pub(super) fn collect_system_prompt(instructions: &[String]) -> Option<Cow<'_, str>> {
    let mut single: Option<&str> = None;
    let mut joined: Option<String> = None;
    for inst in instructions {
        if inst.is_empty() {
            continue;
        }
        if let Some(buf) = joined.as_mut() {
            buf.push_str("\n\n");
            buf.push_str(inst);
        } else if let Some(first) = single {
            let mut buf = String::with_capacity(first.len() + 2 + inst.len());
            buf.push_str(first);
            buf.push_str("\n\n");
            buf.push_str(inst);
            joined = Some(buf);
        } else {
            single = Some(inst.as_str());
        }
    }
    if let Some(buf) = joined {
        Some(Cow::Owned(buf))
    } else {
        single.map(Cow::Borrowed)
    }
}

pub(super) fn join_text_parts(parts: &[Part]) -> Cow<'_, str> {
    if let [Part::Text(single)] = parts {
        return Cow::Borrowed(single.as_ref());
    }
    let mut combined = String::new();
    for part in parts {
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
}

pub(super) struct OpenAiTextChunk {
    pub(super) model: String,
    pub(super) error: Option<Value>,
    pub(super) finish_reason: Option<String>,
    pub(super) content: Option<String>,
    pub(super) refusal: Option<String>,
}

pub(super) async fn emit_openai_text_and_usage(
    service: &'static str,
    chunk: OpenAiTextChunk,
    tx: &mpsc::Sender<Result<ProviderEvent>>,
    last_model: &mut String,
    guard: &mut StreamFinishGuard,
) -> ControlFlow<Option<DomainError>> {
    if !chunk.model.is_empty() {
        *last_model = chunk.model;
    }
    if let Some(err_obj) = chunk.error {
        return ControlFlow::Break(Some(format_upstream_error_obj(service, &err_obj)));
    }
    if let Some(reason) = chunk.finish_reason.as_deref() {
        if !reason.trim().is_empty() {
            guard.record_terminal();
        }
        if let Some(err) = classify_finish_reason(service, reason) {
            guard.record_safety_block(err);
        }
    }
    if let Some(text) = chunk.content
        && !text.is_empty()
    {
        guard.record_text(&text);
        if tx.send(Ok(ProviderEvent::Delta(text))).await.is_err() {
            return ControlFlow::Break(None);
        }
    }
    if let Some(text) = chunk.refusal
        && !text.is_empty()
    {
        guard.record_text(&text);
        if tx.send(Ok(ProviderEvent::Delta(text))).await.is_err() {
            return ControlFlow::Break(None);
        }
    }
    ControlFlow::Continue(())
}

pub(super) async fn emit_usage_if_present(
    usage: Option<CompletionUsage>,
    tx: &mpsc::Sender<Result<ProviderEvent>>,
) -> ControlFlow<Option<DomainError>> {
    if let Some(u) = usage
        && tx
            .send(Ok(ProviderEvent::Usage(u.into_domain())))
            .await
            .is_err()
    {
        return ControlFlow::Break(None);
    }
    ControlFlow::Continue(())
}

pub(super) fn content_filtered_error(service: &'static str) -> DomainError {
    DomainError::i18n_tpl(
        ErrorKind::InvalidInput,
        |loc| TEXT.get(loc).content_filtered,
        &[("service", service)],
    )
}

pub(super) fn upstream_empty_reply(service: &'static str) -> DomainError {
    DomainError::i18n_tpl(
        ErrorKind::Unavailable,
        |loc| HTTP_TEXT.get(loc).upstream_empty_reply,
        &[("service", service)],
    )
}

pub(super) fn upstream_request_failed(service: &'static str) -> DomainError {
    DomainError::i18n_tpl(
        ErrorKind::Unavailable,
        |loc| HTTP_TEXT.get(loc).upstream_request_failed,
        &[("service", service)],
    )
}

pub(super) fn classify_finish_reason(service: &'static str, reason: &str) -> Option<DomainError> {
    if reason.eq_ignore_ascii_case("content_filter") {
        Some(content_filtered_error(service))
    } else if reason.eq_ignore_ascii_case("error") {
        Some(upstream_request_failed(service))
    } else {
        None
    }
}

pub(super) fn resolve_model_id(parsed_model: String, fallback: &str) -> String {
    if parsed_model.is_empty() {
        fallback.to_string()
    } else {
        parsed_model
    }
}

pub(super) async fn post_chat_completions(
    http: &HttpClients,
    base_url: &str,
    api_key: &str,
    service: &'static str,
    req_bytes: Vec<u8>,
) -> Result<reqwest::Response> {
    let url = format!("{base_url}/chat/completions");
    send_raw(
        service,
        http.trusted
            .post(&url)
            .bearer_auth(api_key.trim())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(req_bytes),
    )
    .await
}

#[derive(Deserialize, Default)]
#[serde(default, bound(deserialize = "M: Default + Deserialize<'de>"))]
pub(super) struct ChatCompletionResponse<M> {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) model: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) choices: Vec<ChatChoice<M>>,
    pub(super) usage: Option<CompletionUsage>,
    pub(super) error: Option<Value>,
}

#[derive(Deserialize, Default)]
#[serde(default, bound(deserialize = "M: Default + Deserialize<'de>"))]
pub(super) struct ChatChoice<M> {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) message: M,
    pub(super) finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, bound(deserialize = "D: Default + Deserialize<'de>"))]
pub(super) struct ChatStreamChunk<D> {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) model: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) choices: Vec<ChatStreamChoice<D>>,
    pub(super) usage: Option<CompletionUsage>,
    pub(super) error: Option<Value>,
}

#[derive(Deserialize, Default)]
#[serde(default, bound(deserialize = "D: Default + Deserialize<'de>"))]
pub(super) struct ChatStreamChoice<D> {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    pub(super) delta: D,
    pub(super) finish_reason: Option<String>,
}

/// Validates envelope error, extracts the first choice, and rejects error/safety finish reasons.
pub(super) fn unwrap_first_choice<M>(
    service: &'static str,
    resp: ChatCompletionResponse<M>,
    fallback_model: &str,
) -> Result<(M, String, Option<CompletionUsage>)> {
    if let Some(err_obj) = resp.error {
        return Err(format_upstream_error_obj(service, &err_obj));
    }
    let Some(choice) = resp.choices.into_iter().next() else {
        return Err(upstream_empty_reply(service));
    };
    if let Some(reason) = choice.finish_reason.as_deref()
        && let Some(err) = classify_finish_reason(service, reason)
    {
        return Err(err);
    }
    Ok((
        choice.message,
        resolve_model_id(resp.model, fallback_model),
        resp.usage,
    ))
}

pub(super) fn finalize_completion_text(
    service: &'static str,
    mut text: String,
    refusal: Option<String>,
    has_images: bool,
) -> Result<String> {
    if text.is_empty()
        && let Some(r) = refusal
    {
        text = r;
    }
    if text.trim().is_empty() && !has_images {
        return Err(upstream_empty_reply(service));
    }
    Ok(text)
}
