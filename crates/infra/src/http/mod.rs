//! Shared dual HTTP client pools (`trusted` vs SSRF-hardened `public`) and bounded body helpers.

pub mod netguard;
pub mod tls;
pub use tls::{TlsInspection, inspect_public_tls};

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use netguard::{
    SafePublicResolver, is_blocked_fetch_error, safe_redirect_policy, validate_public_url,
};
use rb_core::error::extract_error_message;
use rb_core::media::{decode_data_url, normalize_mime, strip_data_url_prefix};
use rb_core::{DomainError, ErrorKind, Result};
use reqwest::Client;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq as _;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use url::Url;

rb_core::locale_text!(pub(crate) HTTP_TEXT (HttpText) => {
    missing_api_key: {
        zh: "未配置 {key}",
        en: "{key} is not set",
    },
    service_not_configured: {
        zh: "未配置 {service} 服务",
        en: "{service} is not configured",
    },
    upstream_timeout: {
        zh: "{service} 请求超时",
        en: "{service} request timed out",
    },
    upstream_transport: {
        zh: "{service} 网络请求失败: {err}",
        en: "{service} network error: {err}",
    },
    upstream_http_status: {
        zh: "{service} 请求失败（状态码 {status}）",
        en: "{service} failed (status {status})",
    },
    upstream_http_detail: {
        zh: "{service} 错误 ({status}): {detail}",
        en: "{service} error ({status}): {detail}",
    },
    upstream_decode_failed: {
        zh: "解析 {service} 响应失败: {err}",
        en: "Failed to decode {service} response: {err}",
    },
    upstream_request_failed: {
        zh: "{service} 请求失败",
        en: "{service} request failed",
    },
    upstream_empty_reply: {
        zh: "{service} 返回了空响应",
        en: "{service} returned an empty response",
    },
    upstream_truncated: {
        zh: "{service} 响应流被中断，内容可能不完整",
        en: "{service} stream was truncated before completion",
    },
    media_too_large: {
        zh: "媒体体积超过限制",
        en: "Media exceeds size limit",
    },
    media_total_too_large: {
        zh: "媒体总大小超过 25 MiB 限制",
        en: "Total media size exceeds 25 MiB limit",
    },
    media_read_failed: {
        zh: "读取媒体数据失败",
        en: "Failed to read media response",
    },
    media_fetch_failed: {
        zh: "下载媒体失败",
        en: "Failed to download media",
    },
    media_url_blocked: {
        zh: "媒体链接无效或被安全策略拦截",
        en: "Media URL is invalid or blocked",
    },
    media_url_expired: {
        zh: "媒体链接无效或已过期",
        en: "Media URL is invalid or expired",
    },
    media_data_invalid: {
        zh: "媒体数据格式无效",
        en: "Invalid media data URL",
    },
    media_url_invalid: {
        zh: "媒体链接无效",
        en: "Media URL is invalid",
    },
});

/// Returns a deferred-i18n error indicating an external service is not configured.
pub fn service_not_configured(service: &str) -> DomainError {
    DomainError::i18n_tpl(
        ErrorKind::Unavailable,
        |loc| HTTP_TEXT.get(loc).service_not_configured,
        &[("service", service)],
    )
}

/// Returns a deferred-i18n error indicating a required API key environment variable is missing.
pub(crate) fn missing_api_key(key: &str) -> DomainError {
    DomainError::i18n_tpl(
        ErrorKind::Unavailable,
        |loc| HTTP_TEXT.get(loc).missing_api_key,
        &[("key", key)],
    )
}

/// Default cumulative media byte limit (`25 MiB`).
pub const DEFAULT_MAX_MEDIA_BYTES: usize = 25 << 20;
/// Default total timeout for trusted HTTP requests (AI generation, streaming, uploads: 1 hour).
pub const DEFAULT_TRUSTED_TIMEOUT: Duration = Duration::from_secs(3600);
const CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CONCURRENT_MEDIA: usize = 4;
const MAX_CONCURRENT_LINKS: usize = 8;
const MAX_GITHUB_REDIRECTS: usize = 3;
const MAX_GITHUB_RESP_BYTES: usize = 4 << 20;

/// Pair of shared `reqwest` connection pools reused across the entire process.
#[derive(Debug, Clone)]
pub struct HttpClients {
    /// Pooled client for trusted APIs (AI providers, S3, Memos, Telegram, Aliyun, GitHub REST).
    pub trusted: Client,
    /// SSRF-hardened client for user-supplied URLs and untrusted public fetches.
    public: Client,
    /// Limits concurrent large media downloads and S3 uploads to cap peak memory.
    media_sem: Arc<Semaphore>,
    /// Limits concurrent public link fetches across turns.
    link_sem: Arc<Semaphore>,
}

