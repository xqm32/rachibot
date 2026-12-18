//! Runtime infrastructure: SSRF-safe HTTP pools, SQLite store, external clients, AI providers,
//! and bounded cancellable [`ChannelStream`].

pub mod clients;
pub mod db;
pub mod http;
pub mod otel;
pub mod providers;
pub mod stream;

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
pub use clients::{
    AliyunCredentials, CardRenderOutput, CardRenderer, MemosClient, ObjectInfo, S3Client, aliyun,
};
pub use db::AsyncDb;
use hmac::{Hmac, KeyInit, Mac};
pub use http::netguard;
pub use http::{
    DEFAULT_MAX_MEDIA_BYTES, HttpClients, build_otel_client, fetch_media_limited,
    read_bytes_limited, read_bytes_limited_for, resolve_mime_type,
};
use parking_lot::Mutex;
pub use providers::deepseek::{DeepSeekBalance, DeepSeekBalanceInfo, DeepSeekClient};
pub use providers::gemini::GeminiClient;
pub use providers::opencode::OpenCodeClient;
pub use providers::openrouter::OpenRouterClient;
pub use providers::{GenerateOutput, GenerateRequest, ProviderEvent, ProviderStream, Providers};
use rb_core::{Request, Result};
use rb_store::Db;
use sha2::Sha256;
pub use stream::{ChannelStream, STREAM_CHANNEL_CAPACITY};
use tokio::sync::watch;

use crate::config::Config;

type HmacSha256 = Hmac<Sha256>;

const SYS_NS: &str = "_sys";
const CALLBACK_SCOPE: &str = "callbacks";
const CALLBACK_KEY_NAME: &str = "callback_hmac_key";
const CALLBACK_DOMAIN_SEP: &[u8] = b"rb-cb-v1\0";

/// Tracks background detached Memos/AI jobs so graceful shutdown can drain them boundedly.
#[derive(Debug)]
pub struct ActiveMemoJobs {
    state: Mutex<(usize, bool)>,
    tx: watch::Sender<usize>,
}

impl Default for ActiveMemoJobs {
    fn default() -> Self {
        let (tx, _rx) = watch::channel(0usize);
        Self {
            state: Mutex::new((0, false)),
            tx,
        }
    }
}

impl ActiveMemoJobs {
    /// Creates an empty job registry.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Reserves a slot for a detached background job before spawning, returning `None` if draining.
    pub fn acquire(self: &Arc<Self>) -> Option<MemoJobGuard> {
        let mut st = self.state.lock();
        if st.1 {
            return None;
        }
        st.0 = st.0.saturating_add(1);
        let _ = self.tx.send(st.0);
        Some(MemoJobGuard {
            registry: Arc::clone(self),
        })
    }

    /// Stops accepting new detached jobs once graceful shutdown begins.
    pub fn begin_drain(&self) {
        let mut st = self.state.lock();
        st.1 = true;
    }

    /// Current active detached job count.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.state.lock().0
    }

    /// Waits until all reserved detached jobs have completed or been dropped.
    pub async fn wait_idle(&self) {
        let mut rx = self.tx.subscribe();
        let _ = rx.wait_for(|&n| n == 0).await;
    }
}

/// RAII guard decrementing [`ActiveMemoJobs`] on task completion, cancellation, or panic.
#[derive(Debug)]
pub struct MemoJobGuard {
    registry: Arc<ActiveMemoJobs>,
}

impl Drop for MemoJobGuard {
    fn drop(&mut self) {
        let mut st = self.registry.state.lock();
        st.0 = st.0.saturating_sub(1);
        let _ = self.registry.tx.send(st.0);
    }
}

/// Shared runtime service container reused across skills, engine, and edge delivery.
#[derive(Debug, Clone)]
pub struct Runtime {
    pub cfg: Arc<Config>,
    pub db: AsyncDb,
    pub http: HttpClients,
    pub s3: S3Client,
    pub logs_s3: S3Client,
    pub memos: MemosClient,
    pub cards: CardRenderer,
    pub providers: Providers,
    pub started_at: i64,
    pub active_memo_jobs: Arc<ActiveMemoJobs>,
    callback_hmac_key: [u8; 32],
}

