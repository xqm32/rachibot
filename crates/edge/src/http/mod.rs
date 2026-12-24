//! Axum HTTP router, `FromRef` sub-state, tracing layer, security headers, and graceful startup.

pub mod command;
pub mod error;
pub mod webhooks;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{DefaultBodyLimit, FromRef, State};
use axum::http::{HeaderName, HeaderValue, Request as HttpRequest, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder as AutoConnBuilder;
use hyper_util::server::graceful::GracefulShutdown;
use rb_core::{DomainError, ErrorKind, Result};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tower_http::trace::TraceLayer;

use crate::http::command::handle_command;
use crate::http::error::HttpError;
use crate::http::webhooks::{handle_telegram_webhook, is_valid_bot_webhook_token};
use crate::telegram::TelegramBot;
use rb_engine::Engine;

const MAX_HTTP_BODY_BYTES: usize = 12 << 20; // 12 MiB
const MAX_CONCURRENT_COMMANDS: usize = 64;
const MAX_REQUEST_ID_LEN: usize = 128;
static X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

/// Shared Axum handler state with `FromRef` sub-state extractors.
#[derive(Clone)]
pub struct AppState {
    pub engine: Arc<Engine>,
    pub bot: Option<Arc<TelegramBot>>,
    pub command_sem: Arc<Semaphore>,
    pub accept_cancel: CancellationToken,
    pub hard_cancel: CancellationToken,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("has_telegram_bot", &self.bot.is_some())
            .finish_non_exhaustive()
    }
}

impl FromRef<AppState> for Arc<Engine> {
    fn from_ref(state: &AppState) -> Self {
        Arc::clone(&state.engine)
    }
}

impl FromRef<AppState> for Option<Arc<TelegramBot>> {
    fn from_ref(state: &AppState) -> Self {
        state.bot.clone()
    }
}

impl AppState {
    /// Builds [`AppState`] from a shared [`Engine`], attaching [`TelegramBot`] when configured.
    pub fn new(engine: Arc<Engine>) -> Self {
        Self::with_cancel(engine, CancellationToken::new())
    }

    /// Builds [`AppState`] with a parent graceful-shutdown token for long-lived streams.
    pub fn with_cancel(engine: Arc<Engine>, cancel: CancellationToken) -> Self {
        Self::with_drain_tokens(engine, cancel.clone(), cancel)
    }

    /// Builds [`AppState`] with distinct accept-stop and hard-cancellation tokens for two-phase drain.
    pub fn with_drain_tokens(
        engine: Arc<Engine>,
        accept_cancel: CancellationToken,
        hard_cancel: CancellationToken,
    ) -> Self {
        let bot = engine
            .config()
            .telegram
            .configured()
            .then(|| Arc::new(TelegramBot::new(Arc::clone(&engine))));
        Self {
            engine,
            bot,
            command_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_COMMANDS)),
            accept_cancel,
            hard_cancel,
        }
    }
}

fn redacted_http_uri(uri: &axum::http::Uri, bot_token: &str) -> String {
    let path = uri.path();
    if bot_token.is_empty() {
        return path.to_string();
    }
    if path.contains(bot_token) {
        return path.replace(bot_token, "<telegram-webhook>");
    }
    if path.contains('%') {
        let decoded = rb_core::media::percent_decode(path);
        if decoded.contains(bot_token) {
            return decoded.replace(bot_token, "<telegram-webhook>");
        }
    }
    path.to_string()
}

fn sanitize_or_generate_request_id(headers: &axum::http::HeaderMap) -> String {
    if let Some(raw) = headers.get(&X_REQUEST_ID).and_then(|v| v.to_str().ok()) {
        let trimmed = raw.trim();
        if !trimmed.is_empty()
            && trimmed.len() <= MAX_REQUEST_ID_LEN
            && trimmed.bytes().all(|b| (0x21..=0x7E).contains(&b))
        {
            return trimmed.to_string();
        }
    }
    rb_core::media::uuid_v7()
}