impl HttpClients {
    /// Constructs the 2 always-on shared HTTP client pools with minimal connection & memory overhead.
    pub fn new() -> Result<Self> {
        let trusted = Client::builder()
            .tls_backend_preconfigured(shared_http_tls_config())
            .tcp_nodelay(true)
            .tcp_keepalive(Duration::from_secs(30))
            .pool_max_idle_per_host(2)
            .pool_idle_timeout(Duration::from_secs(20))
            .http2_keep_alive_interval(Duration::from_secs(30))
            .http2_keep_alive_timeout(Duration::from_secs(10))
            .http2_adaptive_window(true)
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(185))
            .timeout(DEFAULT_TRUSTED_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| {
                DomainError::wrap(
                    ErrorKind::Internal,
                    format!("build trusted http client: {e}"),
                    e,
                )
            })?;

        let public = Client::builder()
            .tls_backend_preconfigured(shared_http_tls_config())
            .tcp_nodelay(true)
            .tcp_keepalive(Duration::from_secs(30))
            .pool_max_idle_per_host(1)
            .pool_idle_timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(60))
            .no_proxy()
            .dns_resolver(Arc::new(SafePublicResolver))
            .redirect(safe_redirect_policy())
            .build()
            .map_err(|e| {
                DomainError::wrap(
                    ErrorKind::Internal,
                    format!("build public http client: {e}"),
                    e,
                )
            })?;

        Ok(Self {
            trusted,
            public,
            media_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_MEDIA)),
            link_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_LINKS)),
        })
    }

    /// Performs a bounded GET against `https://api.github.com` on the shared `trusted` pool,
    /// manually following up to 3 same-origin redirects (`https`, `api.github.com`, no custom port).
    pub async fn get_github_json<T: DeserializeOwned>(
        &self,
        raw_url: &str,
        token: &str,
    ) -> Result<T> {
        let mut current = Url::parse(raw_url).map_err(|_| {
            DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                HTTP_TEXT.get(loc).media_url_invalid
            })
        })?;
        for hop in 0..=MAX_GITHUB_REDIRECTS {
            let allowed = current.scheme() == "https"
                && current
                    .host_str()
                    .is_some_and(|h| h.eq_ignore_ascii_case("api.github.com"))
                && current.port().is_none()
                && current.username().is_empty()
                && current.password().is_none();
            if !allowed {
                return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                    HTTP_TEXT.get(loc).media_url_blocked
                }));
            }
            let mut req = self
                .trusted
                .get(current.clone())
                .timeout(Duration::from_secs(30))
                .header(reqwest::header::USER_AGENT, rb_core::APP_USER_AGENT)
                .header(reqwest::header::ACCEPT, "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28");
            if !token.trim().is_empty() {
                req = req.bearer_auth(token.trim());
            }
            let resp = req
                .send()
                .await
                .map_err(|e| map_transport_error("GitHub", &e))?;
            let status = resp.status();
            if status.is_redirection() && hop < MAX_GITHUB_REDIRECTS {
                let Some(loc) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                else {
                    return Err(map_http_status_error("GitHub", status.as_u16(), b""));
                };
                current = current.join(loc).map_err(|_| {
                    DomainError::i18n(ErrorKind::InvalidInput, |l| {
                        HTTP_TEXT.get(l).media_url_invalid
                    })
                })?;
                continue;
            }
            if !status.is_success() {
                let err_bytes = read_bytes_prefix(resp, MAX_ERROR_BODY_BYTES).await;
                return Err(map_http_status_error("GitHub", status.as_u16(), &err_bytes));
            }
            let bytes = read_bytes_limited_for("GitHub", resp, MAX_GITHUB_RESP_BYTES).await?;
            return serde_json::from_slice(&bytes).map_err(|e| map_decode_error("GitHub", e));
        }
        Err(DomainError::unavailable("GitHub redirect limit exceeded"))
    }

    /// Acquires a permit bounding concurrent large remote media downloads or S3 uploads.
    pub async fn acquire_media_permit(&self) -> Result<OwnedSemaphorePermit> {
        self.media_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| DomainError::unavailable("media semaphore closed"))
    }

    /// Acquires a permit bounding concurrent public link/page fetches.
    pub async fn acquire_link_permit(&self) -> Result<OwnedSemaphorePermit> {
        self.link_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| DomainError::unavailable("link semaphore closed"))
    }

    /// Validates an untrusted URL against SSRF rules and constructs a `GET` builder on the `public` pool.
    pub fn public_get(&self, raw_url: &str) -> Result<reqwest::RequestBuilder> {
        let parsed = Url::parse(raw_url).map_err(|_| {
            DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                HTTP_TEXT.get(loc).media_url_invalid
            })
        })?;
        self.public_get_url(parsed)
    }

    /// Validates a parsed untrusted URL against SSRF rules and constructs a `GET` builder on the `public` pool.
    pub fn public_get_url(&self, parsed: Url) -> Result<reqwest::RequestBuilder> {
        validate_public_url(&parsed).map_err(|_| {
            DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                HTTP_TEXT.get(loc).media_url_blocked
            })
        })?;
        Ok(self.public.get(parsed))
    }

    /// Validates an untrusted URL against SSRF rules and constructs a `POST` builder on the `public` pool.
    pub fn public_post(&self, raw_url: &str) -> Result<reqwest::RequestBuilder> {
        let parsed = Url::parse(raw_url).map_err(|_| {
            DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                HTTP_TEXT.get(loc).media_url_invalid
            })
        })?;
        self.public_post_url(parsed)
    }

    /// Validates a parsed untrusted URL against SSRF rules and constructs a `POST` builder on the `public` pool.
    pub fn public_post_url(&self, parsed: Url) -> Result<reqwest::RequestBuilder> {
        validate_public_url(&parsed).map_err(|_| {
            DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                HTTP_TEXT.get(loc).media_url_blocked
            })
        })?;
        Ok(self.public.post(parsed))
    }

    /// Validates an untrusted URL against SSRF rules and constructs a `POST` builder on
    /// the `public` pool with an explicit per-request timeout override.
    pub fn public_post_timeout(
        &self,
        raw_url: &str,
        timeout: Duration,
    ) -> Result<reqwest::RequestBuilder> {
        let parsed = Url::parse(raw_url).map_err(|_| {
            DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                HTTP_TEXT.get(loc).media_url_invalid
            })
        })?;
        self.public_post_url_timeout(parsed, timeout)
    }

    /// Validates a parsed untrusted URL against SSRF rules and constructs a `POST` builder on
    /// the `public` pool with an explicit per-request timeout override.
    pub fn public_post_url_timeout(
        &self,
        parsed: Url,
        timeout: Duration,
    ) -> Result<reqwest::RequestBuilder> {
        validate_public_url(&parsed).map_err(|_| {
            DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                HTTP_TEXT.get(loc).media_url_blocked
            })
        })?;
        Ok(self.public.post(parsed).timeout(timeout))
    }

    /// Builds a validated `HeaderMap` from string header pairs.
    fn build_header_map(headers: &[(&str, &str)]) -> Result<reqwest::header::HeaderMap> {
        let mut hdrs = reqwest::header::HeaderMap::new();
        for &(k, v) in headers {
            let name = reqwest::header::HeaderName::from_bytes(k.as_bytes())
                .map_err(|e| DomainError::internal(format!("invalid header name {k:?}: {e}")))?;
            let val = reqwest::header::HeaderValue::from_str(v)
                .map_err(|e| DomainError::internal(format!("invalid header value: {e}")))?;
            hdrs.insert(name, val);
        }
        Ok(hdrs)
    }

    /// Executes a bounded SSRF-validated GET returning raw response bytes.
    pub async fn public_get_bytes(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<Bytes> {
        let hdrs = Self::build_header_map(headers)?;
        let req = self.public_get(url)?.headers(hdrs).timeout(timeout);
        send_bytes("Upstream URL", req, max_bytes).await
    }

    /// Executes a bounded SSRF-validated GET and JSON-decodes `T`.
    pub async fn public_get_json<T: DeserializeOwned>(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<T> {
        let hdrs = Self::build_header_map(headers)?;
        let req = self.public_get(url)?.headers(hdrs).timeout(timeout);
        send_json("Upstream URL", req, max_bytes).await
    }

    /// Executes a bounded SSRF-validated POST and JSON-decodes `T`.
    pub async fn public_post_json<B: serde::Serialize, T: DeserializeOwned>(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&B>,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<T> {
        let hdrs = Self::build_header_map(headers)?;
        let mut req = self.public_post_timeout(url, timeout)?.headers(hdrs);
        if let Some(payload) = body {
            req = req.json(payload);
        }
        send_json("Upstream URL", req, max_bytes).await
    }

    /// Fetches an untrusted web page using the SSRF-guarded `public` pool and link semaphore,
    /// returning typed outcomes so callers can render surface-specific localized errors without
    /// depending on `reqwest`.
    pub async fn public_fetch_page(
        &self,
        parsed: Url,
        custom_ua: Option<&str>,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<PublicFetchOutcome> {
        let mut req = self.public_get_url(parsed)?.timeout(timeout);
        let _permit = self.acquire_link_permit().await?;
        if let Some(ua) = custom_ua {
            req = req.header(reqwest::header::USER_AGENT, ua);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                let clean = e.without_url();
                return Ok(PublicFetchOutcome::Transport(clean.to_string()));
            }
        };
        let status = resp.status();
        if !status.is_success() {
            return Ok(PublicFetchOutcome::HttpStatus(status.as_u16()));
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        match read_bytes_limited(resp, max_bytes).await {
            Ok(body) => Ok(PublicFetchOutcome::Ok(PublicPage { content_type, body })),
            Err(e) if e.kind() == ErrorKind::InvalidInput => Ok(PublicFetchOutcome::TooLarge),
            Err(e) => Ok(PublicFetchOutcome::Transport(e.to_string())),
        }
    }
}

/// Fetched public page payload returned by [`HttpClients::public_fetch_page`].
#[derive(Debug, Clone)]
pub struct PublicPage {
    pub content_type: String,
    pub body: Bytes,
}

/// Typed outcome returned by [`HttpClients::public_fetch_page`] so downstream crates do not
/// need a direct `reqwest` dependency.
#[derive(Debug)]
pub enum PublicFetchOutcome {
    Ok(PublicPage),
    HttpStatus(u16),
    TooLarge,
    Transport(String),
}

/// Builds a dedicated pooled HTTP client without a per-read idle timeout for long-running
/// upstream tasks (e.g., `OpenCode` wait endpoints), reusing the shared TLS configuration.
pub(crate) fn build_long_running_client(timeout: Duration) -> Result<Client> {
    Client::builder()
        .tls_backend_preconfigured(shared_http_tls_config())
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .pool_max_idle_per_host(1)
        .pool_idle_timeout(Duration::from_secs(20))
        .http2_keep_alive_interval(Duration::from_secs(30))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .http2_adaptive_window(true)
        .connect_timeout(Duration::from_secs(15))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| DomainError::unavailable(format!("build long-running http client: {e}")))
}

fn shared_root_store() -> &'static Arc<rustls::RootCertStore> {
    static ROOTS: OnceLock<Arc<rustls::RootCertStore>> = OnceLock::new();
    ROOTS.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Arc::new(roots)
    })
}

