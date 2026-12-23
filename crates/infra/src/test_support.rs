//! Shared panic-free test helpers (`shared_http`, `test_runtime`, and [`MockHttpServer`]).

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rb_core::{DomainError, Result};
use rb_store::Db;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::Runtime;
use crate::config::Config;
use crate::http::HttpClients;

static SHARED_HTTP: OnceLock<std::result::Result<HttpClients, String>> = OnceLock::new();

/// Returns a process-shared [`HttpClients`] pool for tests so TLS root stores load once.
pub fn shared_http() -> Result<HttpClients> {
    match SHARED_HTTP.get_or_init(|| HttpClients::new().map_err(|e| e.to_string())) {
        Ok(http) => Ok(http.clone()),
        Err(msg) => Err(DomainError::internal(msg.clone())),
    }
}

/// Builds an in-memory [`Runtime`] reusing [`shared_http`].
pub fn test_runtime() -> Result<Arc<Runtime>> {
    runtime_with_config(Config::default())
}

/// Builds an in-memory [`Runtime`] with a customized [`Config`], reusing [`shared_http`].
pub fn runtime_with_config(cfg: Config) -> Result<Arc<Runtime>> {
    let db = Db::open_in_memory()?;
    let http = shared_http()?;
    Ok(Runtime::with_http(cfg, db, http))
}

/// Captured HTTP/1.1 request received by [`MockHttpServer`].
#[derive(Debug, Clone, Default)]
pub struct CapturedRequest {
    pub request_line: String,
    pub headers: String,
    pub body: String,
}

impl CapturedRequest {
    /// Returns the HTTP method token (e.g. `"GET"`, `"POST"`).
    #[must_use]
    pub fn method(&self) -> &str {
        self.request_line.split_whitespace().next().unwrap_or("")
    }

    /// Returns the request target path and query (e.g. `"/api/memos?x=1"`).
    #[must_use]
    pub fn path(&self) -> &str {
        self.request_line.split_whitespace().nth(1).unwrap_or("")
    }

    /// Returns lowercased header text containing a header name/value check.
    #[must_use]
    pub fn header_contains_ci(&self, needle: &str) -> bool {
        self.headers
            .to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase())
    }
}

/// Scripted HTTP/1.1 response emitted by [`MockHttpServer`].
#[derive(Debug, Clone)]
pub struct MockResponse {
    pub status: u16,
    pub reason: &'static str,
    pub content_type: &'static str,
    pub extra_headers: Vec<(String, String)>,
    pub body: String,
    pub delay: Duration,
}

impl MockResponse {
    /// `200 OK` JSON response.
    #[must_use]
    pub fn json(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type: "application/json",
            extra_headers: Vec::new(),
            body: body.into(),
            delay: Duration::ZERO,
        }
    }

    /// `200 OK` SSE response (`text/event-stream`).
    #[must_use]
    pub fn sse(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type: "text/event-stream",
            extra_headers: Vec::new(),
            body: body.into(),
            delay: Duration::ZERO,
        }
    }

    /// `200 OK` plain-text response.
    #[must_use]
    pub fn text(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type: "text/plain; charset=utf-8",
            extra_headers: Vec::new(),
            body: body.into(),
            delay: Duration::ZERO,
        }
    }

    /// Custom status code response.
    #[must_use]
    pub fn status(
        status: u16,
        reason: &'static str,
        content_type: &'static str,
        body: impl Into<String>,
    ) -> Self {
        Self {
            status,
            reason,
            content_type,
            extra_headers: Vec::new(),
            body: body.into(),
            delay: Duration::ZERO,
        }
    }

    /// Delays writing the response (useful for timeout/cancel/race tests).
    #[must_use]
    pub const fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// Appends a response header.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }
}

/// Reusable loopback HTTP/1.1 mock server replacing ad-hoc `TcpListener` boilerplate in tests.
pub struct MockHttpServer {
    url: String,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    notify: Arc<tokio::sync::Notify>,
    cancel_tx: tokio::sync::watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl std::fmt::Debug for MockHttpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockHttpServer")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl MockHttpServer {
    /// Spawns a server replaying `responses` in order (repeating the final response once exhausted).
    pub async fn spawn_sequence(responses: Vec<MockResponse>) -> Result<Self> {
        Self::spawn_handler(move |idx, _| {
            responses
                .get(idx)
                .or_else(|| responses.last())
                .cloned()
                .unwrap_or_else(|| MockResponse::text(""))
        })
        .await
    }

