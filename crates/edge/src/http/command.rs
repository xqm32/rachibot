//! `POST /` handler supporting QQ fixed protocol (text/JSON/`X-Images`/90s Memos race)
//! and `curl` Server-Sent Events (`Accept: text/event-stream`), built on Axum extractors.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{FromRequest, FromRequestParts, Multipart, Request as AxumRequest, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::StreamExt;
use rb_core::{Reply, Request, TurnEvent};
use serde::Serialize;

use crate::http::AppState;
use crate::http::error::HttpError;
use rb_engine::Engine;
use rb_infra::resolve_mime_type;

const PLAIN_UTF8: &str = "text/plain; charset=utf-8";
const JSON_UTF8: &str = "application/json; charset=utf-8";
const COMMAND_BODY_TIMEOUT: Duration = Duration::from_secs(30);

/// Constant-time shared-secret equality check over SHA-256 digests.
pub fn secret_equals(got: &str, want: &str) -> bool {
    rb_infra::http::secret_eq(got.as_bytes(), want.as_bytes())
}

/// Validates an optional `Authorization: Bearer <token>` header against `expected`.
pub fn authorize_bearer(headers: &HeaderMap, expected: &str) -> bool {
    if expected.is_empty() {
        return true;
    }
    let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Some(token) =
        rb_core::str_ext::strip_ascii_prefix_ignore_case(auth, "bearer ").map(str::trim)
    else {
        return false;
    };
    secret_equals(token, expected)
}

/// Axum `FromRequestParts` extractor enforcing `Authorization: Bearer <token>` before reading body.
#[derive(Debug, Clone, Copy)]
pub struct BearerAuth;

impl FromRequestParts<AppState> for BearerAuth {
    type Rejection = HttpError;

    fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> impl Future<Output = std::result::Result<Self, Self::Rejection>> + Send {
        std::future::ready(
            if authorize_bearer(
                &parts.headers,
                state.engine.config().server.api_token.as_str(),
            ) {
                Ok(Self)
            } else {
                Err(HttpError::unauthorized())
            },
        )
    }
}

/// Axum `FromRequestParts` extractor rejecting requests once graceful drain begins.
#[derive(Debug, Clone, Copy)]
pub struct NotDraining;

impl FromRequestParts<AppState> for NotDraining {
    type Rejection = HttpError;

    fn from_request_parts(
        _parts: &mut Parts,
        state: &AppState,
    ) -> impl Future<Output = std::result::Result<Self, Self::Rejection>> + Send {
        let res = if state.accept_cancel.is_cancelled() {
            Err(HttpError::service_unavailable("server shutting down"))
        } else {
            Ok(Self)
        };
        std::future::ready(res)
    }
}

/// Axum `FromRequestParts` extractor acquiring bounded concurrency permit before reading request body.
#[derive(Debug)]
pub struct CommandAdmission(pub tokio::sync::OwnedSemaphorePermit);

impl FromRequestParts<AppState> for CommandAdmission {
    type Rejection = HttpError;

    fn from_request_parts(
        _parts: &mut Parts,
        state: &AppState,
    ) -> impl Future<Output = std::result::Result<Self, Self::Rejection>> + Send {
        let res = state
            .command_sem
            .clone()
            .try_acquire_owned()
            .map(Self)
            .map_err(|_| HttpError::service_unavailable("too many concurrent requests"));
        std::future::ready(res)
    }
}

/// Axum `FromRequest` extractor decoding JSON, `application/x-www-form-urlencoded`, or
/// `multipart/form-data` command requests uniformly.
#[derive(Debug)]
pub struct CommandRequest(pub Request);

impl FromRequest<AppState> for CommandRequest {
    type Rejection = HttpError;

    async fn from_request(
        raw_req: AxumRequest,
        state: &AppState,
    ) -> std::result::Result<Self, Self::Rejection> {
        let ct = raw_req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim();
        let media_type = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        if media_type == "multipart/form-data" {
            let mut mp = Multipart::from_request(raw_req, state)
                .await
                .map_err(|e| HttpError::new(e.status(), "invalid multipart body"))?;
            let req = tokio::time::timeout(COMMAND_BODY_TIMEOUT, decode_multipart(&mut mp))
                .await
                .map_err(|_| {
                    HttpError::new(StatusCode::REQUEST_TIMEOUT, "request body read timeout")
                })??;
            return Ok(Self(req));
        }

        let bytes = tokio::time::timeout(COMMAND_BODY_TIMEOUT, Bytes::from_request(raw_req, state))
            .await
            .map_err(|_| HttpError::new(StatusCode::REQUEST_TIMEOUT, "request body read timeout"))?
            .map_err(|e| HttpError::new(e.status(), "invalid request body"))?;

        if media_type == "application/x-www-form-urlencoded" {
            return Ok(Self(decode_urlencoded(&bytes)));
        }

        if media_type.is_empty()
            || media_type == "application/json"
            || media_type.ends_with("+json")
        {
            return serde_json::from_slice::<Request>(&bytes)
                .map(Self)
                .map_err(|_| HttpError::bad_request("invalid request body"));
        }

        Err(HttpError::unsupported_media_type(
            "unsupported content type",
        ))
    }
}