/// Returns a cached process-wide `WebPkiServerVerifier` backed by `webpki-roots` and `aws-lc-rs`.
pub fn shared_tls_verifier() -> Option<&'static Arc<rustls::client::WebPkiServerVerifier>> {
    static VERIFIER: OnceLock<Option<Arc<rustls::client::WebPkiServerVerifier>>> = OnceLock::new();
    VERIFIER
        .get_or_init(|| {
            let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
            rustls::client::WebPkiServerVerifier::builder_with_provider(
                Arc::clone(shared_root_store()),
                provider,
            )
            .build()
            .ok()
        })
        .as_ref()
}

/// Returns a process-wide `rustls::ClientConfig` populated with `webpki-roots` for TLS inspection
/// and Discord Gateway WebSocket connections.
pub fn shared_tls_config() -> &'static Arc<rustls::ClientConfig> {
    static TLS_CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    TLS_CFG.get_or_init(|| {
        let roots = shared_root_store().as_ref().clone();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut cfg = match rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
        {
            Ok(b) => b.with_root_certificates(roots).with_no_client_auth(),
            Err(_) => rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        };
        cfg.resumption = rustls::client::Resumption::in_memory_sessions(32);
        Arc::new(cfg)
    })
}

fn shared_http_tls_config() -> rustls::ClientConfig {
    let mut cfg = shared_tls_config().as_ref().clone();
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    cfg
}

