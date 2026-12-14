//! Minimal Discord Gateway v10 WebSocket runner using `tokio-tungstenite` + `rustls`.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use rb_core::{DomainError, Result};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{Connector, connect_async_tls_with_config};
use tokio_util::sync::CancellationToken;

use crate::edge::discord::DiscordBot;
use crate::edge::discord::types::{
    DcInteraction, DcMessage, GatewayHeader, GatewayPayload, HeartbeatPayload, HelloData, ReadyData,
};
use crate::infra::http::shared_tls_config;

// GUILDS (1 << 0) | GUILD_MESSAGES (1 << 9) | DIRECT_MESSAGES (1 << 12) | MESSAGE_CONTENT (1 << 15)
const DISCORD_INTENTS: u64 = (1 << 0) | (1 << 9) | (1 << 12) | (1 << 15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HELLO_TIMEOUT: Duration = Duration::from_secs(15);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Default)]
struct GatewaySession {
    gateway_url: String,
    resume_url: String,
    session_id: String,
    seq: Option<u64>,
}

impl GatewaySession {
    fn on_reconnect(&mut self, reset_session: bool, was_healthy: bool) {
        if reset_session {
            self.session_id.clear();
            self.resume_url.clear();
            self.seq = None;
        } else if !was_healthy {
            if self.resume_url.is_empty() {
                self.session_id.clear();
                self.seq = None;
            } else {
                self.resume_url.clear();
            }
        }
    }
}

