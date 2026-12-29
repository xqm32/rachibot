//! Runtime infrastructure: SSRF-safe HTTP pools, SQLite store, external clients, AI providers,
//! and bounded cancellable [`ChannelStream`].

pub mod clients;
pub mod config;
pub mod db;
pub mod http;
pub mod otel;
pub mod providers;
pub mod stream;
pub mod task;
pub mod telemetry;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

use std::collections::VecDeque;
use std::sync::Arc;

pub use clients::{
    AliyunCredentials, CardRenderOutput, CardRenderer, MemosClient, ObjectInfo, S3Client, aliyun,
};
pub use db::AsyncDb;
pub use http::netguard;
pub use http::{
    DEFAULT_MAX_MEDIA_BYTES, HttpClients, PublicFetchOutcome, PublicPage, fetch_media_limited,
    read_bytes_limited, read_bytes_limited_for, resolve_mime_type, secret_eq, shared_tls_verifier,
};
use parking_lot::Mutex;
pub use providers::deepseek::{DeepSeekBalance, DeepSeekBalanceInfo, DeepSeekClient};
pub use providers::gemini::GeminiClient;
pub use providers::opencode::OpenCodeClient;
pub use providers::openrouter::OpenRouterClient;
pub use providers::{GenerateOutput, GenerateRequest, ProviderEvent, ProviderStream, Providers};
use rb_core::{Request, Result};
use rb_store::Db;
pub use stream::{ChannelStream, STREAM_CHANNEL_CAPACITY};
pub use telemetry::{DailyUsageRollup, UsageSummary, UsageTelemetry};
use tokio::sync::watch;

use crate::config::Config;

const BOT_MEMOS_RING_CAP: usize = 256;

/// Tracks background detached Memos/AI jobs so graceful shutdown can drain them boundedly.
#[derive(Debug)]
pub struct ActiveMemoJobs {
    state: Mutex<(usize, bool)>,
    tx: watch::Sender<usize>,
    drain_tx: watch::Sender<bool>,
}

impl Default for ActiveMemoJobs {
    fn default() -> Self {
        let (tx, _rx) = watch::channel(0usize);
        let (drain_tx, _drain_rx) = watch::channel(false);
        Self {
            state: Mutex::new((0, false)),
            tx,
            drain_tx,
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
        let _ = self.drain_tx.send(true);
    }

    /// Returns `true` once graceful shutdown draining has started.
    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.state.lock().1
    }

    /// Resolves once graceful shutdown draining has started.
    pub async fn wait_draining(&self) {
        let mut rx = self.drain_tx.subscribe();
        let _ = rx.wait_for(|&draining| draining).await;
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
    pub telemetry: Arc<UsageTelemetry>,
    bot_memos: Arc<Mutex<VecDeque<String>>>,
}

impl Runtime {
    /// Builds the full shared runtime container with tuned HTTP pools and adapters.
    pub fn new(cfg: Config, db: Db) -> Result<Arc<Self>> {
        let http = HttpClients::new()?;
        Ok(Self::with_http(cfg, db, http))
    }

    /// Builds a shared [`Runtime`] using pre-constructed [`HttpClients`].
    pub fn with_http(cfg: Config, db: Db, http: HttpClients) -> Arc<Self> {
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
            db: AsyncDb::new(db),
            http,
            s3,
            logs_s3,
            memos,
            cards,
            providers,
            started_at: rb_core::time::now_unix_secs(),
            active_memo_jobs: ActiveMemoJobs::new(),
            telemetry: Arc::new(UsageTelemetry::new()),
            bot_memos: Arc::new(Mutex::new(VecDeque::with_capacity(32))),
        })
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

    /// Records a bot-created or detached Memos resource name in a bounded 256-entry ring buffer
    /// so `/xm` can authenticate fetches for non-admin callers without hitting SQLite.
    pub fn record_bot_memo(&self, memo_name: &str) {
        let name = memo_name.trim();
        if name.is_empty() {
            return;
        }
        let mut ring = self.bot_memos.lock();
        if let Some(pos) = ring.iter().position(|m| m == name) {
            if let Some(existing) = ring.remove(pos) {
                ring.push_back(existing);
            }
            return;
        }
        if ring.len() >= BOT_MEMOS_RING_CAP {
            ring.pop_front();
        }
        ring.push_back(name.to_string());
    }

    /// Reports whether `memo_name` is present in the recent bot-created Memos ring buffer.
    #[must_use]
    pub fn is_bot_memo(&self, memo_name: &str) -> bool {
        let name = memo_name.trim();
        if name.is_empty() {
            return false;
        }
        self.bot_memos.lock().iter().any(|m| m == name)
    }

    /// Returns `Aliyun` BSS credentials assembled from [`Config`].
    pub fn aliyun_credentials(&self) -> AliyunCredentials {
        AliyunCredentials {
            access_key_id: self.cfg.integrations.aliyun_access_key_id.clone(),
            access_key_secret: self.cfg.integrations.aliyun_access_key_secret.clone(),
            security_token: self.cfg.integrations.aliyun_security_token.clone(),
        }
    }

    /// Queries Alibaba Cloud BSS balance using the trusted HTTP pool and configured credentials.
    pub async fn query_aliyun_balance(&self) -> Result<String> {
        clients::aliyun::query_account_balance(&self.http.trusted, &self.aliyun_credentials()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn runtime_tracks_bot_memos_ring_and_drains_active_jobs() {
        let db = Db::open_in_memory().unwrap();
        let rt = Runtime::with_http(
            Config::default(),
            db,
            crate::test_support::shared_http().unwrap(),
        );
        assert!(!rt.is_bot_memo("memos/0"));
        for i in 0..(BOT_MEMOS_RING_CAP + 5) {
            rt.record_bot_memo(&format!("memos/{i}"));
        }
        assert!(!rt.is_bot_memo("memos/0"));
        assert!(!rt.is_bot_memo("memos/4"));
        assert!(rt.is_bot_memo("memos/5"));
        assert!(rt.is_bot_memo(&format!("memos/{}", BOT_MEMOS_RING_CAP + 4)));

        let g1 = rt.active_memo_jobs.acquire().unwrap();
        assert_eq!(rt.active_memo_jobs.active_count(), 1);
        rt.active_memo_jobs.begin_drain();
        assert!(rt.active_memo_jobs.acquire().is_none());
        let reg = Arc::clone(&rt.active_memo_jobs);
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