const MAX_MULTIPART_FIELDS: usize = 32;
const MAX_MULTIPART_TEXT_BYTES: usize = 256 * 1024;

fn wants_sse(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"))
}

fn wants_markdown(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("text/markdown"))
}

/// Handles `POST /` across QQ fixed HTTP and `curl` SSE streams.
pub async fn handle_command(
    _auth: BearerAuth,
    _not_draining: NotDraining,
    CommandAdmission(permit): CommandAdmission,
    State(state): State<AppState>,
    headers: HeaderMap,
    CommandRequest(req): CommandRequest,
) -> std::result::Result<Response, HttpError> {
    if wants_sse(&headers) {
        return Ok(handle_sse(
            &state.engine,
            req,
            state.hard_cancel.clone(),
            permit,
        ));
    }

    let raw_md = wants_markdown(&headers);
    let _permit = permit;
    let reply = tokio::select! {
        biased;
        () = state.hard_cancel.cancelled() => {
            return Err(HttpError::service_unavailable("server shutting down"));
        }
        res = state.engine.execute(req) => res?,
    };
    Ok(reply_to_http_response(reply, raw_md))
}

pub(crate) fn reply_to_http_response(reply: Reply, raw_markdown: bool) -> Response {
    match reply {
        Reply::Json(val) => {
            let body = serde_json::to_vec(&val).unwrap_or_else(|_| b"{}".to_vec());
            (StatusCode::OK, [(header::CONTENT_TYPE, JSON_UTF8)], body).into_response()
        }
        Reply::Images { urls, text, .. } => {
            let mut resp_headers = HeaderMap::new();
            resp_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(PLAIN_UTF8));
            let valid_urls: Vec<&str> = urls
                .iter()
                .map(|u| u.trim())
                .filter(|u| !u.is_empty())
                .collect();
            if valid_urls.is_empty() {
                return (StatusCode::OK, resp_headers, text).into_response();
            }
            if let Ok(val) = HeaderValue::from_str(&valid_urls.len().to_string()) {
                resp_headers.insert("X-Images", val);
            }
            (StatusCode::OK, resp_headers, valid_urls.join("\n")).into_response()
        }
        Reply::Text { text, format, .. } => {
            let body = if !raw_markdown && format == rb_core::TextFormat::Markdown {
                crate::render::qq::format_for_qq(text.as_ref())
            } else {
                text.into_owned()
            };
            (StatusCode::OK, [(header::CONTENT_TYPE, PLAIN_UTF8)], body).into_response()
        }
    }
}

#[derive(Serialize)]
struct SseDelta<'a> {
    text: &'a str,
}

#[derive(Serialize)]
struct SseImage<'a> {
    url: &'a str,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum SseDone<'a> {
    Text { text: &'a str },
    Detached { text: &'a str },
    Json { value: &'a serde_json::Value },
    Images { urls: &'a [String], text: &'a str },
}

#[derive(Serialize)]
struct SseError<'a> {
    error: &'a str,
}

pub(super) fn to_json_line<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string())
}

struct SseCompletionLog {
    started: tokio::time::Instant,
    outcome: &'static str,
}

impl Drop for SseCompletionLog {
    fn drop(&mut self) {
        let duration_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if matches!(self.outcome, "error" | "shutdown") {
            tracing::warn!(duration_ms, outcome = self.outcome, "sse stream finished");
        } else {
            tracing::info!(duration_ms, outcome = self.outcome, "sse stream finished");
        }
    }
}

