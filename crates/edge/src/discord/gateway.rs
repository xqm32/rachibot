//! Minimal Discord Gateway v10 WebSocket runner using `tokio-tungstenite` + `rustls`.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use rb_core::{DomainError, ErrorKind, Result};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{WebSocketStream, client_async_with_config};
use tokio_util::sync::CancellationToken;

use crate::common::Backoff;
use crate::discord::DiscordBot;
use crate::discord::types::{
    DcInteraction, DcMessage, GatewayHeader, GatewayPayload, HeartbeatPayload, HelloData, ReadyData,
};
use rb_infra::http::shared_tls_config;

// GUILD_MESSAGES (1 << 9) | DIRECT_MESSAGES (1 << 12) | MESSAGE_CONTENT (1 << 15)
const DISCORD_INTENTS: u64 = (1 << 9) | (1 << 12) | (1 << 15);
const DISCORD_INTENTS_NO_CONTENT: u64 = (1 << 9) | (1 << 12);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HELLO_TIMEOUT: Duration = Duration::from_secs(15);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const HEALTHY_UPTIME_FOR_BACKOFF_RESET: Duration = Duration::from_secs(30);

#[derive(Default)]
struct GatewaySession {
    gateway_url: String,
    resume_url: String,
    session_id: String,
    seq: Option<u64>,
}

impl GatewaySession {
    fn clear_session(&mut self) {
        self.session_id.clear();
        self.resume_url.clear();
        self.seq = None;
    }

    fn on_reconnect(&mut self, reset_session: bool, was_healthy: bool) {
        if reset_session || !was_healthy {
            self.clear_session();
        }
    }
}

enum LoopExit {
    Reconnect {
        reset_session: bool,
        was_healthy: bool,
        uptime_healthy: bool,
    },
    RetryWithoutMessageContent,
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

async fn connect_gateway_ws(
    ws_url: &str,
    ws_cfg: WebSocketConfig,
) -> Result<WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>> {
    let parsed = url::Url::parse(ws_url).map_err(|e| {
        DomainError::wrap(
            ErrorKind::Unavailable,
            format!("invalid discord gateway url: {e}"),
            e,
        )
    })?;
    if !parsed.scheme().eq_ignore_ascii_case("wss") {
        return Err(DomainError::unavailable(
            "discord gateway url must use wss://",
        ));
    }
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| DomainError::unavailable("discord gateway url missing host"))?;
    let port = parsed.port_or_known_default().unwrap_or(443);
    let clean_host = host.trim_start_matches('[').trim_end_matches(']');
    let server_name = ServerName::try_from(clean_host.to_string()).map_err(|e| {
        DomainError::wrap(
            ErrorKind::Unavailable,
            format!("invalid discord gateway server name: {e}"),
            e,
        )
    })?;

    let tcp = TcpStream::connect((clean_host, port)).await.map_err(|e| {
        DomainError::wrap(
            ErrorKind::Unavailable,
            format!("discord gateway tcp connect: {e}"),
            e,
        )
    })?;
    let _ = tcp.set_nodelay(true);
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(30))
        .with_interval(Duration::from_secs(10));
    let _ = socket2::SockRef::from(&tcp).set_tcp_keepalive(&keepalive);

    let tls = TlsConnector::from(Arc::clone(shared_tls_config()))
        .connect(server_name, tcp)
        .await
        .map_err(|e| {
            DomainError::wrap(
                ErrorKind::Unavailable,
                format!("discord gateway tls handshake: {e}"),
                e,
            )
        })?;

    let (ws, _) = client_async_with_config(ws_url, tls, Some(ws_cfg))
        .await
        .map_err(|e| {
            DomainError::wrap(
                ErrorKind::Unavailable,
                format!("discord gateway websocket handshake: {e}"),
                e,
            )
        })?;
    Ok(ws)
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

#[derive(Debug, Default)]
struct IdentifyBudget {
    remaining: Option<u32>,
    reset_at: Option<tokio::time::Instant>,
}

impl IdentifyBudget {
    fn record(
        &mut self,
        limit: &crate::discord::types::SessionStartLimit,
        now: tokio::time::Instant,
    ) {
        self.remaining = Some(limit.remaining);
        self.reset_at = Some(now + Duration::from_millis(limit.reset_after));
    }

    fn exhaustion_wait(&self, now: tokio::time::Instant) -> Option<Duration> {
        match (self.remaining, self.reset_at) {
            (Some(0), Some(reset_at)) if now < reset_at => {
                Some(reset_at.saturating_duration_since(now))
            }
            _ => None,
        }
    }