fn sanitize_transport_error_message(raw: &str) -> String {
    let Some(url_pos) = raw.find(" for url (") else {
        return raw.to_string();
    };
    let prefix = raw.get(..url_pos).unwrap_or("");
    let after_open = raw.get(url_pos + " for url (".len()..).unwrap_or("");
    if let Some(sep_idx) = after_open.find("): ") {
        let tail = after_open.get(sep_idx + 1..).unwrap_or("");
        return format!("{prefix}{tail}");
    }
    if after_open.ends_with(')') {
        return prefix.to_string();
    }
    prefix.to_string()
}

/// Classifies a `reqwest` transport failure into a deferred-i18n [`DomainError`].
pub fn map_transport_error(service: &str, err: &reqwest::Error) -> DomainError {
    if err.is_timeout() {
        return DomainError::i18n_wrap(
            ErrorKind::Unavailable,
            |loc| HTTP_TEXT.get(loc).upstream_timeout,
            &[("service", service)],
            std::io::Error::other(sanitize_transport_error_message(&err.to_string())),
        );
    }
    let sanitized = {
        let raw_err = err.to_string();
        let stripped = sanitize_transport_error_message(&raw_err);
        if let Some(src) = std::error::Error::source(err) {
            let src_msg = src.to_string();
            if !src_msg.trim().is_empty() && !src_msg.contains(" for url (") {
                src_msg
            } else {
                stripped
            }
        } else {
            stripped
        }
    };
    let detail = extract_error_message(&sanitized);
    if detail.is_empty() {
        DomainError::i18n_wrap(
            ErrorKind::Unavailable,
            |loc| HTTP_TEXT.get(loc).upstream_request_failed,
            &[("service", service)],
            std::io::Error::other(sanitized),
        )
    } else {
        DomainError::i18n_wrap(
            ErrorKind::Unavailable,
            |loc| HTTP_TEXT.get(loc).upstream_transport,
            &[("service", service), ("err", detail.as_ref())],
            std::io::Error::other(sanitized.clone()),
        )
    }
}

/// Classifies an upstream non-2xx HTTP response body into a deferred-i18n [`DomainError`].
pub fn map_http_status_error(service: &str, status: u16, body: &[u8]) -> DomainError {
    let raw = String::from_utf8_lossy(body);
    let detail = extract_error_message(raw.trim());
    let status_str = status.to_string();
    let kind = ErrorKind::from_http_status(status).kind;
    let err = if detail.is_empty() {
        DomainError::i18n_tpl(
            kind,
            |loc| HTTP_TEXT.get(loc).upstream_http_status,
            &[("service", service), ("status", &status_str)],
        )
    } else {
        DomainError::i18n_tpl(
            kind,
            |loc| HTTP_TEXT.get(loc).upstream_http_detail,
            &[
                ("service", service),
                ("status", &status_str),
                ("detail", &detail),
            ],
        )
    };
    err.with_http_status(status)
}

