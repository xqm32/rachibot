//! Telegram (`POST /<bot_token>`) HTTP webhook handler.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::edge::http::AppState;
use crate::edge::http::command::{NotDraining, secret_equals};
use crate::edge::http::error::HttpError;
use crate::edge::telegram::TelegramBot;
use crate::edge::telegram::types::Update;

const PLAIN_UTF8: &str = "text/plain; charset=utf-8";
const MAX_TELEGRAM_WEBHOOK_BYTES: usize = 512 * 1024;
const TELEGRAM_WEBHOOK_BODY_TIMEOUT: Duration = Duration::from_secs(30);

/// Axum `FromRequestParts` extractor validating `X-Telegram-Bot-Api-Secret-Token` before reading body.
#[derive(Debug, Clone, Copy)]
pub struct TelegramWebhookAuth;

impl FromRequestParts<AppState> for TelegramWebhookAuth {
    type Rejection = HttpError;

    fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> impl Future<Output = std::result::Result<Self, Self::Rejection>> + Send {
        let want_secret = state.engine.config().telegram.webhook_secret.as_str();
        let res = if want_secret.is_empty() {
            Ok(Self)
        } else {
            let got = parts
                .headers
                .get("X-Telegram-Bot-Api-Secret-Token")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if secret_equals(got, want_secret) {
                Ok(Self)
            } else {
                Err(HttpError::unauthorized())
            }
        };
        std::future::ready(res)
    }
}

/// Validates that `token` is safe to register as an Axum HTTP webhook path segment.
pub fn is_valid_bot_webhook_token(token: &str) -> bool {
    !token.is_empty()
        && token != "readyz"
        && !token.contains(['/', '{', '}'])
        && !token.chars().any(char::is_whitespace)
}

/// Handles Telegram Bot webhook updates (`POST /<bot_token>`).
pub async fn handle_telegram_webhook(
    _auth: TelegramWebhookAuth,
    _not_draining: NotDraining,
    State(bot): State<Option<Arc<TelegramBot>>>,
    body: Body,
) -> std::result::Result<Response, HttpError> {
    let Some(bot) = bot else {
        return Err(HttpError::service_unavailable("telegram bot unavailable"));
    };

    let raw = tokio::time::timeout(
        TELEGRAM_WEBHOOK_BODY_TIMEOUT,
        axum::body::to_bytes(body, MAX_TELEGRAM_WEBHOOK_BYTES),
    )
    .await
    .map_err(|_| HttpError::new(StatusCode::REQUEST_TIMEOUT, "webhook body read timeout"))?
    .map_err(|e| {
        if e.to_string().contains("length limit exceeded") {
            HttpError::new(StatusCode::PAYLOAD_TOO_LARGE, "telegram webhook too large")
        } else {
            HttpError::bad_request("invalid telegram webhook body")
        }
    })?;

    let Ok(upd) = serde_json::from_slice::<Update>(&raw) else {
        return Err(HttpError::bad_request("invalid telegram update"));
    };

    if !bot.try_handle_update(upd) {
        return Err(HttpError::service_unavailable(
            "too many concurrent webhook tasks",
        ));
    }

    Ok((StatusCode::OK, [(header::CONTENT_TYPE, PLAIN_UTF8)], "ok").into_response())
}