    fn consume_identify(&mut self) {
        if let Some(ref mut rem) = self.remaining {
            *rem = rem.saturating_sub(1);
        }
    }

    fn is_expired(&self, now: tokio::time::Instant) -> bool {
        self.reset_at.is_some_and(|reset_at| now >= reset_at)
    }
}

async fn send_reconnect_close<S>(
    write: &mut futures_util::stream::SplitSink<WebSocketStream<S>, WsMessage>,
    close_timeout: Duration,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let frame = WsMessage::Close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
        code: 4000u16.into(),
        reason: "reconnect".into(),
    }));
    let _ = tokio::time::timeout(close_timeout, write.send(frame)).await;
}

/// Runs the Discord Gateway v10 loop with automatic resume and exponential backoff until `cancel`.
pub async fn run_gateway_loop(bot: Arc<DiscordBot>, cancel: CancellationToken) -> Result<()> {
    let mut sess = GatewaySession::default();
    let mut budget = IdentifyBudget::default();
    let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(30));
    let mut fallback_no_content = false;

    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }

        let needs_identify = sess.session_id.is_empty() || sess.seq.is_none();
        let now = tokio::time::Instant::now();
        if needs_identify && let Some(wait) = budget.exhaustion_wait(now) {
            tracing::warn!(
                wait_ms = wait.as_millis(),
                "discord session_start_limit exhausted; sleeping before identify"
            );
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = cancel.cancelled() => return Ok(()),
            }
            sess.gateway_url.clear();
        } else if needs_identify && budget.is_expired(now) {
            sess.gateway_url.clear();
        }

        if sess.gateway_url.is_empty() {
            let gateway_res = tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(()),
                res = bot.api().get_gateway_bot() => res,
            };
            match gateway_res {
                Ok(resp) => {
                    sess.gateway_url = resp.url;
                    let now = tokio::time::Instant::now();
                    if let Some(ref limit) = resp.session_start_limit {
                        budget.record(limit, now);
                    }
                    if needs_identify && let Some(wait) = budget.exhaustion_wait(now) {
                        tracing::warn!(
                            wait_ms = wait.as_millis(),
                            "discord session_start_limit exhausted; sleeping until reset"
                        );
                        tokio::select! {
                            () = tokio::time::sleep(wait) => {}
                            () = cancel.cancelled() => return Ok(()),
                        }
                        sess.gateway_url.clear();
                        continue;
                    }
                }
                Err(err) => {
                    if matches!(err.upstream_status(), Some(401 | 403)) {
                        tracing::error!(
                            error = %err,
                            "discord /gateway/bot rejected bot token; stopping gateway"
                        );
                        return Err(err);
                    }
                    tracing::warn!(error = %err, "discord /gateway/bot failed");
                    tokio::select! {
                        () = tokio::time::sleep(backoff.next_jittered()) => {}
                        () = cancel.cancelled() => return Ok(()),
                    }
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
        let ws_cfg = WebSocketConfig::default()
            .read_buffer_size(16 * 1024)
            .write_buffer_size(8 * 1024)
            .max_write_buffer_size(64 * 1024)
            .max_frame_size(Some(2 << 20))
            .max_message_size(Some(4 << 20));

        let connect_res = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(()),
            res = tokio::time::timeout(CONNECT_TIMEOUT, connect_gateway_ws(&ws_url, ws_cfg)) => res,
        };
        let ws_stream = match connect_res {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "discord gateway connect failed");
                if using_resume_url {
                    sess.clear_session();
                } else {
                    sess.gateway_url.clear();
                }
                tokio::select! {
                    () = tokio::time::sleep(backoff.next_jittered()) => {}
                    () = cancel.cancelled() => return Ok(()),
                }
                continue;
            }
            Err(_) => {
                tracing::warn!("discord gateway connect timed out");
                if using_resume_url {
                    sess.clear_session();
                } else {
                    sess.gateway_url.clear();
                }
                tokio::select! {
                    () = tokio::time::sleep(backoff.next_jittered()) => {}
                    () = cancel.cancelled() => return Ok(()),
                }
                continue;
            }
        };

        let intents = if fallback_no_content {
            DISCORD_INTENTS_NO_CONTENT
        } else {
            DISCORD_INTENTS
        };
        match drive_connection(
            &bot,
            ws_stream,
            &mut sess,
            &mut budget,
            intents,
            !fallback_no_content,
            &cancel,
        )
        .await
        {
            LoopExit::Cancelled => return Ok(()),
            LoopExit::RetryWithoutMessageContent => {
                tracing::error!(
                    "discord disallowed MESSAGE_CONTENT intent (close 4014); retrying once without MESSAGE_CONTENT so slash commands and DMs still work"
                );
                fallback_no_content = true;
                sess.on_reconnect(true, false);
            }
            LoopExit::Fatal(err) => {
                tracing::error!(error = %err, "discord gateway stopped with fatal error");
                return Err(err);
            }
            LoopExit::Reconnect {
                reset_session,
                was_healthy,
                uptime_healthy,
            } => {
                sess.on_reconnect(reset_session, was_healthy);
                if uptime_healthy {
                    backoff.reset();
                }
                tokio::select! {
                    () = tokio::time::sleep(backoff.next_jittered()) => {}
                    () = cancel.cancelled() => return Ok(()),
                }
                if uptime_healthy {
                    backoff.reset();
                }
            }
        }
    }
}