/// Wraps an upstream decode/parse failure into a deferred-i18n [`DomainError`].
pub fn map_decode_error(
    service: &str,
    err: impl std::error::Error + Send + Sync + 'static,
) -> DomainError {
    let msg = err.to_string();
    DomainError::i18n_wrap(
        ErrorKind::Unavailable,
        |loc| HTTP_TEXT.get(loc).upstream_decode_failed,
        &[("service", service), ("err", &msg)],
        err,
    )
}

/// Executes `req`, bounds response bytes to `max_bytes`, and maps HTTP/transport errors uniformly.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Executes `req`, rejecting non-2xx responses with a localized error built from up to 64 KiB of body.
pub async fn send_raw(service: &str, req: reqwest::RequestBuilder) -> Result<reqwest::Response> {
    let resp = req
        .send()
        .await
        .map_err(|e| map_transport_error(service, &e))?;
    let status = resp.status();
    if !status.is_success() {
        let err_bytes = read_bytes_prefix(resp, MAX_ERROR_BODY_BYTES).await;
        return Err(map_http_status_error(service, status.as_u16(), &err_bytes));
    }
    Ok(resp)
}

/// Executes `req`, bounds response bytes to `max_bytes`, and maps HTTP/transport errors uniformly.
pub async fn send_bytes(
    service: &str,
    req: reqwest::RequestBuilder,
    max_bytes: usize,
) -> Result<Bytes> {
    send_bytes_with_idle(service, req, max_bytes, CHUNK_IDLE_TIMEOUT).await
}

/// Executes `req` with an explicit per-chunk idle timeout on the response body.
pub async fn send_bytes_with_idle(
    service: &str,
    req: reqwest::RequestBuilder,
    max_bytes: usize,
    idle_timeout: Duration,
) -> Result<Bytes> {
    let resp = send_raw(service, req).await?;
    read_bytes_limited_with_idle(service, resp, max_bytes, idle_timeout).await
}

/// Executes `req` via [`send_bytes`] and JSON-decodes `T` with unified error localization.
pub async fn send_json<T: DeserializeOwned>(
    service: &str,
    req: reqwest::RequestBuilder,
    max_bytes: usize,
) -> Result<T> {
    send_json_with_idle(service, req, max_bytes, CHUNK_IDLE_TIMEOUT).await
}

/// Executes `req` via [`send_bytes_with_idle`] and JSON-decodes `T` with unified error localization.
pub async fn send_json_with_idle<T: DeserializeOwned>(
    service: &str,
    req: reqwest::RequestBuilder,
    max_bytes: usize,
    idle_timeout: Duration,
) -> Result<T> {
    let bytes = send_bytes_with_idle(service, req, max_bytes, idle_timeout).await?;
    serde_json::from_slice(&bytes).map_err(|e| map_decode_error(service, e))
}

/// Streams up to `max_bytes` from `resp`, truncating cleanly instead of discarding large error bodies.
pub async fn read_bytes_prefix(resp: reqwest::Response, max_bytes: usize) -> Bytes {
    if max_bytes == 0 {
        return Bytes::new();
    }
    let hinted = resp
        .content_length()
        .and_then(|n| usize::try_from(n).ok())
        .map_or(0, |n| n.min(max_bytes).min(64 * 1024));
    let mut buf = BytesMut::with_capacity(hinted);
    let mut stream = resp.bytes_stream();
    while let Ok(Some(Ok(chunk))) = tokio::time::timeout(CHUNK_IDLE_TIMEOUT, stream.next()).await {
        let remaining = max_bytes.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        if let Some(slice) = chunk.get(..take) {
            buf.extend_from_slice(slice);
        }
        if buf.len() >= max_bytes {
            break;
        }
    }
    buf.freeze()
}

/// Streams a `reqwest::Response` body into `Bytes`, rejecting payloads exceeding `max_bytes`.
///
/// Zero-copy fast path returns single-chunk bodies without extra buffer allocation.
pub async fn read_bytes_limited(resp: reqwest::Response, max_bytes: usize) -> Result<Bytes> {
    read_bytes_limited_for("HTTP", resp, max_bytes).await
}

fn chunk_timeout_err(service: &str) -> DomainError {
    DomainError::i18n_tpl(
        ErrorKind::Unavailable,
        |loc| HTTP_TEXT.get(loc).upstream_timeout,
        &[("service", service)],
    )
}