/// Builds the full Axum [`Router`] with `12 MiB` body limit, structured tracing (with secret token
/// redaction), `x-request-id` propagation, and `X-Content-Type-Options: nosniff`.
pub fn build_router(state: AppState) -> Router {
    let bot_token = state
        .engine
        .config()
        .telegram
        .bot_token
        .as_str()
        .trim()
        .to_string();
    let has_bot_route = state.bot.is_some() && is_valid_bot_webhook_token(&bot_token);
    let trace_token_mw: Arc<str> = Arc::from(bot_token.as_str());
    let trace_token = Arc::clone(&trace_token_mw);

    let mut router = Router::new()
        .route("/", get(handle_health).post(handle_command))
        .route("/healthz", get(handle_health))
        .route("/readyz", get(handle_ready));

    if has_bot_route {
        let path = format!("/{bot_token}");
        router = router.route(&path, post(handle_telegram_webhook));
    }

    let trace = TraceLayer::new_for_http()
        .make_span_with(move |req: &HttpRequest<axum::body::Body>| {
            if req.method() == axum::http::Method::GET
                && matches!(req.uri().path(), "/" | "/healthz" | "/readyz")
            {
                return tracing::Span::none();
            }
            let safe_path = redacted_http_uri(req.uri(), &trace_token);
            let span_name = format!("{} {safe_path}", req.method());
            let span = tracing::info_span!(
                "http_request",
                otel.name = %span_name,
                otel.kind = "server",
                otel.status_code = tracing::field::Empty,
                trace_id = tracing::field::Empty,
                request_id = tracing::field::Empty,
                http.request.method = %req.method(),
                url.path = %safe_path,
                version = ?req.version(),
                http.response.status_code = tracing::field::Empty,
            );
            if let Some(tid) = rb_infra::otel::set_parent_from_headers(&span, |k| {
                req.headers().get(k).and_then(|v| v.to_str().ok())
            })
            .or_else(|| rb_infra::otel::span_trace_id(&span))
            {
                span.record("trace_id", tid.as_str());
            }
            span
        })
        .on_response(
            |res: &Response, _latency: std::time::Duration, span: &tracing::Span| {
                let status = res.status().as_u16();
                span.record("http.response.status_code", status);
                if status >= 500 {
                    span.record("otel.status_code", "ERROR");
                }
            },
        )
        .on_failure(
            |_: tower_http::classify::ServerErrorsFailureClass,
             _: std::time::Duration,
             _: &tracing::Span| {},
        );

    router
        .layer(DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES))
        .layer(middleware::from_fn_with_state(
            trace_token_mw,
            access_log_and_nosniff_middleware,
        ))
        .layer(trace)
        .with_state(state)
}

async fn access_log_and_nosniff_middleware(
    State(trace_token): State<Arc<str>>,
    req: HttpRequest<axum::body::Body>,
    next: Next,
) -> Response {
    let method = req.method().clone();
    let safe_path = redacted_http_uri(req.uri(), &trace_token);
    let request_id = sanitize_or_generate_request_id(req.headers());
    tracing::Span::current().record("request_id", request_id.as_str());
    let is_health = method == axum::http::Method::GET
        && matches!(safe_path.as_str(), "/" | "/readyz" | "/healthz");
    let incoming_tid = if is_health {
        None
    } else {
        rb_infra::otel::extract_trace_id_from_headers(|k| {
            req.headers().get(k).and_then(|v| v.to_str().ok())
        })
    };
    let start = std::time::Instant::now();

    let mut resp = rb_infra::task::catch_unwind_logged("http request handler", next.run(req))
        .await
        .unwrap_or_else(|panic| {
            tracing::error!(method = %method, path = %safe_path, request_id = %request_id, panic, "http request handler panicked");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response()
        });
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Ok(hdr_val) = HeaderValue::from_str(&request_id) {
        resp.headers_mut().insert(X_REQUEST_ID.clone(), hdr_val);
    }

    let status = resp.status().as_u16();
    let latency_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let trace_id = rb_infra::otel::current_trace_id().or(incoming_tid);
    let tid = trace_id.as_deref().unwrap_or("");

    if status >= 500 {
        tracing::error!(
            method = %method,
            path = %safe_path,
            status,
            latency_ms,
            request_id = %request_id,
            trace_id = tid,
            "http request failed"
        );
    } else if status >= 400 {
        tracing::warn!(
            method = %method,
            path = %safe_path,
            status,
            latency_ms,
            request_id = %request_id,
            trace_id = tid,
            "http request rejected"
        );
    } else if is_health {
        tracing::debug!(
            method = %method,
            path = %safe_path,
            status,
            latency_ms,
            request_id = %request_id,
            trace_id = tid,
            "http health check"
        );
    } else {
        tracing::info!(
            method = %method,
            path = %safe_path,
            status,
            latency_ms,
            request_id = %request_id,
            trace_id = tid,
            "http request"
        );
    }
    resp
}

