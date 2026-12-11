//! Memos (`POST /memos`) and Telegram (`POST /<bot_token>`) HTTP webhook handlers.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use rb_core::Request;
use serde::Deserialize;
use tracing::Instrument as _;

use crate::edge::http::AppState;
use crate::edge::http::command::{authorize_bearer, secret_equals};
use crate::edge::http::error::HttpError;
use crate::edge::telegram::TelegramBot;
use crate::edge::telegram::types::Update;
use crate::engine::Engine;

const PLAIN_UTF8: &str = "text/plain; charset=utf-8";
const JSON_UTF8: &str = "application/json; charset=utf-8";

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct MemosWebhookPayload {
    activity_type: String,
    creator: String,
    memo: MemosWebhookMemo,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct MemosWebhookMemo {
    name: String,
    content: String,
}

/// Validates that `token` is safe to register as an Axum HTTP webhook path segment.
pub fn is_valid_bot_webhook_token(token: &str) -> bool {
    !token.is_empty()
        && token != "memos"
        && !token.contains(['/', '{', '}'])
        && !token.chars().any(char::is_whitespace)
}

/// Handles Memos creation webhooks (`POST /memos`), commenting back AI replies asynchronously.
pub async fn handle_memos_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> std::result::Result<Response, HttpError> {
    let want = state.engine.config().memos.webhook_secret.as_str();
    if !want.is_empty() {
        let header_ok = headers
            .get("X-Memos-Secret")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|got| secret_equals(got.trim(), want));
        if !authorize_bearer(&headers, want) && !header_ok {
            return Err(HttpError::unauthorized());
        }
    }

    let Ok(payload) = serde_json::from_slice::<MemosWebhookPayload>(&body) else {
        return Err(HttpError::bad_request("invalid memos webhook payload"));
    };

    if payload.activity_type == "memos.memo.created"
        && let Some(stripped) = payload.memo.content.strip_prefix('/')
    {
        let dedup_key = if payload.memo.name.is_empty() {
            String::new()
        } else {
            format!("memos:{}", payload.memo.name)
        };
        if let Some(lease) = state.engine.guards().dedup.claim(&dedup_key) {
            let Ok(permit) = state.webhook_sem.clone().try_acquire_owned() else {
                return Err(HttpError::service_unavailable(
                    "too many concurrent webhook tasks",
                ));
            };

            let engine = Arc::clone(&state.engine);
            let msg = stripped.to_string();
            let creator = payload.creator;
            let memo_name = payload.memo.name;

            state.engine.tasks().spawn(
                async move {
                    let _permit = permit;
                    let res = engine
                        .execute(Request {
                            qq: creator,
                            msg,
                            ..Default::default()
                        })
                        .await;
                    let comment_text = match res {
                        Ok(reply) => reply.plain_text().into_owned(),
                        Err(err) => err.user_message().into_owned(),
                    };
                    if engine.runtime().memos.configured()
                        && !memo_name.is_empty()
                        && !comment_text.trim().is_empty()
                        && let Err(err) = engine
                            .runtime()
                            .memos
                            .create_comment(&memo_name, &comment_text)
                            .await
                    {
                        tracing::error!(memo = memo_name, %err, "memos webhook comment failed");
                    }
                    lease.commit();
                }
                .in_current_span(),
            );
        } else {
            state.engine.record_dedup_hit();
        }
    }

    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, JSON_UTF8)],
        r#"{"code":0}"#,
    )
        .into_response())
}

/// Handles Telegram Bot webhook updates (`POST /<bot_token>`).
pub async fn handle_telegram_webhook(
    State(engine): State<Arc<Engine>>,
    State(bot): State<Option<Arc<TelegramBot>>>,
    headers: HeaderMap,
    body: Bytes,
) -> std::result::Result<Response, HttpError> {
    let want_secret = engine.config().telegram.webhook_secret.as_str();
    if !want_secret.is_empty() {
        let got = headers
            .get("X-Telegram-Bot-Api-Secret-Token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !secret_equals(got, want_secret) {
            return Err(HttpError::unauthorized());
        }
    }

    let Ok(upd) = serde_json::from_slice::<Update>(&body) else {
        return Err(HttpError::bad_request("invalid telegram update"));
    };

    let Some(bot) = bot else {
        return Err(HttpError::service_unavailable("telegram bot unavailable"));
    };

    if !bot.try_handle_update(upd) {
        return Err(HttpError::service_unavailable(
            "too many concurrent webhook tasks",
        ));
    }

    Ok((StatusCode::OK, [(header::CONTENT_TYPE, PLAIN_UTF8)], "ok").into_response())
}