/// Streams a `reqwest::Response` body into `Bytes` for `service`, rejecting payloads exceeding
/// `max_bytes` and localizing mid-body transport/timeout errors via [`map_transport_error`].
pub async fn read_bytes_limited_for(
    service: &str,
    resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Bytes> {
    read_bytes_limited_with_idle(service, resp, max_bytes, CHUNK_IDLE_TIMEOUT).await
}

/// Streams a `reqwest::Response` body into `Bytes` using an explicit per-chunk `idle_timeout`.
pub async fn read_bytes_limited_with_idle(
    service: &str,
    resp: reqwest::Response,
    max_bytes: usize,
    idle_timeout: Duration,
) -> Result<Bytes> {
    let hinted_len = resp.content_length();
    if let Some(len) = hinted_len
        && u64::try_from(max_bytes).is_ok_and(|limit| len > limit)
    {
        return Err(DomainError::bad_input(format!(
            "response body exceeds {max_bytes} bytes limit"
        )));
    }

    let mut stream = resp.bytes_stream();
    let Some(first_res) = tokio::time::timeout(idle_timeout, stream.next())
        .await
        .map_err(|_| chunk_timeout_err(service))?
    else {
        return Ok(Bytes::new());
    };
    let first = first_res.map_err(|e| map_transport_error(service, &e))?;
    if first.len() > max_bytes {
        return Err(DomainError::bad_input(format!(
            "response body exceeds {max_bytes} bytes limit"
        )));
    }

    let Some(second_res) = tokio::time::timeout(idle_timeout, stream.next())
        .await
        .map_err(|_| chunk_timeout_err(service))?
    else {
        return Ok(first);
    };
    let second = second_res.map_err(|e| map_transport_error(service, &e))?;
    if first.len().saturating_add(second.len()) > max_bytes {
        return Err(DomainError::bad_input(format!(
            "response body exceeds {max_bytes} bytes limit"
        )));
    }

    let pair_len = first.len().saturating_add(second.len());
    let initial_cap = hinted_len
        .and_then(|n| usize::try_from(n).ok())
        .map_or(pair_len, |n| n.min(max_bytes).min(256 * 1024).max(pair_len));
    let mut buf = BytesMut::with_capacity(initial_cap);
    buf.extend_from_slice(&first);
    buf.extend_from_slice(&second);
    while let Some(chunk) = tokio::time::timeout(idle_timeout, stream.next())
        .await
        .map_err(|_| chunk_timeout_err(service))?
    {
        let chunk = chunk.map_err(|e| map_transport_error(service, &e))?;
        let new_len = buf.len().saturating_add(chunk.len());
        if new_len > max_bytes {
            return Err(DomainError::bad_input(format!(
                "response body exceeds {max_bytes} bytes limit"
            )));
        }
        if new_len > buf.capacity() {
            let target = new_len.max(buf.capacity().saturating_mul(2).min(max_bytes));
            buf.reserve(target.saturating_sub(buf.len()));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf.freeze())
}

/// Fetches a media payload from an RFC 2397 `data:` URL or public HTTP(S) URL using [`HttpClients`].
pub async fn fetch_media_limited(
    http: &HttpClients,
    raw_url: &str,
    fallback_mime: &str,
    max_bytes: usize,
) -> Result<(Bytes, String)> {
    let limit = if max_bytes == 0 {
        DEFAULT_MAX_MEDIA_BYTES
    } else {
        max_bytes
    };

    if strip_data_url_prefix(raw_url).is_some() {
        let (data, declared_mime) = decode_data_url(raw_url, limit).map_err(|e| {
            if e.user_message().contains("exceeds") {
                DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                    HTTP_TEXT.get(loc).media_too_large
                })
            } else {
                DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                    HTTP_TEXT.get(loc).media_data_invalid
                })
            }
        })?;
        if data.is_empty() {
            return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                HTTP_TEXT.get(loc).media_data_invalid
            }));
        }
        let mime = resolve_mime_type(&declared_mime, fallback_mime, &data);
        return Ok((Bytes::from(data), mime));
    }

    let _media_permit = http.acquire_media_permit().await?;
    let resp = http.public_get(raw_url)?.send().await.map_err(|e| {
        if is_blocked_fetch_error(&e) {
            DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                HTTP_TEXT.get(loc).media_url_blocked
            })
        } else {
            DomainError::i18n(ErrorKind::Unavailable, |loc| {
                HTTP_TEXT.get(loc).media_fetch_failed
            })
        }
    })?;

    let status = resp.status();
    if !status.is_success() {
        if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::BAD_REQUEST {
            return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                HTTP_TEXT.get(loc).media_url_expired
            }));
        }
        return Err(DomainError::i18n(ErrorKind::Unavailable, |loc| {
            HTTP_TEXT.get(loc).media_fetch_failed
        }));
    }

    if let Some(len) = resp.content_length()
        && u64::try_from(limit).is_ok_and(|max| len > max)
    {
        return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
            HTTP_TEXT.get(loc).media_too_large
        }));
    }

    let header_ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let data = read_bytes_limited(resp, limit).await.map_err(|e| {
        if e.kind() == ErrorKind::InvalidInput {
            DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                HTTP_TEXT.get(loc).media_too_large
            })
        } else {
            DomainError::i18n(ErrorKind::Unavailable, |loc| {
                HTTP_TEXT.get(loc).media_read_failed
            })
        }
    })?;
    if data.is_empty() {
        return Err(DomainError::i18n(ErrorKind::Unavailable, |loc| {
            HTTP_TEXT.get(loc).media_fetch_failed
        }));
    }

    let mime = resolve_mime_type(&header_ct, fallback_mime, &data);
    Ok((data, mime))
}