enum LoopExit {
    Reconnect {
        reset_session: bool,
        was_healthy: bool,
    },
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

const fn is_reset_session_close_code(code: u16) -> bool {
    matches!(code, 1000 | 1001 | 4003 | 4005 | 4007 | 4009)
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
            let gateway_res = tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(()),
                res = bot.api().get_gateway_bot() => res,
            };
            match gateway_res {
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

        let using_resume_url = !sess.resume_url.is_empty() && !sess.session_id.is_empty();
        let target_base = if using_resume_url {
            &sess.resume_url
        } else {
            &sess.gateway_url
        };
        let ws_url = gateway_ws_url(target_base);
        let connector = Connector::Rustls(Arc::clone(shared_tls_config()));
        let ws_cfg = WebSocketConfig::default()
            .read_buffer_size(16 * 1024)
            .write_buffer_size(8 * 1024)
            .max_write_buffer_size(64 * 1024)
            .max_frame_size(Some(2 << 20))
            .max_message_size(Some(4 << 20));

        let connect_res = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(()),
            res = tokio::time::timeout(
                CONNECT_TIMEOUT,
                connect_async_tls_with_config(ws_url, Some(ws_cfg), false, Some(connector)),
            ) => res,
        };
        let ws_stream = match connect_res {
            Ok(Ok((stream, _))) => stream,
            Ok(Err(err)) => {
                tracing::error!(%err, "discord gateway connect failed");
                if using_resume_url {
                    sess.resume_url.clear();
                }
                tokio::select! {
                    () = tokio::time::sleep(retry_delay) => {}
                    () = cancel.cancelled() => return Ok(()),
                }
                retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
                continue;
            }
            Err(_) => {
                tracing::error!("discord gateway connect timed out");
                if using_resume_url {
                    sess.resume_url.clear();
                }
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
            LoopExit::Reconnect {
                reset_session,
                was_healthy,
            } => {
                sess.on_reconnect(reset_session, was_healthy);
                if was_healthy {
                    retry_delay = Duration::from_secs(1);
                }
                tokio::select! {
                    () = tokio::time::sleep(retry_delay) => {}
                    () = cancel.cancelled() => return Ok(()),
                }
                if !was_healthy {
                    retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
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
    let mut was_healthy = false;

    let hello_interval_ms = loop {
        let frame = tokio::select! {
            res = tokio::time::timeout(HELLO_TIMEOUT, read.next()) => if let Ok(item) = res {
                item
            } else {
                tracing::warn!("discord gateway hello timed out");
                return LoopExit::Reconnect {
                    reset_session: false,
                    was_healthy,
                };
            },
            () = cancel.cancelled() => {
                let _ = tokio::time::timeout(CLOSE_TIMEOUT, write.send(WsMessage::Close(None))).await;
                return LoopExit::Cancelled;
            }
        };
        let Some(Ok(msg)) = frame else {
            return LoopExit::Reconnect {
                reset_session: false,
                was_healthy,
            };
        };
        if let WsMessage::Close(cf) = msg {
            if let Some(frame) = cf {
                let code: u16 = frame.code.into();
                if let Some(reason) = is_fatal_close_code(code) {
                    return LoopExit::Fatal(DomainError::unavailable(reason));
                }
                return LoopExit::Reconnect {
                    reset_session: is_reset_session_close_code(code),
                    was_healthy,
                };
            }
            return LoopExit::Reconnect {
                reset_session: false,
                was_healthy,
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
            was_healthy,
        };
    }

    let hb_dur = Duration::from_millis(hello_interval_ms);
    let mut hb_timer = tokio::time::interval_at(tokio::time::Instant::now() + hb_dur / 4, hb_dur);
    hb_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut acked = true;

    loop {
        tokio::select! {
            () = cancel.cancelled() => {
                let _ = tokio::time::timeout(CLOSE_TIMEOUT, write.send(WsMessage::Close(None))).await;
                return LoopExit::Cancelled;
            }
            _ = hb_timer.tick() => {
                if !acked {
                    tracing::warn!("discord heartbeat ACK missed; reconnecting");
                    return LoopExit::Reconnect { reset_session: false, was_healthy };
                }
                acked = false;
                let hb = HeartbeatPayload {
                    op: 1,
                    d: sess.seq,
                };
                if let Ok(raw) = serde_json::to_string(&hb)
                    && write.send(WsMessage::Text(raw.into())).await.is_err()
                {
                    return LoopExit::Reconnect { reset_session: false, was_healthy };
                }
            }
            frame = read.next() => {
                let Some(Ok(msg)) = frame else {
                    return LoopExit::Reconnect { reset_session: false, was_healthy };
                };
                match msg {
                    WsMessage::Text(txt) => {
                        let Ok(header) = serde_json::from_str::<GatewayHeader>(&txt) else {
                            continue;
                        };
                        if let Some(seq) = header.s {
                            sess.seq = Some(seq);
                        }
                        if header.op == 0
                            && !matches!(
                                header.t.as_deref(),
                                Some("READY" | "RESUMED" | "MESSAGE_CREATE" | "INTERACTION_CREATE")
                            )
                        {
                            continue;
                        }
                        let Ok(payload) = serde_json::from_str::<GatewayPayload>(&txt) else {
                            continue;
                        };
                        match payload.op {
                            0 => {
                                if matches!(payload.t.as_deref(), Some("READY" | "RESUMED")) {
                                    was_healthy = true;
                                }
                                handle_dispatch(bot, sess, payload.t.as_deref(), payload.d);
                            }
                            1 => {
                                let hb = HeartbeatPayload {
                                    op: 1,
                                    d: sess.seq,
                                };
                                if let Ok(raw) = serde_json::to_string(&hb) {
                                    let _ = write.send(WsMessage::Text(raw.into())).await;
                                }
                            }
                            7 => {
                                tracing::info!("discord gateway requested reconnect");
                                return LoopExit::Reconnect { reset_session: false, was_healthy };
                            }
                            9 => {
                                let resumable = payload.d.as_ref().and_then(serde_json::Value::as_bool).unwrap_or(false);
                                tracing::warn!(resumable, "discord gateway invalid session");
                                return LoopExit::Reconnect { reset_session: !resumable, was_healthy };
                            }
                            11 => {
                                acked = true;
                            }
                            _ => {}
                        }
                    }
                    WsMessage::Close(cf) => {
                        let mut reset_session = false;
                        if let Some(frame) = cf {
                            let code: u16 = frame.code.into();
                            if let Some(reason) = is_fatal_close_code(code) {
                                return LoopExit::Fatal(DomainError::unavailable(reason));
                            }
                            reset_session = is_reset_session_close_code(code);
                            tracing::warn!(code, reason = %frame.reason, reset_session, "discord gateway closed");
                        }
                        return LoopExit::Reconnect { reset_session, was_healthy };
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_payload_serializes_explicit_null_when_seq_none() {
        let s = serde_json::to_string(&HeartbeatPayload { op: 1, d: None }).unwrap();
        assert_eq!(s, r#"{"op":1,"d":null}"#);
        let s2 = serde_json::to_string(&HeartbeatPayload { op: 1, d: Some(42) }).unwrap();
        assert_eq!(s2, r#"{"op":1,"d":42}"#);
    }

    #[test]
    fn reconnect_clears_stale_resume_and_session_and_honors_reset_codes() {
        for code in [1000, 1001, 4003, 4005, 4007, 4009] {
            assert!(
                is_reset_session_close_code(code),
                "code {code} should reset"
            );
        }
        for code in [4000, 4008] {
            assert!(
                !is_reset_session_close_code(code),
                "code {code} should not reset"
            );
        }

        let mut sess = GatewaySession {
            gateway_url: "wss://gateway.discord.gg".to_string(),
            resume_url: "wss://resume.discord.gg".to_string(),
            session_id: "sess-1".to_string(),
            seq: Some(99),
        };
        // First unhealthy reconnect drops resume_url so main gateway is retried.
        sess.on_reconnect(false, false);
        assert_eq!(sess.resume_url, "");
        assert_eq!(sess.session_id, "sess-1");
        assert_eq!(sess.seq, Some(99));

        // Second unhealthy reconnect without resume_url discards dead session_id + seq.
        sess.on_reconnect(false, false);
        assert_eq!(sess.session_id, "");
        assert_eq!(sess.seq, None);

        // Explicit reset code clears everything immediately.
        sess.resume_url = "wss://r".to_string();
        sess.session_id = "s2".to_string();
        sess.seq = Some(5);
        sess.on_reconnect(true, true);
        assert_eq!(sess.resume_url, "");
        assert_eq!(sess.session_id, "");
        assert_eq!(sess.seq, None);
    }
}
