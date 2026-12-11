//! HTTP (QQ fixed protocol, `curl` SSE, webhooks), Telegram, and Discord Bot delivery adapters.

pub mod discord;
pub mod http;
pub mod telegram;

use std::sync::Arc;

use rb_core::{DomainError, Result};
use tokio_util::sync::CancellationToken;

use crate::edge::discord::DiscordBot;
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

/// Starts the Axum HTTP server (`GET /`, `GET /readyz`, `POST /`, webhooks) and Discord Gateway
/// when `DISCORD_BOT_TOKEN` is configured.
pub async fn serve(engine: Arc<Engine>, cancel: CancellationToken) -> Result<()> {
    http::serve(engine, cancel).await
}

/// Starts standalone polling / gateway bot runner(s) (`BOT_TOKEN` and/or `DISCORD_BOT_TOKEN`).
pub async fn run_bot(engine: Arc<Engine>, cancel: CancellationToken) -> Result<()> {
    let has_tg = engine.config().telegram.configured();
    let has_dc = engine.config().discord.configured();
    match (has_tg, has_dc) {
        (true, true) => {
            let tg = Arc::new(TelegramBot::new(Arc::clone(&engine)));
            let dc = Arc::new(DiscordBot::new(engine));
            let (r1, r2) = tokio::join!(tg.run_polling(cancel.clone()), dc.run_gateway(cancel));
            r1?;
            r2
        }
        (true, false) => {
            let tg = Arc::new(TelegramBot::new(engine));
            tg.run_polling(cancel).await
        }
        (false, true) => {
            let dc = Arc::new(DiscordBot::new(engine));
            dc.run_gateway(cancel).await
        }
        (false, false) => Err(DomainError::unavailable(
            "neither BOT_TOKEN nor DISCORD_BOT_TOKEN is set",
        )),
    }
}
