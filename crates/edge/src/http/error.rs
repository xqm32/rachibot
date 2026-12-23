//! Centralized Axum HTTP error mapping for [`DomainError`] and request validation rejections.

use std::borrow::Cow;

use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use rb_core::{DomainError, ErrorKind};

const PLAIN_UTF8: &str = "text/plain; charset=utf-8";

/// Uniform HTTP error response convertible from [`DomainError`] or request extractor rejections.
#[derive(Debug, Clone)]
pub struct HttpError {
    status: StatusCode,
    message: Cow<'static, str>,
}

impl HttpError {
    /// Constructs an [`HttpError`] from a static status code and message.
    pub const fn new(status: StatusCode, message: &'static str) -> Self {
        Self {
            status,
            message: Cow::Borrowed(message),
        }
    }

    /// Returns HTTP `401 Unauthorized`.
    pub const fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized")
    }

    /// Returns HTTP `400 Bad Request` with a static diagnostic message.
    pub const fn bad_request(msg: &'static str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, msg)
    }

    /// Returns HTTP `415 Unsupported Media Type` with a static diagnostic message.
    pub const fn unsupported_media_type(msg: &'static str) -> Self {
        Self::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, msg)
    }

    /// Returns HTTP `503 Service Unavailable` with a static diagnostic message.
    pub const fn service_unavailable(msg: &'static str) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, msg)
    }
}

impl From<DomainError> for HttpError {
    fn from(err: DomainError) -> Self {
        if err.kind() == ErrorKind::Internal {
            tracing::error!(error = %err, "internal domain error mapped to HTTP 500");
            return Self {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: Cow::Borrowed("internal server error"),
            };
        }
        if err.has_diagnostic() {
            tracing::warn!(error = %err, "domain error diagnostic redacted from HTTP response");
        }
        let status = StatusCode::from_u16(err.spec().http_status)
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        Self {
            status,
            message: Cow::Owned(err.user_message().into_owned()),
        }
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        (
            self.status,
            [(header::CONTENT_TYPE, PLAIN_UTF8)],
            self.message,
        )
            .into_response()
    }
}
