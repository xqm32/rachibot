//! Runtime infrastructure: SSRF-safe HTTP pools, SQLite store, external clients, AI providers,
//! and bounded cancellable [`ChannelStream`].

pub mod clients;
pub mod http;
pub mod otel;
pub mod providers;
pub mod stream;

use std::sync::Arc;

pub use clients::{
    AliyunCredentials, CardRenderOutput, CardRenderer, MemosClient, ObjectInfo, S3Client, aliyun,
};
pub use http::netguard;
pub use http::{
    DEFAULT_MAX_MEDIA_BYTES, HttpClients, fetch_media_limited, read_bytes_limited,
    read_bytes_limited_for, resolve_mime_type,
};
pub use providers::deepseek::{DeepSeekBalance, DeepSeekBalanceInfo, DeepSeekClient};
pub use providers::gemini::GeminiClient;
pub use providers::opencode::OpenCodeClient;
pub use providers::openrouter::OpenRouterClient;
pub use providers::{GenerateOutput, GenerateRequest, ProviderEvent, ProviderStream, Providers};
use rb_store::Db;
pub use stream::{ChannelStream, STREAM_CHANNEL_CAPACITY};

use crate::config::Config;

/// Shared runtime service container reused across skills, engine, and edge delivery.
#[derive(Debug, Clone)]
pub struct Runtime {
    pub cfg: Arc<Config>,
    pub db: Db,
    pub http: HttpClients,
    pub s3: S3Client,
    pub logs_s3: S3Client,
    pub memos: MemosClient,
    pub cards: CardRenderer,
    pub providers: Providers,
    pub started_at: i64,
}

impl Runtime {
    /// Builds the full shared runtime container with tuned HTTP pools and adapters.
    pub fn new(cfg: Config, db: Db) -> rb_core::Result<Arc<Self>> {
        let http = HttpClients::new()?;
        Ok(Self::with_http(cfg, db, http))
    }

    /// Builds a shared [`Runtime`] using pre-constructed [`HttpClients`] (e.g., tests or custom pools).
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
            db,
            http,
            s3,
            logs_s3,
            memos,
            cards,
            providers,
            started_at: rb_core::time::now_unix_secs(),
        })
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