fn is_uptime_healthy(ready_at: Option<tokio::time::Instant>) -> bool {
    ready_at.is_some_and(|t| t.elapsed() >= HEALTHY_UPTIME_FOR_BACKOFF_RESET)
}

async fn drive_connection<S>(
    bot: &Arc<DiscordBot>,
    ws_stream: WebSocketStream<S>,
    sess: &mut GatewaySession,
    budget: &mut IdentifyBudget,
    intents: u64,
    allow_content_fallback: bool,
    cancel: &CancellationToken,
) -> LoopExit
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let (mut write, mut read) = ws_stream.split();
    let close_timeout = bot.close_timeout();
    let mut ready_at: Option<tokio::time::Instant> = None;

    let hello_interval_ms = loop {
        let frame = tokio::select! {
            res = tokio::time::timeout(HELLO_TIMEOUT, read.next()) => if let Ok(item) = res {
                item
            } else {
                tracing::warn!("discord gateway hello timed out");
                return LoopExit::Reconnect {
                    reset_session: false,
                    was_healthy: ready_at.is_some(),
                    uptime_healthy: is_uptime_healthy(ready_at),
                };
            },
            () = cancel.cancelled() => {
                let _ = tokio::time::timeout(close_timeout, write.send(WsMessage::Close(None))).await;
                return LoopExit::Cancelled;
            }
        };
        let msg = match frame {
            Some(Ok(msg)) => msg,
            Some(Err(err)) => {
                tracing::warn!(error = %err, "discord gateway read error before hello");
                return LoopExit::Reconnect {
                    reset_session: false,
                    was_healthy: ready_at.is_some(),
                    uptime_healthy: is_uptime_healthy(ready_at),
                };
            }
            None => {
                tracing::warn!("discord gateway closed unexpectedly before hello");
                return LoopExit::Reconnect {
                    reset_session: false,
                    was_healthy: ready_at.is_some(),
                    uptime_healthy: is_uptime_healthy(ready_at),
                };
            }
        };
        if let WsMessage::Close(cf) = msg {
            if let Some(frame) = cf {
                let code: u16 = frame.code.into();
                if code == 4014 && allow_content_fallback {
                    return LoopExit::RetryWithoutMessageContent;
                }
                if let Some(reason) = is_fatal_close_code(code) {
                    return LoopExit::Fatal(DomainError::unavailable(reason));
                }
                return LoopExit::Reconnect {
                    reset_session: is_reset_session_close_code(code),
                    was_healthy: ready_at.is_some(),
                    uptime_healthy: is_uptime_healthy(ready_at),
                };
            }
            return LoopExit::Reconnect {
                reset_session: false,
                was_healthy: ready_at.is_some(),
                uptime_healthy: is_uptime_healthy(ready_at),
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

    let is_resume =
        !sess.session_id.is_empty() && !sess.resume_url.is_empty() && sess.seq.is_some();
    let init_payload = if is_resume {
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
                "intents": intents,
                "properties": {
                    "os": std::env::consts::OS,
                    "browser": "rachibot",
                    "device": "rachibot"
                }
            }
        })
    };
    if !matches!(
        tokio::time::timeout(
            SEND_TIMEOUT,
            write.send(WsMessage::Text(init_payload.to_string().into()))
        )
        .await,
        Ok(Ok(()))
    ) {
        return LoopExit::Reconnect {
            reset_session: false,
            was_healthy: ready_at.is_some(),
            uptime_healthy: is_uptime_healthy(ready_at),
        };
    }
    if !is_resume {
        budget.consume_identify();
    }

    let hb_dur = Duration::from_millis(hello_interval_ms);
    let mut hb_timer = tokio::time::interval_at(tokio::time::Instant::now() + hb_dur / 4, hb_dur);
    hb_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut acked = true;

    loop {
        tokio::select! {
            () = cancel.cancelled() => {
                let _ = tokio::time::timeout(close_timeout, write.send(WsMessage::Close(None))).await;
                return LoopExit::Cancelled;
            }
            _ = hb_timer.tick() => {
                if !acked {
                    tracing::warn!("discord heartbeat ACK missed; reconnecting");
                    send_reconnect_close(&mut write, close_timeout).await;
                    return LoopExit::Reconnect {
                        reset_session: false,
                        was_healthy: ready_at.is_some(),
                        uptime_healthy: is_uptime_healthy(ready_at),
                    };
                }
                acked = false;
                let hb = HeartbeatPayload {
                    op: 1,
                    d: sess.seq,
                };
                if let Ok(raw) = serde_json::to_string(&hb)
                    && !matches!(
                        tokio::time::timeout(SEND_TIMEOUT, write.send(WsMessage::Text(raw.into()))).await,
                        Ok(Ok(()))
                    )
                {
                    return LoopExit::Reconnect {
                        reset_session: false,
                        was_healthy: ready_at.is_some(),
                        uptime_healthy: is_uptime_healthy(ready_at),
                    };
                }
            }
            frame = read.next() => {
                let msg = match frame {
                    Some(Ok(msg)) => msg,
                    Some(Err(err)) => {
                        tracing::warn!(error = %err, "discord gateway read error");
                        return LoopExit::Reconnect {
                            reset_session: false,
                            was_healthy: ready_at.is_some(),
                            uptime_healthy: is_uptime_healthy(ready_at),
                        };
                    }
                    None => {
                        tracing::warn!("discord gateway stream ended unexpectedly");
                        return LoopExit::Reconnect {
                            reset_session: false,
                            was_healthy: ready_at.is_some(),
                            uptime_healthy: is_uptime_healthy(ready_at),
                        };
                    }
                };
                match msg {
                    WsMessage::Text(txt) => {
                        let header = match serde_json::from_str::<GatewayHeader>(&txt) {
                            Ok(h) => h,
                            Err(err) => {
                                tracing::warn!(error = %err, "discord gateway header decode failed");
                                continue;
                            }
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
                        let payload = match serde_json::from_str::<GatewayPayload>(&txt) {
                            Ok(p) => p,
                            Err(err) => {
                                tracing::warn!(error = %err, "discord gateway payload decode failed");
                                continue;
                            }
                        };
                        match payload.op {
                            0 => {
                                if matches!(payload.t.as_deref(), Some("READY" | "RESUMED"))
                                    && ready_at.is_none()
                                {
                                    ready_at = Some(tokio::time::Instant::now());
                                }
                                handle_dispatch(bot, sess, payload.t.as_deref(), payload.d);
                            }
                            1 => {
                                let hb = HeartbeatPayload {
                                    op: 1,
                                    d: sess.seq,
                                };
                                if let Ok(raw) = serde_json::to_string(&hb)
                                    && !matches!(
                                        tokio::time::timeout(SEND_TIMEOUT, write.send(WsMessage::Text(raw.into()))).await,
                                        Ok(Ok(()))
                                    )
                                {
                                    return LoopExit::Reconnect {
                                        reset_session: false,
                                        was_healthy: ready_at.is_some(),
                                        uptime_healthy: is_uptime_healthy(ready_at),
                                    };
                                }
                            }
                            7 => {
                                tracing::info!("discord gateway requested reconnect");
                                send_reconnect_close(&mut write, close_timeout).await;
                                return LoopExit::Reconnect {
                                    reset_session: false,
                                    was_healthy: ready_at.is_some(),
                                    uptime_healthy: is_uptime_healthy(ready_at),
                                };
                            }
                            9 => {
                                let resumable = payload.d.as_ref().and_then(serde_json::Value::as_bool).unwrap_or(false);
                                tracing::warn!(resumable, "discord gateway invalid session");
                                if resumable {
                                    send_reconnect_close(&mut write, close_timeout).await;
                                }
                                return LoopExit::Reconnect {
                                    reset_session: !resumable,
                                    was_healthy: ready_at.is_some(),
                                    uptime_healthy: is_uptime_healthy(ready_at),
                                };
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
                            if code == 4014 && allow_content_fallback {
                                return LoopExit::RetryWithoutMessageContent;
                            }
                            if let Some(reason) = is_fatal_close_code(code) {
                                return LoopExit::Fatal(DomainError::unavailable(reason));
                            }
                            reset_session = is_reset_session_close_code(code);
                            tracing::warn!(code, reason = %frame.reason, reset_session, "discord gateway closed");
                        }
                        return LoopExit::Reconnect {
                            reset_session,
                            was_healthy: ready_at.is_some(),
                            uptime_healthy: is_uptime_healthy(ready_at),
                        };
                    }
                    WsMessage::Ping(data) => {
                        if !matches!(
                            tokio::time::timeout(SEND_TIMEOUT, write.send(WsMessage::Pong(data))).await,
                            Ok(Ok(()))
                        ) {
                            return LoopExit::Reconnect {
                                reset_session: false,
                                was_healthy: ready_at.is_some(),
                                uptime_healthy: is_uptime_healthy(ready_at),
                            };
                        }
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
        Some("READY") => match serde_json::from_value::<ReadyData>(data) {
            Ok(ready) => {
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
            Err(err) => tracing::warn!(error = %err, "discord READY decode failed"),
        },
        Some("RESUMED") => {
            tracing::info!("discord gateway session resumed");
        }
        Some("MESSAGE_CREATE") => match serde_json::from_value::<DcMessage>(data) {
            Ok(msg) => bot.spawn_message(msg),
            Err(err) => tracing::warn!(error = %err, "discord MESSAGE_CREATE decode failed"),
        },
        Some("INTERACTION_CREATE") => match serde_json::from_value::<DcInteraction>(data) {
            Ok(inter) => bot.spawn_interaction(inter),
            Err(err) => tracing::warn!(error = %err, "discord INTERACTION_CREATE decode failed"),
        },
        _ => {}
    }
}

#[cfg(test)]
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
        // Unhealthy reconnect clears resume_url, session_id, and seq together so we never send op:6 without resume_url.
        sess.on_reconnect(false, false);
        assert_eq!(sess.resume_url, "");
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

    #[test]
    fn gateway_bot_resp_and_identify_budget_honor_session_start_limit() {
        let resp: crate::discord::types::GatewayBotResp = serde_json::from_str(
            r#"{
                "url": "wss://gateway.discord.gg",
                "session_start_limit": {
                    "total": 1000,
                    "remaining": 1,
                    "reset_after": 5000,
                    "max_concurrency": 1
                }
            }"#,
        )
        .unwrap();
        let limit = resp.session_start_limit.unwrap();
        assert_eq!(limit.remaining, 1);

        let now = tokio::time::Instant::now();
        let mut budget = IdentifyBudget::default();
        budget.record(&limit, now);
        assert_eq!(budget.exhaustion_wait(now), None);

        budget.consume_identify();
        assert_eq!(budget.remaining, Some(0));
        let wait = budget.exhaustion_wait(now).unwrap();
        assert!(wait <= Duration::from_secs(5) && wait > Duration::ZERO);
        assert_eq!(budget.exhaustion_wait(now + Duration::from_secs(6)), None);
    }

    #[tokio::test]
    async fn drive_connection_retries_without_message_content_on_4014() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;
        use tokio_tungstenite::tungstenite::protocol::CloseFrame;
        use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            let hello = serde_json::json!({
                "op": 10,
                "d": { "heartbeat_interval": 45_000 }
            });
            ws.send(WsMessage::Text(hello.to_string().into()))
                .await
                .unwrap();

            let identify_msg = ws.next().await.unwrap().unwrap();
            let WsMessage::Text(txt) = identify_msg else {
                panic!("expected Identify text frame, got {identify_msg:?}");
            };
            let payload: serde_json::Value = serde_json::from_str(&txt).unwrap();
            assert_eq!(payload["op"], 2);
            assert_eq!(payload["d"]["intents"], DISCORD_INTENTS);

            let close = CloseFrame {
                code: CloseCode::from(4014),
                reason: "disallowed intent".into(),
            };
            ws.send(WsMessage::Close(Some(close))).await.unwrap();
        });

        let app = crate::testing::TestApp::with_config(|cfg| {
            cfg.discord.bot_token = rb_infra::config::Secret::from("test-discord-token");
        });
        let bot = Arc::new(DiscordBot::new(Arc::clone(app.engine())));
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (ws_stream, _) = tokio_tungstenite::client_async(format!("ws://{addr}/"), tcp)
            .await
            .unwrap();
        let mut sess = GatewaySession::default();
        let mut budget = IdentifyBudget::default();
        let cancel = CancellationToken::new();

        let exit = tokio::time::timeout(
            Duration::from_secs(5),
            drive_connection(
                &bot,
                ws_stream,
                &mut sess,
                &mut budget,
                DISCORD_INTENTS,
                true,
                &cancel,
            ),
        )
        .await
        .unwrap();
        assert!(matches!(exit, LoopExit::RetryWithoutMessageContent));
        server.await.unwrap();
    }
}
