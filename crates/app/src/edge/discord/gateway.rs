//! Minimal Discord Gateway v10 WebSocket runner using `tokio-tungstenite` + `rustls`.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use rb_core::{DomainError, Result};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{Connector, connect_async_tls_with_config};
use tokio_util::sync::CancellationToken;

use crate::edge::discord::DiscordBot;
use crate::edge::discord::types::{DcInteraction, DcMessage, GatewayPayload, HelloData, ReadyData};
use crate::infra::http::shared_tls_config;

// GUILDS (1 << 0) | GUILD_MESSAGES (1 << 9) | DIRECT_MESSAGES (1 << 12) | MESSAGE_CONTENT (1 << 15)
const DISCORD_INTENTS: u64 = (1 << 0) | (1 << 9) | (1 << 12) | (1 << 15);

#[derive(Default)]
struct GatewaySession {
    gateway_url: String,
    resume_url: String,
    session_id: String,
    seq: Option<u64>,
}

enum LoopExit {
    Reconnect { reset_session: bool },
    Fatal(DomainError),
    Cancelled,
}

fn gateway_ws_url(base: &str) -> String {
    let trimmed = base.trim().trim_end_matches('/');
    if trimmed.contains('?') {
        trimmed.to_string()
    } else {
        format!("{trimmed}/?v=10&encoding=json")
    }
}

fn is_fatal_close_code(code: u16) -> Option<&'static str> {
    match code {
        4004 => Some("Discord authentication failed (check DISCORD_BOT_TOKEN)"),
        4010 => Some("Discord invalid shard configuration"),
        4011 => Some("Discord sharding required"),
        4012 => Some("Discord invalid gateway API version"),
        4013 => Some("Discord invalid gateway intents"),
        4014 => Some(
            "Discord disallowed intents (enable MESSAGE CONTENT INTENT in Discord Developer Portal)",
        ),
        _ => None,
    }
}

/// Runs the Discord Gateway v10 loop with automatic resume and exponential backoff until `cancel`.
pub async fn run_gateway_loop(bot: Arc<DiscordBot>, cancel: CancellationToken) -> Result<()> {
    let mut sess = GatewaySession::default();
    let mut retry_delay = Duration::from_secs(1);

    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }

        if sess.gateway_url.is_empty() {
            match bot.api().get_gateway_bot().await {
                Ok(url) => {
                    sess.gateway_url = url;
                }
                Err(err) => {
                    tracing::error!(%err, "discord /gateway/bot failed");
                    tokio::select! {
                        () = tokio::time::sleep(retry_delay) => {}
                        () = cancel.cancelled() => return Ok(()),
                    }
                    retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
                    continue;
                }
            }
        }

        let target_base = if !sess.resume_url.is_empty() && !sess.session_id.is_empty() {
            &sess.resume_url
        } else {
            &sess.gateway_url
        };
        let ws_url = gateway_ws_url(target_base);
        let connector = Connector::Rustls(Arc::clone(shared_tls_config()));

        let ws_stream =
            match connect_async_tls_with_config(ws_url, None, false, Some(connector)).await {
                Ok((stream, _)) => {
                    retry_delay = Duration::from_secs(1);
                    stream
                }
                Err(err) => {
                    tracing::error!(%err, "discord gateway connect failed");
                    tokio::select! {
                        () = tokio::time::sleep(retry_delay) => {}
                        () = cancel.cancelled() => return Ok(()),
                    }
                    retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
                    continue;
                }
            };

        match drive_connection(&bot, ws_stream, &mut sess, &cancel).await {
            LoopExit::Cancelled => return Ok(()),
            LoopExit::Fatal(err) => {
                tracing::error!(%err, "discord gateway stopped with fatal error");
                return Err(err);
            }
            LoopExit::Reconnect { reset_session } => {
                if reset_session {
                    sess.session_id.clear();
                    sess.resume_url.clear();
                    sess.seq = None;
                }
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs(2)) => {}
                    () = cancel.cancelled() => return Ok(()),
                }
            }
        }
    }
}