/// Builds an isolated short-timeout HTTPS client for OpenTelemetry OTLP trace export.
pub(crate) fn build_otel_client() -> Result<Client> {
    Client::builder()
        .tls_backend_preconfigured(shared_http_tls_config())
        .tcp_nodelay(true)
        .pool_max_idle_per_host(1)
        .pool_idle_timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| DomainError::unavailable(format!("build otel http client: {e}")))
}

/// Zero-RNG constant-time secret comparison hashing both inputs with SHA-256 to eliminate
/// length oracles without CSPRNG syscalls.
#[must_use]
pub fn secret_eq(a: &[u8], b: &[u8]) -> bool {
    bool::from(Sha256::digest(a).ct_eq(&Sha256::digest(b)))
}

/// Computes exponential backoff with equal jitter clamped to `max`.
#[must_use]
pub fn retry_backoff_with_jitter(base: Duration, attempt: u32, max: Duration) -> Duration {
    let shift = attempt.min(16);
    let mult = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
    let capped = base.saturating_mul(mult).min(max);
    rb_core::media::jitter_duration(capped / 2, capped)
}

/// Resolves normalized MIME type from magic bytes first (when known), then HTTP header or fallback hint.
pub fn resolve_mime_type(header_ct: &str, fallback: &str, data: &[u8]) -> String {
    if !data.is_empty() {
        let magic = sniff_magic_mime(data);
        if magic != "application/octet-stream" {
            return magic.to_string();
        }
    }
    let ct = normalize_mime(header_ct);
    if is_usable_mime(&ct, fallback) {
        return ct;
    }
    if fallback.contains('/') {
        let fb = normalize_mime(fallback);
        if is_usable_mime(&fb, fallback) {
            return fb;
        }
    }
    "application/octet-stream".to_string()
}

fn is_usable_mime(ct: &str, fallback: &str) -> bool {
    let Some((major, minor)) = ct.split_once('/') else {
        return false;
    };
    if major.is_empty()
        || minor.is_empty()
        || ct == "application/octet-stream"
        || ct == "binary/octet-stream"
    {
        return false;
    }
    let fb_norm = normalize_mime(fallback);
    !((fallback.trim().eq_ignore_ascii_case("image") || fb_norm.starts_with("image/"))
        && !ct.starts_with("image/"))
}