fn generate_32_bytes() -> [u8; 32] {
    let mut key = [0u8; 32];
    for chunk in key.as_chunks_mut::<8>().0 {
        chunk.copy_from_slice(&rb_core::media::random_u64().to_le_bytes());
    }
    key
}

fn load_or_init_callback_key(db: &Db) -> Result<[u8; 32]> {
    let now = rb_core::time::now_unix_secs();
    db.raw_namespace(SYS_NS)
        .update_raw(CALLBACK_SCOPE, CALLBACK_KEY_NAME, now, None, |existing| {
            if let Some(raw) = existing
                && let Ok(bytes) = URL_SAFE_NO_PAD.decode(raw.trim())
                && let Ok(arr) = <[u8; 32]>::try_from(bytes.as_slice())
            {
                return Ok((None, arr));
            }
            let fresh = generate_32_bytes();
            let encoded = URL_SAFE_NO_PAD.encode(fresh);
            Ok((Some(Some(encoded)), fresh))
        })
}

impl Runtime {
    /// Builds the full shared runtime container with tuned HTTP pools and adapters.
    pub fn new(cfg: Config, db: Db) -> Result<Arc<Self>> {
        let http = HttpClients::new()?;
        Self::try_with_http(cfg, db, http)
    }

    /// Builds a shared [`Runtime`] using pre-constructed [`HttpClients`], returning any initialization error.
    pub fn try_with_http(cfg: Config, db: Db, http: HttpClients) -> Result<Arc<Self>> {
        let callback_hmac_key = load_or_init_callback_key(&db)?;
        Ok(Self::build_with_key(
            cfg,
            AsyncDb::new(db),
            http,
            callback_hmac_key,
        ))
    }

