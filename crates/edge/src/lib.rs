//! HTTP (QQ fixed protocol, `curl` SSE, webhooks), Telegram, and Discord Bot delivery adapters.

mod common;
mod discord;
#[cfg(test)]
mod fuzz_tests;
mod http;
mod render;
mod telegram;
#[cfg(test)]
mod testing;

use std::sync::Arc;
use std::time::Duration;

use rb_core::{DomainError, Result};
use rb_engine::Engine;
use tokio_util::sync::CancellationToken;

use crate::discord::DiscordBot;
use crate::telegram::TelegramBot;

/// Lowers `/x ...` or known slash command tokens (`help#en`, `TODO<5>`) into internal DSL syntax.
pub fn lower_slash_command(cmd: &str, tail: &str) -> Option<String> {
    common::lower_x_slash_command(cmd, tail)
        .or_else(|| common::rewrite_known_command_token(cmd, tail))
}

/// Spawns a signal listener cancelling `cancel` on `SIGINT` or Unix `SIGTERM`.
pub fn spawn_shutdown_listener(cancel: CancellationToken) {
    tokio::spawn(async move {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        #[cfg(unix)]
        let terminate = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut sig) => {
                    sig.recv().await;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to install SIGTERM handler");
                    std::future::pending::<()>().await;
                }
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

/// Starts the Axum HTTP server (`GET /`, `GET /healthz`, `GET /readyz`, `POST /`, webhooks) and
/// Discord Gateway when `DISCORD_BOT_TOKEN` is configured, using `drain_timeout` on shutdown.
pub async fn serve(
    engine: Arc<Engine>,
    cancel: CancellationToken,
    drain_timeout: Duration,
) -> Result<()> {
    http::serve_with_drain_budget(engine, cancel, drain_timeout).await
}

/// Starts standalone polling / gateway bot runner(s) (`BOT_TOKEN` and/or `DISCORD_BOT_TOKEN`).
pub async fn run_bot(engine: Arc<Engine>, cancel: CancellationToken) -> Result<()> {
    let has_tg = engine.config().telegram.configured();
    let has_dc = engine.config().discord.configured();
    match (has_tg, has_dc) {
        (true, true) => {
            let tg = Arc::new(TelegramBot::new(Arc::clone(&engine)));
            let dc = Arc::new(DiscordBot::new(engine));
            let tg_cancel = cancel.child_token();
            let dc_cancel = cancel.child_token();
            let mut tg_fut = Box::pin(rb_infra::task::catch_unwind_logged(
                "telegram polling loop",
                tg.run_polling(tg_cancel.clone()),
            ));
            let mut dc_fut = Box::pin(rb_infra::task::catch_unwind_logged(
                "discord gateway loop",
                dc.run_gateway(dc_cancel.clone()),
            ));
            let flatten = |res: std::result::Result<Result<()>, String>, label: &str| match res {
                Ok(inner) => inner,
                Err(msg) => Err(DomainError::internal(format!("{label} panicked: {msg}"))),
            };
            tokio::select! {
                r1 = &mut tg_fut => {
                    dc_cancel.cancel();
                    let r2 = flatten(dc_fut.await, "discord gateway loop");
                    flatten(r1, "telegram polling loop")?;
                    r2
                }
                r2 = &mut dc_fut => {
                    let r2 = flatten(r2, "discord gateway loop");
                    if let Err(ref err) = r2 {
                        tracing::error!(error = %err, "discord gateway exited; keeping telegram polling alive");
                    } else {
                        tracing::warn!("discord gateway exited; keeping telegram polling alive");
                    }
                    let r1 = flatten(tg_fut.await, "telegram polling loop");
                    r1?;
                    r2
                }
            }
        }
        (true, false) => {
            let tg = Arc::new(TelegramBot::new(engine));
            match rb_infra::task::catch_unwind_logged(
                "telegram polling loop",
                tg.run_polling(cancel),
            )
            .await
            {
                Ok(res) => res,
                Err(msg) => Err(DomainError::internal(format!(
                    "telegram polling loop panicked: {msg}"
                ))),
            }
        }
        (false, true) => {
            let dc = Arc::new(DiscordBot::new(engine));
            match rb_infra::task::catch_unwind_logged(
                "discord gateway loop",
                dc.run_gateway(cancel),
            )
            .await
            {
                Ok(res) => res,
                Err(msg) => Err(DomainError::internal(format!(
                    "discord gateway loop panicked: {msg}"
                ))),
            }
        }
        (false, false) => Err(DomainError::unavailable(
            "neither BOT_TOKEN nor DISCORD_BOT_TOKEN is set",
        )),
    }
}