fn starts_with_ascii_ci(bytes: &[u8], prefix: &[u8]) -> bool {
    bytes
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn is_svg_magic(data: &[u8]) -> bool {
    let mut s = data.get(..512).unwrap_or(data);
    if let Some(after_bom) = s.strip_prefix(b"\xef\xbb\xbf") {
        s = after_bom;
    }
    loop {
        s = s.trim_ascii_start();
        if s.starts_with(b"<!--") {
            let Some(rel) = s
                .get(4..)
                .and_then(|t| t.windows(3).position(|w| w == b"-->"))
            else {
                return false;
            };
            s = s.get(4 + rel + 3..).unwrap_or(b"");
        } else if s.starts_with(b"<?") {
            let Some(rel) = s
                .get(2..)
                .and_then(|t| t.windows(2).position(|w| w == b"?>"))
            else {
                return false;
            };
            s = s.get(2 + rel + 2..).unwrap_or(b"");
        } else if starts_with_ascii_ci(s, b"<!doctype") {
            let Some(rel) = s.iter().position(|&b| b == b'>') else {
                return false;
            };
            s = s.get(rel + 1..).unwrap_or(b"");
        } else {
            break;
        }
    }
    starts_with_ascii_ci(s, b"<svg")
        && s.get(4)
            .is_some_and(|&b| b.is_ascii_whitespace() || b == b'>' || b == b'/')
}

/// Lightweight magic-byte sniffer for common media formats.
pub fn sniff_magic_mime(data: &[u8]) -> &'static str {
    if data.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        "image/png"
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        "image/gif"
    } else if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        "image/webp"
    } else if data.starts_with(b"%PDF-") {
        "application/pdf"
    } else if is_svg_magic(data) {
        "image/svg+xml"
    } else {
        "application/octet-stream"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_sniffing_and_resolution() {
        assert_eq!(sniff_magic_mime(b"\x89PNG\r\n\x1a\nrest"), "image/png");
        assert_eq!(sniff_magic_mime(b"\xff\xd8\xff\xe0"), "image/jpeg");
        assert_eq!(sniff_magic_mime(b"RIFF1234WEBP"), "image/webp");
        assert_eq!(sniff_magic_mime(b"%PDF-1.7"), "application/pdf");
        assert_eq!(
            resolve_mime_type("application/octet-stream", "image", b"\x89PNG\r\n\x1a\n"),
            "image/png"
        );
        assert_eq!(
            resolve_mime_type("image/jpg; charset=utf-8", "", b""),
            "image/jpeg"
        );
    }

    #[tokio::test]
    async fn build_long_running_client_enforces_total_timeout() {
        use crate::test_support::{MockHttpServer, MockResponse};

        let ok_client = build_long_running_client(Duration::from_secs(2)).unwrap();
        let short_client = build_long_running_client(Duration::from_millis(60)).unwrap();

        let server = MockHttpServer::spawn_sequence(vec![
            MockResponse::text("ok").with_delay(Duration::from_millis(200)),
        ])
        .await
        .unwrap();

        let url = format!("{}/slow", server.url());
        let resp = ok_client.get(&url).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.text().await.unwrap(), "ok");

        let err = short_client.get(&url).send().await.unwrap_err();
        assert!(err.is_timeout(), "expected timeout error, got: {err}");
    }

    #[tokio::test]
    async fn mime_resolution_svg_sniffing_url_redaction_and_prefix_reading() {
        use crate::test_support::{MockHttpServer, MockResponse};

        assert_eq!(
            resolve_mime_type("unknown", "application/octet-stream", b"\x89PNG\r\n\x1a\n"),
            "image/png"
        );
        assert_eq!(
            resolve_mime_type("image/", "image", b"\x89PNG\r\n\x1a\n"),
            "image/png"
        );
        assert_eq!(
            resolve_mime_type("text/plain", "image/png", b"\x89PNG\r\n\x1a\n"),
            "image/png"
        );
        assert_eq!(
            sniff_magic_mime(b"\xef\xbb\xbf<?xml version=\"1.0\"?>\n<!-- c --><svg xmlns=\"http://www.w3.org/2000/svg\"/>"),
            "image/svg+xml"
        );
        assert_eq!(
            sanitize_transport_error_message(
                "error sending request for url (http://admin:secret@10.0.0.5:4096/api/session?tok=1): tcp connect error"
            ),
            "error sending request: tcp connect error"
        );

        let clients = crate::test_support::shared_http().unwrap();
        let err = fetch_media_limited(&clients, "data:image/png;base64,", "image", 1024)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);

        let srv = MockHttpServer::spawn_sequence(vec![MockResponse::status(
            502,
            "Bad Gateway",
            "text/plain",
            "A".repeat(100),
        )])
        .await
        .unwrap();
        let resp = clients
            .trusted
            .get(format!("{}/err", srv.url()))
            .send()
            .await
            .unwrap();
        let prefix = read_bytes_prefix(resp, 32).await;
        assert_eq!(prefix.len(), 32);
        assert!(prefix.iter().all(|&b| b == b'A'));
    }

    #[tokio::test]
    async fn public_post_timeout_enforces_ssrf_and_read_bytes_limited_for_localizes_timeouts() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let clients = crate::test_support::shared_http().unwrap();
        let blocked =
            clients.public_post_timeout("http://127.0.0.1:8080/hook", Duration::from_secs(300));
        assert_eq!(blocked.unwrap_err().kind(), ErrorKind::InvalidInput);
        assert!(
            clients
                .public_post_timeout("https://example.com/hook", Duration::from_secs(300))
                .is_ok()
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let _ = sock.read(&mut buf).await;
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nhello",
            )
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
        });

        let fast_timeout_client = reqwest::Client::builder()
            .read_timeout(Duration::from_millis(50))
            .build()
            .unwrap();
        let resp = fast_timeout_client
            .get(format!("http://{addr}/slow-body"))
            .send()
            .await
            .unwrap();
        let err = read_bytes_limited_for("DemoSvc", resp, 1024)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unavailable);
        let msg = err.render(rb_core::Locale::En);
        assert!(msg.contains("DemoSvc"), "unexpected message: {msg}");
        assert!(
            !msg.contains("read response stream"),
            "raw stream error should be mapped: {msg}"
        );
        srv.abort();
    }

    #[test]
    fn secret_eq_magic_first_mime_and_backoff_jitter() {
        assert!(secret_eq(b"secret-token", b"secret-token"));
        assert!(!secret_eq(b"secret-token", b"secret-tokeN"));
        assert!(!secret_eq(b"secret-token", b"short"));
        assert!(secret_eq(b"", b""));
        assert!(shared_tls_verifier().is_some());

        // Magic bytes override spoofed image headers (preventing SVG/PDF masquerading as PNG).
        assert_eq!(
            resolve_mime_type(
                "image/png",
                "image",
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"
            ),
            "image/svg+xml"
        );
        assert_eq!(
            resolve_mime_type("image/png", "image", b"%PDF-1.7\n"),
            "application/pdf"
        );
        assert_eq!(resolve_mime_type("image/png", "", b""), "image/png");

        let d = retry_backoff_with_jitter(Duration::from_secs(1), 2, Duration::from_secs(10));
        assert!((Duration::from_secs(2)..=Duration::from_secs(4)).contains(&d));
        let capped = retry_backoff_with_jitter(Duration::from_secs(1), 10, Duration::from_secs(5));
        assert!((Duration::from_millis(2500)..=Duration::from_secs(5)).contains(&capped));
        assert!(build_otel_client().is_ok());
    }
}
