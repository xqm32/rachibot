//! Shared test harness builder ([`TestApp`]) wrapping an in-memory SQLite [`Engine`].

#![allow(dead_code, clippy::unwrap_used)]

use std::sync::{Arc, OnceLock};

use axum::Router;
use rb_core::{Reply, Request, Result};
use rb_store::Db;

use crate::config::Config;
use crate::edge::http::{AppState, build_router};
use crate::engine::Engine;
use crate::infra::{HttpClients, Runtime};

static SHARED_HTTP: OnceLock<HttpClients> = OnceLock::new();

/// Returns a process-shared [`HttpClients`] pool for tests so TLS root stores are loaded once.
pub fn shared_http() -> HttpClients {
    SHARED_HTTP
        .get_or_init(|| HttpClients::new().unwrap())
        .clone()
}

/// Builds a shared in-memory [`Runtime`] reusing [`shared_http`].
pub fn test_runtime() -> Arc<Runtime> {
    Runtime::with_http(
        Config::default(),
        Db::open_in_memory().unwrap(),
        shared_http(),
    )
}

/// Ergonomic test fixture pairing an in-memory [`Db`] with a full [`Engine`].
#[derive(Clone)]
pub struct TestApp {
    engine: Arc<Engine>,
}

impl Default for TestApp {
    fn default() -> Self {
        Self::new()
    }
}

impl TestApp {
    /// Builds a [`TestApp`] with default config (60 req/min rate limit, in-memory SQLite).
    pub fn new() -> Self {
        Self::with_config(|cfg| {
            cfg.server.rate_limit_per_min = 60;
        })
    }

    /// Builds a [`TestApp`] after customizing [`Config`].
    pub fn with_config(customize: impl FnOnce(&mut Config)) -> Self {
        let mut cfg = Config::default();
        customize(&mut cfg);
        let db = Db::open_in_memory().unwrap();
        let rt = Runtime::with_http(cfg, db, shared_http());
        let engine = Arc::new(Engine::new(rt));
        Self { engine }
    }

    pub const fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    pub fn db(&self) -> &Db {
        self.engine.db().sync_db()
    }

    /// Builds an Axum [`Router`] backed by this fixture's [`Engine`].
    pub fn router(&self) -> Router {
        build_router(AppState::new(Arc::clone(&self.engine)))
    }

    /// Builds an Axum [`Router`] sharing `cancel` for testing draining behavior.
    pub fn router_with_cancel(&self, cancel: tokio_util::sync::CancellationToken) -> Router {
        build_router(AppState::with_cancel(Arc::clone(&self.engine), cancel))
    }

    /// Executes a command/prompt as default test user `"u1"` in DM.
    pub async fn exec(&self, msg: impl Into<String>) -> Result<Reply> {
        self.exec_as("u1", "", msg).await
    }

    /// Executes a command/prompt with explicit `qq` and `group`.
    pub async fn exec_as(
        &self,
        qq: impl Into<String>,
        group: impl Into<String>,
        msg: impl Into<String>,
    ) -> Result<Reply> {
        self.engine
            .execute(Request {
                qq: qq.into(),
                group: group.into(),
                msg: msg.into(),
                ..Default::default()
            })
            .await
    }
}