async fn handle_health() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "Hello rachibot",
    )
}

async fn handle_ready(
    State(state): State<AppState>,
) -> std::result::Result<impl IntoResponse, HttpError> {
    if state.accept_cancel.is_cancelled() {
        return Err(HttpError::service_unavailable("server shutting down"));
    }
    match state.engine.ready().await {
        Ok(()) => Ok((
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "ok",
        )),
        Err(err) => {
            tracing::warn!(error = %err, "readiness check failed");
            Err(HttpError::service_unavailable("storage unavailable"))
        }
    }
}

fn bind_socket_addr(
    addr: SocketAddr,
    dual_stack: bool,
) -> std::io::Result<tokio::net::TcpListener> {
    let domain = if addr.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let sock = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    let _ = sock.set_reuse_address(true);
    if addr.is_ipv6() && dual_stack {
        let _ = sock.set_only_v6(false);
    }
    sock.set_nonblocking(true)?;
    sock.bind(&SockAddr::from(addr))?;
    sock.listen(1024)?;
    let std_listener: std::net::TcpListener = sock.into();
    tokio::net::TcpListener::from_std(std_listener)
}

fn parse_bind_target(raw: &str, default_port: u16) -> std::result::Result<SocketAddr, String> {
    let trimmed = raw.trim();
    if let Ok(sa) = trimmed.parse::<SocketAddr>() {
        return Ok(sa);
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, default_port));
    }
    Err(format!("invalid BIND_ADDR `{trimmed}`"))
}

fn bind_listener(bind_addr: Option<&str>, port: u16) -> Result<tokio::net::TcpListener> {
    if let Some(raw) = bind_addr.map(str::trim).filter(|s| !s.is_empty()) {
        let addr = parse_bind_target(raw, port)
            .map_err(|msg| DomainError::new(ErrorKind::InvalidInput, msg))?;
        let dual_stack = addr.is_ipv6() && addr.ip().is_unspecified();
        return bind_socket_addr(addr, dual_stack).map_err(|e| {
            DomainError::wrap(ErrorKind::Unavailable, format!("bind {addr}: {e}"), e)
        });
    }
    let v6_any = SocketAddr::from(([0u16; 8], port));
    match bind_socket_addr(v6_any, true) {
        Ok(listener) => Ok(listener),
        Err(v6_err) => {
            let v4_any = SocketAddr::from(([0, 0, 0, 0], port));
            bind_socket_addr(v4_any, false).map_err(|v4_err| {
                DomainError::wrap(
                    ErrorKind::Unavailable,
                    format!("bind {v6_any} ({v6_err}) / {v4_any} ({v4_err})"),
                    v4_err,
                )
            })
        }
    }
}

/// Starts the Axum HTTP server on `BIND_ADDR` or dual-stack `[::]:<PORT>` (plus Discord Gateway
/// when configured) with graceful shutdown controlled by `cancel`.
pub async fn serve(engine: Arc<Engine>, cancel: CancellationToken) -> Result<()> {
    let (drain_budget, _) = engine.config().server.effective_shutdown_budget();
    serve_with_drain_budget(engine, cancel, drain_budget).await
}

/// Starts the Axum HTTP server with an explicit HTTP connection graceful-drain budget.
pub async fn serve_with_drain_budget(
    engine: Arc<Engine>,
    cancel: CancellationToken,
    drain_budget: Duration,
) -> Result<()> {
    let srv_cfg = &engine.config().server;
    let listener = bind_listener(srv_cfg.bind_addr.as_deref(), srv_cfg.port)?;
    let fallback_addr = SocketAddr::from(([0, 0, 0, 0], srv_cfg.port));
    let bound_addr = listener.local_addr().unwrap_or(fallback_addr);
    tracing::info!(addr = %bound_addr, "http server listening");

    serve_listener(listener, engine, cancel, drain_budget).await
}

const MAX_CONCURRENT_CONNS: usize = 512;

