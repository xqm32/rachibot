//! HTTP (QQ fixed protocol, `curl` SSE, webhooks) and Telegram Bot delivery adapters.

pub mod http;
pub mod telegram;

use std::sync::Arc;

use rb_core::Result;
use tokio_util::sync::CancellationToken;

use crate::edge::telegram::TelegramBot;
use crate::engine::Engine;

/// Spawns a signal listener cancelling `cancel` on `SIGINT` or Unix `SIGTERM`.
pub fn spawn_shutdown_listener(cancel: CancellationToken) {
    tokio::spawn(async move {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        #[cfg(unix)]
        let terminate = async {
            if let Ok(mut sig) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                sig.recv().await;
            }
        };
        #[cfg(not(unix))]
        let terminate = std::future::pending::<()>();

        tokio::select! {
            () = ctrl_c => {}
            () = terminate => {}
        }
        tracing::info!("shutdown signal received");
        cancel.cancel();
    });
}

/// Starts the Axum HTTP server (`GET /`, `GET /readyz`, `POST /`, `POST /memos`, Telegram webhook).
pub async fn serve(engine: Arc<Engine>, cancel: CancellationToken) -> Result<()> {
    http::serve(engine, cancel).await
}

/// Starts the Telegram `getUpdates` long-polling bot with graceful cancellation.
pub async fn run_bot(engine: Arc<Engine>, cancel: CancellationToken) -> Result<()> {
    let bot = Arc::new(TelegramBot::new(engine));
    bot.run_polling(cancel).await
}