fn handle_sse(
    engine: &Arc<Engine>,
    req: Request,
    cancel: tokio_util::sync::CancellationToken,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Response {
    let raw_stream = engine.run_stream(req);
    let completion = SseCompletionLog {
        started: tokio::time::Instant::now(),
        outcome: "client_closed",
    };
    let stream = futures_util::stream::unfold(
        (raw_stream, cancel, permit, false, completion),
        |(mut inner, cancel, permit, terminated, mut completion)| async move {
            if terminated {
                return None;
            }
            let item = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    completion.outcome = "shutdown";
                    let ev = Event::default()
                        .event("error")
                        .data(to_json_line(&SseError {
                            error: "server shutting down",
                        }));
                    return Some((Ok::<Event, Infallible>(ev), (inner, cancel, permit, true, completion)));
                }
                next = inner.next() => next?,
            };
            let ev = match item {
                Ok(TurnEvent::Delta(ref text)) => Event::default()
                    .event("delta")
                    .data(to_json_line(&SseDelta { text })),
                Ok(TurnEvent::ImageUploaded(ref url)) => Event::default()
                    .event("images")
                    .data(to_json_line(&SseImage { url })),
                Ok(TurnEvent::Detached { ref memo_url }) => {
                    completion.outcome = "detached";
                    Event::default()
                        .event("done")
                        .data(to_json_line(&SseDone::Detached { text: memo_url }))
                }
                Ok(TurnEvent::Done(ref reply)) => {
                    completion.outcome = "done";
                    let payload = match reply.as_ref() {
                        Reply::Text { text, .. } => SseDone::Text {
                            text: text.as_ref(),
                        },
                        Reply::Json(value) => SseDone::Json { value },
                        Reply::Images { urls, text, .. } => SseDone::Images { urls, text },
                    };
                    Event::default().event("done").data(to_json_line(&payload))
                }
                Err(ref err) => {
                    completion.outcome = "error";
                    let err_msg: std::borrow::Cow<'_, str> = if err.kind()
                        == rb_core::ErrorKind::Internal
                    {
                        tracing::error!(error = %err, "internal error in SSE stream");
                        std::borrow::Cow::Borrowed("internal server error")
                    } else {
                        if err.has_diagnostic() {
                            tracing::warn!(error = %err, "diagnostic error redacted in SSE stream");
                        }
                        err.user_message()
                    };
                    Event::default()
                        .event("error")
                        .data(to_json_line(&SseError {
                            error: err_msg.as_ref(),
                        }))
                }
            };
            let next_terminated = matches!(
                item,
                Ok(TurnEvent::Done(_) | TurnEvent::Detached { .. }) | Err(_)
            );
            Some((
                Ok::<Event, Infallible>(ev),
                (inner, cancel, permit, next_terminated, completion),
            ))
        },
    );

    let sse = Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    );
    let mut resp = sse.into_response();
    resp.headers_mut()
        .insert("X-Accel-Buffering", HeaderValue::from_static("no"));
    resp
}

fn set_request_field(req: &mut Request, name: &str, val: String) {
    match name {
        "qq" if req.qq.is_empty() => req.qq = val,
        "user_name" | "nickname" if req.user_name.is_empty() => req.user_name = val,
        "group" if req.group.is_empty() => req.group = val,
        "msg" if req.msg.is_empty() => req.msg = val,
        "ref" if req.ref_text.is_empty() => req.ref_text = val,
        "ref_author" if req.ref_author.is_empty() => req.ref_author = val,
        "image" if req.image.is_empty() => req.image = val,
        _ => {}
    }
}

fn decode_urlencoded(bytes: &[u8]) -> Request {
    let mut req = Request::default();
    for (k, v) in url::form_urlencoded::parse(bytes) {
        set_request_field(&mut req, k.as_ref(), v.into_owned());
    }
    req
}

async fn decode_multipart(mp: &mut Multipart) -> std::result::Result<Request, HttpError> {
    let mut req = Request::default();
    let mut fields = 0usize;
    let mut text_bytes = 0usize;
    while let Some(field) = mp
        .next_field()
        .await
        .map_err(|e| HttpError::new(e.status(), "invalid multipart field"))?
    {
        fields += 1;
        if fields > MAX_MULTIPART_FIELDS {
            return Err(HttpError::bad_request("too many multipart fields"));
        }
        let Some(name) = field.name().map(str::to_string) else {
            continue;
        };
        let is_file = field.file_name().is_some_and(|f| !f.is_empty());
        let field_ct = field.content_type().map(str::to_string);
        let is_binary_ct = field_ct.as_deref().is_some_and(|ct| {
            let media = ct.split(';').next().unwrap_or("").trim();
            media
                .get(..6)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
                || media.eq_ignore_ascii_case("application/pdf")
                || media.eq_ignore_ascii_case("application/octet-stream")
        });
        let data = field
            .bytes()
            .await
            .map_err(|e| HttpError::new(e.status(), "read multipart field"))?;

        if name == "image" && (is_file || is_binary_ct) {
            if req.image_data.is_none() && !data.is_empty() {
                let declared = field_ct.as_deref().unwrap_or("");
                let mime = resolve_mime_type(declared, "application/octet-stream", &data);
                req.image_data = Some(data);
                req.image_mime = Some(mime);
            }
            continue;
        }
        text_bytes = text_bytes.saturating_add(data.len());
        if text_bytes > MAX_MULTIPART_TEXT_BYTES {
            return Err(HttpError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "multipart text fields too large",
            ));
        }
        set_request_field(&mut req, &name, String::from_utf8_lossy(&data).into_owned());
    }
    Ok(req)
}