    /// Spawns a server delegating each incoming request to `handler` concurrently.
    pub async fn spawn_handler<F>(handler: F) -> Result<Self>
    where
        F: Fn(usize, &CapturedRequest) -> MockResponse + Send + Sync + 'static,
    {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| DomainError::internal(format!("bind mock server: {e}")))?;
        let addr = listener
            .local_addr()
            .map_err(|e| DomainError::internal(format!("mock local_addr: {e}")))?;
        let captured = Arc::new(Mutex::new(Vec::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
        let next_idx = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(handler);

        let captured_bg = Arc::clone(&captured);
        let notify_bg = Arc::clone(&notify);

        let task = tokio::spawn(async move {
            let mut children = Vec::new();
            loop {
                let accepted = tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => break,
                    res = listener.accept() => res,
                };
                let Ok((mut sock, _)) = accepted else {
                    break;
                };
                let handler_c = Arc::clone(&handler);
                let captured_c = Arc::clone(&captured_bg);
                let notify_c = Arc::clone(&notify_bg);
                let idx_c = Arc::clone(&next_idx);
                let mut child_cancel = cancel_rx.clone();
                children.retain(|h: &JoinHandle<()>| !h.is_finished());
                children.push(tokio::spawn(async move {
                    let req = read_http_request(&mut sock).await;
                    let idx = idx_c.fetch_add(1, Ordering::AcqRel);
                    let resp = handler_c(idx, &req);
                    if let Ok(mut guard) = captured_c.lock() {
                        guard.push(req);
                    }
                    notify_c.notify_waiters();
                    if !resp.delay.is_zero() {
                        tokio::select! {
                            biased;
                            _ = child_cancel.changed() => return,
                            () = tokio::time::sleep(resp.delay) => {}
                        }
                    }
                    let mut raw = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n",
                        resp.status,
                        resp.reason,
                        resp.content_type,
                        resp.body.len()
                    );
                    for (k, v) in &resp.extra_headers {
                        raw.push_str(k);
                        raw.push_str(": ");
                        raw.push_str(v);
                        raw.push_str("\r\n");
                    }
                    raw.push_str("Connection: close\r\n\r\n");
                    raw.push_str(&resp.body);
                    let _ = sock.write_all(raw.as_bytes()).await;
                }));
            }
            for child in children {
                child.abort();
            }
        });

        Ok(Self {
            url: format!("http://{addr}"),
            captured,
            notify,
            cancel_tx,
            task,
        })
    }

    /// Base loopback URL (`"http://127.0.0.1:<port>"`).
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Snapshot of all captured requests received so far.
    #[must_use]
    pub fn requests(&self) -> Vec<CapturedRequest> {
        self.captured.lock().map_or_default(|g| g.clone())
    }

    /// Waits until at least `count` requests have been captured or `timeout` elapses.
    pub async fn wait_for_requests(&self, count: usize, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.captured.lock().is_ok_and(|g| g.len() >= count) {
                return true;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            if tokio::time::timeout(deadline - now, notified)
                .await
                .is_err()
            {
                return self.captured.lock().is_ok_and(|g| g.len() >= count);
            }
        }
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        let _ = self.cancel_tx.send(true);
        self.task.abort();
    }
}

async fn read_http_request(sock: &mut TcpStream) -> CapturedRequest {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    let mut header_end: Option<usize> = None;
    let mut content_len = 0usize;

    while let Ok(n) = sock.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        if let Some(slice) = chunk.get(..n) {
            buf.extend_from_slice(slice);
        }
        if header_end.is_none()
            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
        {
            header_end = Some(pos + 4);
            let head = String::from_utf8_lossy(buf.get(..pos).unwrap_or(b""));
            content_len = head
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
        }
        if let Some(end) = header_end
            && buf.len() >= end.saturating_add(content_len)
        {
            break;
        }
        if buf.len() >= 1 << 20 {
            break;
        }
    }

    let end = header_end.unwrap_or(buf.len());
    let head_end = header_end.map_or(buf.len(), |e| e.saturating_sub(4));
    let head = String::from_utf8_lossy(buf.get(..head_end).unwrap_or(b"")).into_owned();
    let body = String::from_utf8_lossy(buf.get(end..).unwrap_or(b"")).into_owned();
    let (request_line, headers) = match head.split_once("\r\n") {
        Some((rl, rest)) => (rl.to_string(), rest.to_string()),
        None => (head, String::new()),
    };
    CapturedRequest {
        request_line,
        headers,
        body,
    }
}