async fn drive_connection(
    bot: &Arc<DiscordBot>,
    ws_stream: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    sess: &mut GatewaySession,
    cancel: &CancellationToken,
) -> LoopExit {
    let (mut write, mut read) = ws_stream.split();

    let hello_interval_ms = loop {
        let frame = tokio::select! {
            msg = read.next() => msg,
            () = cancel.cancelled() => return LoopExit::Cancelled,
        };
        let Some(Ok(msg)) = frame else {
            return LoopExit::Reconnect {
                reset_session: false,
            };
        };
        if let WsMessage::Close(cf) = msg {
            if let Some(frame) = cf
                && let Some(reason) = is_fatal_close_code(frame.code.into())
            {
                return LoopExit::Fatal(DomainError::unavailable(reason));
            }
            return LoopExit::Reconnect {
                reset_session: false,
            };
        }
        if let WsMessage::Text(txt) = msg
            && let Ok(payload) = serde_json::from_str::<GatewayPayload>(&txt)
            && payload.op == 10
        {
            let hello: HelloData = payload
                .d
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or(HelloData {
                    heartbeat_interval: 41_250,
                });
            break hello.heartbeat_interval.max(1000);
        }
    };

    let init_payload = if !sess.session_id.is_empty() && sess.seq.is_some() {
        serde_json::json!({
            "op": 6,
            "d": {
                "token": bot.raw_token(),
                "session_id": sess.session_id,
                "seq": sess.seq,
            }
        })
    } else {
        serde_json::json!({
            "op": 2,
            "d": {
                "token": bot.raw_token(),
                "intents": DISCORD_INTENTS,
                "properties": {
                    "os": std::env::consts::OS,
                    "browser": "rachibot",
                    "device": "rachibot"
                }
            }
        })
    };
    if write
        .send(WsMessage::Text(init_payload.to_string().into()))
        .await
        .is_err()
    {
        return LoopExit::Reconnect {
            reset_session: false,
        };
    }

    let hb_dur = Duration::from_millis(hello_interval_ms);
    let mut hb_timer = tokio::time::interval_at(tokio::time::Instant::now() + hb_dur / 4, hb_dur);
    let mut acked = true;

    loop {
        tokio::select! {
            () = cancel.cancelled() => {
                let _ = write.send(WsMessage::Close(None)).await;
                return LoopExit::Cancelled;
            }
            _ = hb_timer.tick() => {
                if !acked {
                    tracing::warn!("discord heartbeat ACK missed; reconnecting");
                    return LoopExit::Reconnect { reset_session: false };
                }
                acked = false;
                let hb = GatewayPayload {
                    op: 1,
                    d: sess.seq.map(serde_json::Value::from),
                    ..Default::default()
                };
                if let Ok(raw) = serde_json::to_string(&hb)
                    && write.send(WsMessage::Text(raw.into())).await.is_err()
                {
                    return LoopExit::Reconnect { reset_session: false };
                }
            }
            frame = read.next() => {
                let Some(Ok(msg)) = frame else {
                    return LoopExit::Reconnect { reset_session: false };
                };
                match msg {
                    WsMessage::Text(txt) => {
                        let Ok(payload) = serde_json::from_str::<GatewayPayload>(&txt) else {
                            continue;
                        };
                        if let Some(seq) = payload.s {
                            sess.seq = Some(seq);
                        }
                        match payload.op {
                            0 => handle_dispatch(bot, sess, payload.t.as_deref(), payload.d),
                            1 => {
                                let hb = GatewayPayload {
                                    op: 1,
                                    d: sess.seq.map(serde_json::Value::from),
                                    ..Default::default()
                                };
                                if let Ok(raw) = serde_json::to_string(&hb) {
                                    let _ = write.send(WsMessage::Text(raw.into())).await;
                                }
                            }
                            7 => {
                                tracing::info!("discord gateway requested reconnect");
                                return LoopExit::Reconnect { reset_session: false };
                            }
                            9 => {
                                let resumable = payload.d.as_ref().and_then(serde_json::Value::as_bool).unwrap_or(false);
                                tracing::warn!(resumable, "discord gateway invalid session");
                                return LoopExit::Reconnect { reset_session: !resumable };
                            }
                            11 => {
                                acked = true;
                            }
                            _ => {}
                        }
                    }
                    WsMessage::Close(cf) => {
                        if let Some(frame) = cf {
                            let code: u16 = frame.code.into();
                            if let Some(reason) = is_fatal_close_code(code) {
                                return LoopExit::Fatal(DomainError::unavailable(reason));
                            }
                            tracing::warn!(code, reason = %frame.reason, "discord gateway closed");
                        }
                        return LoopExit::Reconnect { reset_session: false };
                    }
                    WsMessage::Ping(data) => {
                        let _ = write.send(WsMessage::Pong(data)).await;
                    }
                    _ => {}
                }
            }
        }
    }
}

fn handle_dispatch(
    bot: &Arc<DiscordBot>,
    sess: &mut GatewaySession,
    event: Option<&str>,
    data: Option<serde_json::Value>,
) {
    let Some(data) = data else {
        return;
    };
    match event {
        Some("READY") => {
            if let Ok(ready) = serde_json::from_value::<ReadyData>(data) {
                sess.session_id = ready.session_id;
                sess.resume_url = ready.resume_gateway_url;
                let app_id = if ready.application.id.is_empty() {
                    ready.user.id.clone()
                } else {
                    ready.application.id
                };
                tracing::info!(
                    bot_id = %ready.user.id,
                    bot_user = %ready.user.username,
                    app_id = %app_id,
                    "discord gateway ready"
                );
                bot.on_ready(ready.user.id, app_id);
            }
        }
        Some("RESUMED") => {
            tracing::info!("discord gateway session resumed");
        }
        Some("MESSAGE_CREATE") => {
            if let Ok(msg) = serde_json::from_value::<DcMessage>(data) {
                bot.spawn_message(msg);
            }
        }
        Some("INTERACTION_CREATE") => {
            if let Ok(inter) = serde_json::from_value::<DcInteraction>(data) {
                bot.spawn_interaction(inter);
            }
        }
        _ => {}
    }
}