    /// Builds a shared [`Runtime`] using pre-constructed [`HttpClients`] (e.g., tests or custom pools).
    pub fn with_http(cfg: Config, db: Db, http: HttpClients) -> Arc<Self> {
        let callback_hmac_key = match load_or_init_callback_key(&db) {
            Ok(key) => key,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "failed to persist callback HMAC key; falling back to ephemeral process key"
                );
                generate_32_bytes()
            }
        };
        Self::build_with_key(cfg, AsyncDb::new(db), http, callback_hmac_key)
    }

    fn build_with_key(
        cfg: Config,
        db: AsyncDb,
        http: HttpClients,
        callback_hmac_key: [u8; 32],
    ) -> Arc<Self> {
        let cfg = Arc::new(cfg);
        let s3 = S3Client::new(cfg.s3.clone(), http.trusted.clone());
        let logs_s3 = S3Client::new(cfg.logs_s3.clone(), http.trusted.clone());
        let memos = MemosClient::new(
            &cfg.memos.url,
            cfg.memos.token.as_str(),
            http.trusted.clone(),
        );
        let cards = CardRenderer::new(
            &cfg.integrations.fuzzy_match_url,
            &cfg.integrations.cer,
            http.clone(),
        );
        let providers = Providers::from_config(&cfg, &http);
        Arc::new(Self {
            cfg,
            db,
            http,
            s3,
            logs_s3,
            memos,
            cards,
            providers,
            started_at: rb_core::time::now_unix_secs(),
            active_memo_jobs: ActiveMemoJobs::new(),
            callback_hmac_key,
        })
    }

    /// Computes an 11-character unpadded `Base64URL` truncated HMAC-SHA256 signature for button callbacks.
    #[must_use]
    pub fn sign_callback(&self, payload: &str) -> String {
        let Ok(mut mac) = HmacSha256::new_from_slice(&self.callback_hmac_key) else {
            return String::new();
        };
        mac.update(CALLBACK_DOMAIN_SEP);
        mac.update(payload.as_bytes());
        let tag = mac.finalize().into_bytes();
        let short = tag.get(..8).unwrap_or(tag.as_slice());
        URL_SAFE_NO_PAD.encode(short)
    }

    /// Verifies a truncated callback signature in constant time.
    #[must_use]
    pub fn verify_callback(&self, payload: &str, signature: &str) -> bool {
        if signature.len() != 11 {
            return false;
        }
        let expected = self.sign_callback(payload);
        !expected.is_empty() && http::constant_time_eq(expected.as_bytes(), signature.as_bytes())
    }

    /// Returns `true` if `req` is trusted local CLI or from a configured `ADMIN_USER_IDS` member.
    #[must_use]
    pub fn is_admin(&self, req: &Request) -> bool {
        req.trusted_cli || self.cfg.server.is_admin(&req.qq)
    }

    /// Returns `true` if `inv` is trusted local CLI or from a configured `ADMIN_USER_IDS` member.
    #[must_use]
    pub fn is_admin_inv(&self, inv: &rb_core::dsl::Invocation) -> bool {
        inv.trusted_cli || self.cfg.server.is_admin(&inv.qq)
    }

    /// Returns `true` when config-mutating commands are unrestricted (`ADMIN_USER_IDS` unset)
    /// or `inv` is trusted CLI / in `ADMIN_USER_IDS`.
    #[must_use]
    pub fn can_admin_mutate(&self, inv: &rb_core::dsl::Invocation) -> bool {
        inv.trusted_cli
            || self.cfg.server.admin_user_ids.is_empty()
            || self.cfg.server.is_admin(&inv.qq)
    }

    /// Returns `true` when `user_id` is configured in `ADMIN_USER_IDS`.
    #[must_use]
    pub fn is_admin_user(&self, user_id: &str) -> bool {
        self.cfg.server.is_admin(user_id)
    }

    /// Records a bot-created or detached Memos resource name in SQLite so `/links` / `/xm`
    /// can safely authenticate fetches even for non-admin callers.
    pub async fn record_bot_memo(&self, memo_name: &str) {
        let name = memo_name.trim().to_string();
        if name.is_empty() {
            return;
        }
        let now = rb_core::time::now_unix_secs();
        let expires = now.saturating_add(30 * 86_400);
        if let Err(err) = self
            .db
            .write(move |db| {
                db.raw_namespace("bot_memos")
                    .set("global", &name, "1", now, Some(expires))
            })
            .await
        {
            tracing::warn!(%err, memo = memo_name, "failed to record bot_memos entry");
        }
    }

    /// Reports whether `memo_name` was created/recorded by the bot.
    pub async fn is_bot_memo(&self, memo_name: &str) -> bool {
        let name = memo_name.trim().to_string();
        if name.is_empty() {
            return false;
        }
        let now = rb_core::time::now_unix_secs();
        self.db
            .read(move |db| {
                Ok(db
                    .raw_namespace("bot_memos")
                    .get("global", &name, now)?
                    .is_some())
            })
            .await
            .unwrap_or(false)
    }

    /// Returns `Aliyun` BSS credentials assembled from [`Config`].
    pub fn aliyun_credentials(&self) -> AliyunCredentials {
        AliyunCredentials {
            access_key_id: self.cfg.integrations.aliyun_access_key_id.clone(),
            access_key_secret: self.cfg.integrations.aliyun_access_key_secret.clone(),
            security_token: self.cfg.integrations.aliyun_security_token.clone(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn runtime_persists_hmac_key_and_active_memo_jobs_drains() {
        let db = Db::open_in_memory().unwrap();
        let rt1 = Runtime::new(Config::default(), db).unwrap();
        let sig1 = rt1.sign_callback("hr:v2:notes");
        assert_eq!(sig1.len(), 11);
        assert!(rt1.verify_callback("hr:v2:notes", &sig1));
        assert!(!rt1.verify_callback("hr:v2:other", &sig1));
        assert!(!rt1.verify_callback("hr:v2:notes", "tampered123"));

        let g1 = rt1.active_memo_jobs.acquire().unwrap();
        assert_eq!(rt1.active_memo_jobs.active_count(), 1);
        rt1.active_memo_jobs.begin_drain();
        assert!(rt1.active_memo_jobs.acquire().is_none());
        let reg = Arc::clone(&rt1.active_memo_jobs);
        let waiter = tokio::spawn(async move {
            reg.wait_idle().await;
        });
        drop(g1);
        tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
    }
}