async fn serve_listener(
    listener: tokio::net::TcpListener,
    engine: Arc<Engine>,
    cancel: CancellationToken,
    drain_budget: Duration,
) -> Result<()> {
    let accept_cancel = cancel.child_token();
    let hard_cancel = CancellationToken::new();
    let state = AppState::with_drain_tokens(
        Arc::clone(&engine),
        accept_cancel.clone(),
        hard_cancel.clone(),
    );
    if let Some(bot) = state.bot.clone() {
        let tg_cancel = cancel.clone();
        crate::common::spawn_guarded(
            engine.tasks(),
            tracing::info_span!("telegram.warmup"),
            "telegram warmup task",
            async move {
                tokio::select! {
                    biased;
                    () = tg_cancel.cancelled() => {}
                    () = bot.warmup() => {}
                }
            },
        );
    }
    if engine.config().discord.configured() {
        let dc_bot = Arc::new(crate::discord::DiscordBot::new(Arc::clone(&engine)));
        let dc_cancel = cancel.clone();
        crate::common::spawn_guarded(
            engine.tasks(),
            tracing::Span::none(),
            "discord gateway task",
            async move {
                if let Err(err) = dc_bot.run_gateway(dc_cancel).await {
                    tracing::error!(error = %err, "discord gateway exited");
                }
            },
        );
    }
    let app = build_router(state);

    let mut conn_builder = AutoConnBuilder::new(TokioExecutor::new());
    conn_builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(65));
    conn_builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(Some(Duration::from_secs(30)))
        .keep_alive_timeout(Duration::from_secs(20));

    let graceful = GracefulShutdown::new();
    let mut conns = JoinSet::new();

    loop {
        while conns.try_join_next().is_some() {}
        if conns.len() >= MAX_CONCURRENT_CONNS {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                _ = conns.join_next() => {}
            }
            continue;
        }
        let accepted = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            res = listener.accept() => res,
        };
        match accepted {
            Ok((tcp, _)) => {
                let _ = tcp.set_nodelay(true);
                let svc_app = app.clone();
                let svc = hyper::service::service_fn(
                    move |req: hyper::Request<hyper::body::Incoming>| {
                        tower::ServiceExt::oneshot(svc_app.clone(), req.map(axum::body::Body::new))
                    },
                );
                let conn = conn_builder.serve_connection_with_upgrades(TokioIo::new(tcp), svc);
                let fut = graceful.watch(conn.into_owned());
                conns.spawn(async move {
                    let _ = rb_infra::task::catch_unwind_logged("http connection task", fut).await;
                });
            }
            Err(err) => {
                tracing::warn!(error = %err, "http accept error");
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    () = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
        }
    }

    accept_cancel.cancel();
    engine.runtime().active_memo_jobs.begin_drain();
    drop(listener);
    if !drain_budget.is_zero() {
        let _ = tokio::time::timeout(drain_budget, graceful.shutdown()).await;
    }
    hard_cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_millis(250), async {
        while conns.join_next().await.is_some() {}
    })
    .await;
    conns.abort_all();
    while conns.join_next().await.is_some() {}
    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::Method;
    use tower::ServiceExt;

    use super::*;
    use crate::testing::TestApp;
    use rb_infra::config::Secret;

    #[tokio::test]
    async fn health_ready_nosniff_and_bearer_auth() {
        let app = TestApp::with_config(|cfg| {
            cfg.server.api_token = Secret::from("top-secret");
        })
        .router();

        let health = app
            .clone()
            .oneshot(HttpRequest::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);
        assert_eq!(
            health.headers().get("X-Content-Type-Options").unwrap(),
            "nosniff"
        );

        let ready = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ready.status(), StatusCode::OK);

        let unauth = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"qq":"u1","msg":"ping"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            redacted_http_uri(&"/12345:SECRET?foo=bar".parse().unwrap(), "12345:SECRET"),
            "/<telegram-webhook>"
        );
        assert_eq!(
            redacted_http_uri(&"/readyz?debug=1".parse().unwrap(), "12345:SECRET"),
            "/readyz"
        );
        assert!(!is_valid_bot_webhook_token("readyz"));
        assert!(is_valid_bot_webhook_token("12345:ABC_def"));

        let ok = app
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/")
                    .header(header::AUTHORIZATION, "Bearer top-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"qq":"u1","msg":"ping"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let bytes = to_bytes(ok.into_body(), 4096).await.unwrap();
        assert_eq!(bytes.as_ref(), b"pong");
    }

    #[tokio::test]
    async fn json_urlencoded_multipart_sse_and_removed_memos_webhook_work() {
        let app = TestApp::new().router();

        // Form urlencoded JSON reply (snapshot)
        let form_resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("qq=u1&msg=snapshot&ref=quoted"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(form_resp.status(), StatusCode::OK);
        let form_body = to_bytes(form_resp.into_body(), 4096).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&form_body).unwrap();
        assert_eq!(parsed["ref"], "quoted");

        // Unsupported media type -> 415
        let bad_ct = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/")
                    .header(header::CONTENT_TYPE, "text/xml")
                    .body(Body::from("<req/>"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_ct.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

        // Multipart form-data command
        let mp_body = concat!(
            "--b123\r\n",
            "Content-Disposition: form-data; name=\"qq\"\r\n\r\n",
            "u1\r\n",
            "--b123\r\n",
            "Content-Disposition: form-data; name=\"msg\"\r\n\r\n",
            "echo hello multipart\r\n",
            "--b123--\r\n"
        );
        let mp_resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/")
                    .header(header::CONTENT_TYPE, "multipart/form-data; boundary=b123")
                    .body(Body::from(mp_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mp_resp.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(mp_resp.into_body(), 4096).await.unwrap().as_ref(),
            b"hello multipart"
        );

        // Curl SSE stream
        let sse_resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/")
                    .header(header::ACCEPT, "text/event-stream")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"qq":"u1","msg":"#.to_string() + r##""#en clear"}"##,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sse_resp.status(), StatusCode::OK);
        let ct = sse_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(ct.contains("text/event-stream"));
        let sse_body = String::from_utf8(
            to_bytes(sse_resp.into_body(), 16384)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(sse_body.contains("event: done"));
        assert!(sse_body.contains("No conversation memory to clear"));

        // Removed Memos webhook must return 404 Not Found
        let wh_removed = app
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/memos")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"activityType":"memos.memo.created"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wh_removed.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn redacted_http_uri_masks_raw_and_percent_encoded_bot_token() {
        let token = "123456:ABC_secret-99";
        let raw_uri: axum::http::Uri = "/123456:ABC_secret-99?foo=bar".parse().unwrap();
        assert_eq!(redacted_http_uri(&raw_uri, token), "/<telegram-webhook>");

        let encoded_uri: axum::http::Uri = "/123456%3AABC_secret-99".parse().unwrap();
        assert_eq!(
            redacted_http_uri(&encoded_uri, token),
            "/<telegram-webhook>"
        );
    }

    #[tokio::test]
    async fn http_panic_returns_500_with_nosniff_and_images_omit_caption() {
        use axum::body::Body;
        use axum::http::Method;
        use tower::ServiceExt;

        let panicking_router = Router::new()
            .route(
                "/panic",
                get(|| async {
                    panic!("simulated handler panic");
                    #[allow(
                        unreachable_code,
                        reason = "return type annotation for intentional panic handler in test"
                    )]
                    StatusCode::OK
                }),
            )
            .layer(middleware::from_fn_with_state(
                Arc::<str>::from(""),
                access_log_and_nosniff_middleware,
            ));

        let resp = panicking_router
            .oneshot(
                HttpRequest::builder()
                    .method(Method::GET)
                    .uri("/panic")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            resp.headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );

        let img_resp = crate::http::command::reply_to_http_response(
            rb_core::Reply::images(
                vec![
                    "https://cdn.example.com/1.png".to_string(),
                    "   ".to_string(),
                    "https://cdn.example.com/2.png".to_string(),
                ],
                "Caption text must not leak into X-Images body".to_string(),
            ),
            false,
        );
        assert_eq!(img_resp.status(), StatusCode::OK);
        assert_eq!(
            img_resp
                .headers()
                .get("X-Images")
                .and_then(|v| v.to_str().ok()),
            Some("2")
        );
        let body = axum::body::to_bytes(img_resp.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            body.as_ref(),
            b"https://cdn.example.com/1.png\nhttps://cdn.example.com/2.png"
        );

        let empty_img_resp = crate::http::command::reply_to_http_response(
            rb_core::Reply::images(vec![" ".to_string()], "fallback plain caption".to_string()),
            false,
        );
        assert_eq!(empty_img_resp.headers().get("X-Images"), None);
        let empty_body = axum::body::to_bytes(empty_img_resp.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(empty_body.as_ref(), b"fallback plain caption");

        let qq_md = crate::http::command::reply_to_http_response(
            rb_core::Reply::markdown("# Hi\n**bold**"),
            false,
        );
        assert_eq!(
            to_bytes(qq_md.into_body(), 1024).await.unwrap().as_ref(),
            "【Hi】\nbold".as_bytes()
        );
        let raw_md = crate::http::command::reply_to_http_response(
            rb_core::Reply::markdown("# Hi\n**bold**"),
            true,
        );
        assert_eq!(
            to_bytes(raw_md.into_body(), 1024).await.unwrap().as_ref(),
            b"# Hi\n**bold**"
        );
        let plain_md = crate::http::command::reply_to_http_response(
            rb_core::Reply::text("# Hi\n**bold**"),
            false,
        );
        assert_eq!(
            to_bytes(plain_md.into_body(), 1024).await.unwrap().as_ref(),
            b"# Hi\n**bold**"
        );
    }

    #[tokio::test]
    async fn internal_errors_redact_readyz_drains_and_telegram_webhook_checks_secret() {
        let http_err = HttpError::from(DomainError::internal("sqlite /secret/path/db failed"));
        let err_resp = http_err.into_response();
        assert_eq!(err_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let err_body = to_bytes(err_resp.into_body(), 4096).await.unwrap();
        let err_text = std::str::from_utf8(&err_body).unwrap();
        assert_eq!(err_text, "internal server error");
        assert!(!err_text.contains("/secret/path"));

        let cancel = CancellationToken::new();
        let app_fixture = TestApp::with_config(|cfg| {
            cfg.telegram.bot_token = Secret::from("999:TG_BOT");
            cfg.telegram.webhook_secret = Secret::from("hook-secret-42");
        });
        let router = app_fixture.router_with_cancel(cancel.clone());

        let missing_sec = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/999:TG_BOT")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"update_id":1}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_sec.status(), StatusCode::UNAUTHORIZED);

        let wrong_sec = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/999:TG_BOT")
                    .header("X-Telegram-Bot-Api-Secret-Token", "wrong-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"update_id":1}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_sec.status(), StatusCode::UNAUTHORIZED);

        let good_sec = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/999:TG_BOT")
                    .header("X-Telegram-Bot-Api-Secret-Token", "hook-secret-42")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"update_id":2}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(good_sec.status(), StatusCode::OK);

        cancel.cancel();
        let draining_ready = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(draining_ready.status(), StatusCode::SERVICE_UNAVAILABLE);

        let draining_cmd = router
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"qq":"u1","msg":"ping"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(draining_cmd.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn serve_listener_handles_real_http1_and_http2_tcp_requests_and_drains() {
        let app = TestApp::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let cancel = CancellationToken::new();

        let server = tokio::spawn(serve_listener(
            listener,
            Arc::clone(app.engine()),
            cancel.clone(),
            Duration::from_secs(2),
        ));

        let h1 = reqwest::Client::builder().http1_only().build().unwrap();
        let health = h1.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(health.status(), StatusCode::OK);
        assert_eq!(health.text().await.unwrap(), "Hello rachibot");

        let ready = h1.get(format!("{base}/readyz")).send().await.unwrap();
        assert_eq!(ready.status(), StatusCode::OK);
        assert_eq!(ready.text().await.unwrap(), "ok");

        let ping = h1
            .post(format!("{base}/"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(r#"{"qq":"u1","msg":"ping"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(ping.status(), StatusCode::OK);
        assert_eq!(ping.text().await.unwrap(), "pong");

        let h2 = reqwest::Client::builder()
            .http2_prior_knowledge()
            .build()
            .unwrap();
        let h2_health = h2.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(h2_health.status(), StatusCode::OK);
        assert_eq!(h2_health.text().await.unwrap(), "Hello rachibot");

        let h2_ready = h2.get(format!("{base}/readyz")).send().await.unwrap();
        assert_eq!(h2_ready.status(), StatusCode::OK);
        assert_eq!(h2_ready.text().await.unwrap(), "ok");

        drop(h1);
        drop(h2);
        cancel.cancel();
        let joined = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        assert!(joined.is_ok(), "serve_listener failed: {joined:?}");
    }

    #[tokio::test]
    async fn serve_listener_two_phase_drain_finishes_inflight_and_rejects_new() {
        use rb_infra::test_support::{MockHttpServer, MockResponse};

        let mock = MockHttpServer::spawn_sequence(vec![
            MockResponse::sse(
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"drained ok\"}]},\"finishReason\":\"STOP\"}]}\n\n",
            )
            .with_delay(Duration::from_millis(200)),
        ])
        .await
        .unwrap();
        let mock_url = mock.url().to_string();
        let app = TestApp::with_config(|cfg| {
            cfg.server.rate_limit_per_min = 60;
            cfg.providers.google_api_key = Secret::from("test-key");
            cfg.providers.gemini_base_url = mock_url;
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let cancel = CancellationToken::new();

        let server = tokio::spawn(serve_listener(
            listener,
            Arc::clone(app.engine()),
            cancel.clone(),
            Duration::from_secs(2),
        ));

        let client = reqwest::Client::builder().http1_only().build().unwrap();
        // Send an in-flight command on a dedicated keep-alive request, then trigger shutdown while it waits.
        let base_req = base.clone();
        let inflight_client = client.clone();
        let inflight = tokio::spawn(async move {
            inflight_client
                .post(format!("{base_req}/"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(r#"{"qq":"u1","msg":"/gemini/gemini-2.5-flash hi"}"#)
                .send()
                .await
        });

        // Wait until MockHttpServer has accepted the upstream request so we know POST / is in-flight.
        let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while mock.requests().is_empty() && tokio::time::Instant::now() < wait_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !mock.requests().is_empty(),
            "upstream request never arrived"
        );

        // Trigger graceful shutdown: accept stops, listener drops, in-flight drains cleanly.
        cancel.cancel();

        // Router directly backed by accept_cancel rejects new /readyz and POST / with 503.
        let drain_router = app.router_with_cancel(cancel.clone());
        let ready_503 = drain_router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ready_503.status(), StatusCode::SERVICE_UNAVAILABLE);
        let cmd_503 = drain_router
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"qq":"u1","msg":"ping"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cmd_503.status(), StatusCode::SERVICE_UNAVAILABLE);

        let inflight_resp = inflight.await.unwrap().unwrap();
        assert_eq!(inflight_resp.status(), StatusCode::OK);
        assert!(inflight_resp.text().await.unwrap().contains("drained ok"));
        drop(client);

        let joined = tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
        assert!(joined.is_ok(), "serve_listener failed: {joined:?}");
    }

    #[tokio::test]
    async fn healthz_request_id_sse_detached_and_error_redaction() {
        let app_fixture = TestApp::new();
        let router = app_fixture.router();

        // /healthz returns 200 and generates an x-request-id when omitted.
        let hz = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hz.status(), StatusCode::OK);
        let gen_id = hz
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_ne!(gen_id, "");

        // Valid incoming x-request-id is echoed back; invalid header falls back to generated ID.
        let echoed = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/healthz")
                    .header("x-request-id", "req-trace-abc123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            echoed
                .headers()
                .get("x-request-id")
                .and_then(|v| v.to_str().ok()),
            Some("req-trace-abc123")
        );
        let bad_hdr = router
            .oneshot(
                HttpRequest::builder()
                    .uri("/healthz")
                    .header("x-request-id", "bad id with spaces")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let fallback_id = bad_hdr
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(!fallback_id.is_empty() && fallback_id != "bad id with spaces");

        // SSE detached wire contract: {"type":"detached","text":"<memo_url>"}.
        // End-to-end detach + PATCH + shutdown is covered in rb_engine::race tests.
        let detached_json = command::to_json_line(&command::SseDone::Detached {
            text: "https://memo.example/memos/55",
        });
        assert_eq!(
            detached_json,
            r#"{"type":"detached","text":"https://memo.example/memos/55"}"#
        );

        // Diagnostic error redaction in HttpError.
        let diag_err = DomainError::unavailable("Storage temporarily unavailable")
            .with_diagnostic("sqlite SQLITE_CORRUPT /data/secret.db");
        let diag_resp = HttpError::from(diag_err).into_response();
        let diag_body = to_bytes(diag_resp.into_body(), 4096).await.unwrap();
        let diag_text = std::str::from_utf8(&diag_body).unwrap();
        assert!(!diag_text.contains("SQLITE_CORRUPT"));
        assert!(!diag_text.contains("/data/secret.db"));
    }
}
