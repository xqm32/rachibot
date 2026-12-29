//! Thin `reqwest`-based Discord REST v10 client reusing [`HttpClients`].

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use rb_core::media::truncate_chars;
use rb_core::{ActionButton, DomainError, ErrorKind, Result, locale_text};
use reqwest::header::{AUTHORIZATION, USER_AGENT};
use reqwest::multipart::{Form, Part as MultipartPart};
use serde::de::DeserializeOwned;

use crate::discord::types::{DcSentMessage, GatewayBotResp};
use rb_infra::{HttpClients, read_bytes_limited_for, resolve_mime_type};

const DISCORD_API_BASE: &str = "https://discord.com/api/v10";
const DISCORD_UA: &str = concat!(
    "DiscordBot (https://github.com/xqm32/rachibot, ",
    env!("CARGO_PKG_VERSION"),
    ")"
);
const MAX_DISCORD_RESP_BYTES: usize = 12 << 20;
const DISCORD_API_TIMEOUT: Duration = Duration::from_secs(20);
const DISCORD_FILE_TIMEOUT: Duration = Duration::from_secs(60);
const DISCORD_MAX_RATE_LIMIT_RETRIES: u8 = 2;
const DISCORD_MAX_RETRY_WAIT_SECS: f64 = 35.0;

static MONO_EPOCH: OnceLock<Instant> = OnceLock::new();

fn now_mono_ms() -> u64 {
    let epoch = *MONO_EPOCH.get_or_init(Instant::now);
    u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[derive(Clone, Copy)]
enum RequestPolicy {
    BestEffort,
    InteractionAck,
    Delivery,
}

impl RequestPolicy {
    const fn timeout(self) -> Duration {
        match self {
            Self::BestEffort => Duration::from_secs(5),
            Self::InteractionAck => Duration::from_millis(3500),
            Self::Delivery => DISCORD_API_TIMEOUT,
        }
    }

    const fn max_retries(self) -> u8 {
        match self {
            Self::BestEffort | Self::InteractionAck => 0,
            Self::Delivery => DISCORD_MAX_RATE_LIMIT_RETRIES,
        }
    }
}

locale_text!(TEXT => {
    file_too_big: {
        zh: "❌ 文件过大（上限 {mb} MB）",
        en: "❌ File too large (max {mb} MB)",
    },
    download_failed: {
        zh: "下载 Discord 附件失败: {err}",
        en: "Failed to download Discord attachment: {err}",
    },
    download_status_failed: {
        zh: "下载 Discord 附件失败（状态码 {status}）",
        en: "Failed to download Discord attachment (status {status})",
    },
});

fn no_mentions() -> serde_json::Value {
    serde_json::json!({ "parse": [] })
}

fn build_message_body(
    content: &str,
    embeds: &[serde_json::Value],
    always_embeds: bool,
    buttons: &[Vec<ActionButton>],
    always_components: bool,
) -> serde_json::Map<String, serde_json::Value> {
    let mut body = serde_json::Map::new();
    body.insert(
        "content".to_string(),
        serde_json::Value::String(truncate_chars(content, 2000).to_string()),
    );
    body.insert("allowed_mentions".to_string(), no_mentions());
    if always_embeds || !embeds.is_empty() {
        body.insert(
            "embeds".to_string(),
            serde_json::Value::Array(embeds.to_vec()),
        );
    }
    let components = build_components(buttons);
    if always_components || !components.is_empty() {
        body.insert(
            "components".to_string(),
            serde_json::Value::Array(components),
        );
    }
    body
}

/// Thin async client for `https://discord.com/api/v10`.
#[derive(Clone)]
pub struct DiscordApi {
    api_base: String,
    auth_header: String,
    http: HttpClients,
    global_pause_until_ms: Arc<AtomicU64>,
}

impl fmt::Debug for DiscordApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscordApi")
            .field("configured", &self.configured())
            .finish()
    }
}

impl DiscordApi {
    /// Creates a new Discord REST API client reusing pooled [`HttpClients`].
    pub fn new(token: &str, http: HttpClients) -> Self {
        let trimmed = token.trim();
        let auth_header = if trimmed.is_empty() {
            String::new()
        } else {
            format!("Bot {trimmed}")
        };
        Self {
            api_base: DISCORD_API_BASE.to_string(),
            auth_header,
            http,
            global_pause_until_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_api_base(mut self, base: impl Into<String>) -> Self {
        self.api_base = base.into();
        self
    }

    pub fn configured(&self) -> bool {
        !self.auth_header.is_empty()
    }

    fn record_global_pause(&self, wait: Duration) {
        let wait_ms = u64::try_from(wait.as_millis())
            .unwrap_or(35_000)
            .min(35_000);
        let until = now_mono_ms().saturating_add(wait_ms);
        self.global_pause_until_ms
            .fetch_max(until, Ordering::Relaxed);
    }

    async fn wait_global_pause(&self, policy: RequestPolicy) -> Result<()> {
        loop {
            let until = self.global_pause_until_ms.load(Ordering::Relaxed);
            let now = now_mono_ms();
            if until <= now {
                return Ok(());
            }
            if matches!(policy, RequestPolicy::BestEffort) {
                return Err(
                    DomainError::rate_limited("discord global rate limit active")
                        .with_http_status(429),
                );
            }
            let rem = Duration::from_millis((until - now).min(35_000))
                + rb_core::media::jitter_duration(Duration::ZERO, Duration::from_millis(250));
            tokio::time::sleep(rem).await;
        }
    }

    /// Queries the recommended Gateway WebSocket URL and `session_start_limit` via `GET /gateway/bot`.
    pub async fn get_gateway_bot(&self) -> Result<GatewayBotResp> {
        let resp: GatewayBotResp = self
            .request_json(
                reqwest::Method::GET,
                "/gateway/bot",
                "/gateway/bot",
                None::<&()>,
                RequestPolicy::Delivery,
            )
            .await?;
        if resp.url.trim().is_empty() {
            return Err(DomainError::unavailable(
                "discord /gateway/bot returned empty url",
            ));
        }
        Ok(resp)
    }

    /// Registers global Discord Slash Commands (`/x`, `/todo`, `/vote`, `/card`, `/7s`, `/help`)
    /// and Message Context Menus (`Ask Rachibot`, `Add to Todo`), falling back without user-install
    /// fields if Discord rejects them with HTTP 400 for guild-only apps.
    pub async fn register_global_commands(&self, app_id: &str) -> Result<()> {
        let path = format!("/applications/{app_id}/commands");
        let commands = build_global_commands_payload(true);
        match self
            .request_json::<_, serde_json::Value>(
                reqwest::Method::PUT,
                &path,
                "/applications/{id}/commands",
                Some(&commands),
                RequestPolicy::Delivery,
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(err) if err.upstream_status() == Some(400) => {
                tracing::warn!(
                    error = %err,
                    "discord rejected user-install command fields with HTTP 400; retrying guild-compatible payload"
                );
                let fallback = build_global_commands_payload(false);
                let _: serde_json::Value = self
                    .request_json(
                        reqwest::Method::PUT,
                        &path,
                        "/applications/{id}/commands",
                        Some(&fallback),
                        RequestPolicy::Delivery,
                    )
                    .await?;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    /// Triggers typing indicator in a Discord channel (best-effort).
    pub async fn trigger_typing(&self, channel_id: &str) -> Result<()> {
        let path = format!("/channels/{channel_id}/typing");
        let _: serde_json::Value = self
            .request_json(
                reqwest::Method::POST,
                &path,
                "/channels/{id}/typing",
                Some(&serde_json::json!({})),
                RequestPolicy::BestEffort,
            )
            .await?;
        Ok(())
    }

    /// Sends a message to a Discord channel and returns its created message ID.
    pub async fn send_message(
        &self,
        channel_id: &str,
        reply_to: Option<&str>,
        content: &str,
        embeds: &[serde_json::Value],
        buttons: &[Vec<ActionButton>],
    ) -> Result<String> {
        self.send_message_with_policy(
            channel_id,
            reply_to,
            content,
            embeds,
            buttons,
            RequestPolicy::Delivery,
        )
        .await
    }

    /// Sends a best-effort streaming preview message with short timeout and no retries.
    pub async fn send_message_best_effort(
        &self,
        channel_id: &str,
        reply_to: Option<&str>,
        content: &str,
        embeds: &[serde_json::Value],
        buttons: &[Vec<ActionButton>],
    ) -> Result<String> {
        self.send_message_with_policy(
            channel_id,
            reply_to,
            content,
            embeds,
            buttons,
            RequestPolicy::BestEffort,
        )
        .await
    }

    async fn send_message_with_policy(
        &self,
        channel_id: &str,
        reply_to: Option<&str>,
        content: &str,
        embeds: &[serde_json::Value],
        buttons: &[Vec<ActionButton>],
        policy: RequestPolicy,
    ) -> Result<String> {
        let mut body = build_message_body(content, embeds, false, buttons, false);
        if let Some(mid) = reply_to.filter(|s| !s.is_empty()) {
            body.insert(
                "message_reference".to_string(),
                serde_json::json!({ "message_id": mid, "fail_if_not_exists": false }),
            );
        }
        let path = format!("/channels/{channel_id}/messages");
        let sent: DcSentMessage = self
            .request_json(
                reqwest::Method::POST,
                &path,
                "/channels/{id}/messages",
                Some(&serde_json::Value::Object(body)),
                policy,
            )
            .await?;
        Ok(sent.id)
    }

    /// Edits an existing channel message in place.
    pub async fn edit_message(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
        embeds: &[serde_json::Value],
        buttons: &[Vec<ActionButton>],
    ) -> Result<()> {
        self.edit_message_with_policy(
            channel_id,
            message_id,
            content,
            embeds,
            buttons,
            RequestPolicy::Delivery,
        )
        .await
    }

    /// Edits a channel preview message best-effort with short timeout and no retries.
    pub async fn edit_message_best_effort(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
        embeds: &[serde_json::Value],
        buttons: &[Vec<ActionButton>],
    ) -> Result<()> {
        self.edit_message_with_policy(
            channel_id,
            message_id,
            content,
            embeds,
            buttons,
            RequestPolicy::BestEffort,
        )
        .await
    }

    async fn edit_message_with_policy(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
        embeds: &[serde_json::Value],
        buttons: &[Vec<ActionButton>],
        policy: RequestPolicy,
    ) -> Result<()> {
        let body = build_message_body(content, embeds, true, buttons, true);
        let path = format!("/channels/{channel_id}/messages/{message_id}");
        let _: serde_json::Value = self
            .request_json(
                reqwest::Method::PATCH,
                &path,
                "/channels/{id}/messages/{mid}",
                Some(&serde_json::Value::Object(body)),
                policy,
            )
            .await?;
        Ok(())
    }

    /// Deletes a channel message (best-effort cleanup).
    pub async fn delete_message(&self, channel_id: &str, message_id: &str) -> Result<()> {
        let path = format!("/channels/{channel_id}/messages/{message_id}");
        let _: serde_json::Value = self
            .request_json(
                reqwest::Method::DELETE,
                &path,
                "/channels/{id}/messages/{mid}",
                None::<&()>,
                RequestPolicy::BestEffort,
            )
            .await?;
        Ok(())
    }

    /// Sends raw file bytes (e.g., rendered WebP card) via multipart upload to a channel.
    pub async fn send_file_bytes(
        &self,
        channel_id: &str,
        reply_to: Option<&str>,
        filename: &str,
        bytes: Bytes,
        caption: &str,
    ) -> Result<()> {
        let mut payload = serde_json::Map::new();
        if !caption.trim().is_empty() {
            payload.insert(
                "content".to_string(),
                serde_json::Value::String(truncate_chars(caption, 2000).to_string()),
            );
        }
        payload.insert("allowed_mentions".to_string(), no_mentions());
        if let Some(mid) = reply_to.filter(|s| !s.is_empty()) {
            payload.insert(
                "message_reference".to_string(),
                serde_json::json!({ "message_id": mid, "fail_if_not_exists": false }),
            );
        }
        let path = format!("/channels/{channel_id}/messages");
        self.send_multipart_file(
            reqwest::Method::POST,
            &path,
            "/channels/{id}/messages",
            &serde_json::Value::Object(payload),
            filename,
            bytes,
            false,
        )
        .await
    }

    /// Acknowledges an interaction with deferred state (`5` = slash thinking, `6` = update message).
    pub async fn defer_interaction(
        &self,
        interaction_id: &str,
        token: &str,
        update_message: bool,
    ) -> Result<()> {
        let kind: u8 = if update_message { 6 } else { 5 };
        let path = format!("/interactions/{interaction_id}/{token}/callback");
        let body = serde_json::json!({ "type": kind });
        let _: serde_json::Value = self
            .request_json(
                reqwest::Method::POST,
                &path,
                "/interactions/{id}/callback",
                Some(&body),
                RequestPolicy::InteractionAck,
            )
            .await?;
        Ok(())
    }

    /// Sends an immediate autocomplete callback (`type: 8`, max 25 choices, 100-char caps).
    pub async fn respond_autocomplete(
        &self,
        interaction_id: &str,
        token: &str,
        choices: &[(String, String)],
    ) -> Result<()> {
        let items: Vec<serde_json::Value> = choices
            .iter()
            .filter(|(name, value)| !name.trim().is_empty() && !value.trim().is_empty())
            .take(25)
            .map(|(name, value)| {
                serde_json::json!({
                    "name": truncate_chars(name, 100),
                    "value": truncate_chars(value, 100),
                })
            })
            .collect();
        let path = format!("/interactions/{interaction_id}/{token}/callback");
        let body = serde_json::json!({
            "type": 8,
            "data": { "choices": items }
        });
        let _: serde_json::Value = self
            .request_json(
                reqwest::Method::POST,
                &path,
                "/interactions/{id}/callback",
                Some(&body),
                RequestPolicy::InteractionAck,
            )
            .await?;
        Ok(())
    }

    /// Sends an immediate ephemeral response (`type: 4`, `flags: 64`) to an interaction.
    pub async fn respond_interaction_ephemeral(
        &self,
        interaction_id: &str,
        token: &str,
        content: &str,
    ) -> Result<()> {
        let path = format!("/interactions/{interaction_id}/{token}/callback");
        let body = serde_json::json!({
            "type": 4,
            "data": {
                "content": truncate_chars(content, 2000),
                "flags": 64,
                "allowed_mentions": no_mentions(),
            }
        });
        let _: serde_json::Value = self
            .request_json(
                reqwest::Method::POST,
                &path,
                "/interactions/{id}/callback",
                Some(&body),
                RequestPolicy::InteractionAck,
            )
            .await?;
        Ok(())
    }

    /// Edits the original deferred interaction response (`@original`).
    pub async fn edit_interaction_original(
        &self,
        app_id: &str,
        token: &str,
        content: &str,
        embeds: &[serde_json::Value],
        buttons: &[Vec<ActionButton>],
    ) -> Result<()> {
        self.edit_interaction_original_with_policy(
            app_id,
            token,
            content,
            embeds,
            buttons,
            RequestPolicy::Delivery,
        )
        .await
    }

    /// Edits the original deferred interaction response best-effort for streaming previews.
    pub async fn edit_interaction_original_best_effort(
        &self,
        app_id: &str,
        token: &str,
        content: &str,
        embeds: &[serde_json::Value],
        buttons: &[Vec<ActionButton>],
    ) -> Result<()> {
        self.edit_interaction_original_with_policy(
            app_id,
            token,
            content,
            embeds,
            buttons,
            RequestPolicy::BestEffort,
        )
        .await
    }

    async fn edit_interaction_original_with_policy(
        &self,
        app_id: &str,
        token: &str,
        content: &str,
        embeds: &[serde_json::Value],
        buttons: &[Vec<ActionButton>],
        policy: RequestPolicy,
    ) -> Result<()> {
        let body = build_message_body(content, embeds, true, buttons, true);
        let path = format!("/webhooks/{app_id}/{token}/messages/@original");
        let _: serde_json::Value = self
            .request_json(
                reqwest::Method::PATCH,
                &path,
                "/webhooks/{id}/messages/@original",
                Some(&serde_json::Value::Object(body)),
                policy,
            )
            .await?;
        Ok(())
    }

    /// Deletes the original deferred interaction response (`@original`).
    pub async fn delete_interaction_original(&self, app_id: &str, token: &str) -> Result<()> {
        let path = format!("/webhooks/{app_id}/{token}/messages/@original");
        let _: serde_json::Value = self
            .request_json(
                reqwest::Method::DELETE,
                &path,
                "/webhooks/{id}/messages/@original",
                None::<&()>,
                RequestPolicy::BestEffort,
            )
            .await?;
        Ok(())
    }

    /// Sends an interaction followup message.
    pub async fn send_interaction_followup(
        &self,
        app_id: &str,
        token: &str,
        content: &str,
        embeds: &[serde_json::Value],
        buttons: &[Vec<ActionButton>],
    ) -> Result<()> {
        self.send_interaction_followup_inner(app_id, token, content, embeds, buttons, false)
            .await
    }

    /// Sends an ephemeral interaction followup message visible only to the invoking user (`flags: 64`).
    pub async fn send_interaction_ephemeral_followup(
        &self,
        app_id: &str,
        token: &str,
        content: &str,
        embeds: &[serde_json::Value],
        buttons: &[Vec<ActionButton>],
    ) -> Result<()> {
        self.send_interaction_followup_inner(app_id, token, content, embeds, buttons, true)
            .await
    }

    async fn send_interaction_followup_inner(
        &self,
        app_id: &str,
        token: &str,
        content: &str,
        embeds: &[serde_json::Value],
        buttons: &[Vec<ActionButton>],
        ephemeral: bool,
    ) -> Result<()> {
        let mut body = build_message_body(content, embeds, false, buttons, false);
        if ephemeral {
            body.insert("flags".to_string(), serde_json::Value::from(64));
        }
        let path = format!("/webhooks/{app_id}/{token}");
        let _: serde_json::Value = self
            .request_json(
                reqwest::Method::POST,
                &path,
                "/webhooks/{id}",
                Some(&serde_json::Value::Object(body)),
                RequestPolicy::Delivery,
            )
            .await?;
        Ok(())
    }

    /// Edits the original deferred interaction response (`@original`) with a multipart file upload.
    pub async fn edit_interaction_original_file(
        &self,
        app_id: &str,
        token: &str,
        filename: &str,
        bytes: Bytes,
        caption: &str,
    ) -> Result<()> {
        let mut payload = serde_json::Map::new();
        if !caption.trim().is_empty() {
            payload.insert(
                "content".to_string(),
                serde_json::Value::String(truncate_chars(caption, 2000).to_string()),
            );
        }
        payload.insert("allowed_mentions".to_string(), no_mentions());
        payload.insert(
            "attachments".to_string(),
            serde_json::json!([{ "id": 0, "filename": filename }]),
        );
        let path = format!("/webhooks/{app_id}/{token}/messages/@original");
        self.send_multipart_file(
            reqwest::Method::PATCH,
            &path,
            "/webhooks/{id}/messages/@original",
            &serde_json::Value::Object(payload),
            filename,
            bytes,
            true,
        )
        .await
    }

    /// Downloads a Discord attachment URL via the SSRF-guarded public pool without bot auth headers.
    pub async fn download_attachment(
        &self,
        url: &str,
        hint_mime: Option<&str>,
        expected_size: Option<u64>,
        max_bytes: usize,
    ) -> Result<(Bytes, String)> {
        let mb = (max_bytes >> 20).max(1).to_string();
        if expected_size.is_some_and(|sz| usize::try_from(sz).is_ok_and(|n| n > max_bytes)) {
            return Err(DomainError::i18n_tpl(
                ErrorKind::InvalidInput,
                |loc| TEXT.get(loc).file_too_big,
                &[("mb", &mb)],
            ));
        }
        if !is_allowed_discord_cdn_url(url) {
            return Err(DomainError::bad_input("disallowed attachment host"));
        }

        let _media_permit = self.http.acquire_media_permit().await?;
        let resp = self
            .http
            .public_get(url)?
            .timeout(DISCORD_FILE_TIMEOUT)
            .header(USER_AGENT, DISCORD_UA)
            .send()
            .await
            .map_err(|e| {
                let err_s = e.without_url().to_string();
                DomainError::i18n_tpl(
                    ErrorKind::Unavailable,
                    |loc| TEXT.get(loc).download_failed,
                    &[("err", &err_s)],
                )
            })?;
        let status = resp.status();
        if !status.is_success() {
            let code = status.as_u16();
            let code_s = code.to_string();
            return Err(DomainError::i18n_tpl(
                ErrorKind::Unavailable,
                |loc| TEXT.get(loc).download_status_failed,
                &[("status", &code_s)],
            )
            .with_http_status(code));
        }
        let data = read_bytes_limited_for("Discord", resp, max_bytes)
            .await
            .map_err(|err| {
                if err.kind() == ErrorKind::InvalidInput {
                    DomainError::i18n_tpl(
                        ErrorKind::InvalidInput,
                        |loc| TEXT.get(loc).file_too_big,
                        &[("mb", &mb)],
                    )
                } else {
                    err
                }
            })?;
        let fallback = hint_mime.unwrap_or("application/octet-stream");
        let mime = resolve_mime_type("", fallback, &data);
        Ok((data, mime))
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal Discord multipart upload helper mirrors REST parameters"
    )]
    async fn send_multipart_file(
        &self,
        method: reqwest::Method,
        path: &str,
        route: &'static str,
        payload_json: &serde_json::Value,
        filename: &str,
        bytes: Bytes,
        webhook: bool,
    ) -> Result<()> {
        let payload_str = serde_json::to_string(payload_json).unwrap_or_else(|_| "{}".to_string());
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let url = format!("{}{path}", self.api_base);
        let mut attempt = 0u8;

        loop {
            if !webhook {
                self.wait_global_pause(RequestPolicy::Delivery).await?;
            }
            let form = Form::new().text("payload_json", payload_str.clone()).part(
                "files[0]",
                MultipartPart::stream_with_length(bytes.clone(), len)
                    .file_name(filename.to_string()),
            );
            let mut req = self
                .http
                .trusted
                .request(method.clone(), &url)
                .timeout(DISCORD_FILE_TIMEOUT)
                .header(USER_AGENT, DISCORD_UA)
                .multipart(form);
            if !webhook {
                req = req.header(AUTHORIZATION, &self.auth_header);
            }
            let resp = req.send().await.map_err(|e| {
                let clean = e.without_url();
                DomainError::wrap(
                    ErrorKind::Unavailable,
                    format!("discord {route}: {clean}"),
                    clean,
                )
            })?;
            let status = resp.status().as_u16();
            let header_retry = header_retry_after(&resp);
            let header_global = header_is_global_rate_limit(&resp);
            let resp_bytes =
                read_bytes_limited_for("Discord", resp, MAX_DISCORD_RESP_BYTES).await?;

            if status == 429 {
                let raw_wait = retry_after_wait_opt(&resp_bytes, header_retry);
                let is_global = header_global || body_is_global_rate_limit(&resp_bytes);
                tracing::warn!(
                    route,
                    is_global,
                    attempt,
                    wait_ms = raw_wait.map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                    "discord API rate limited"
                );
                if is_global {
                    self.record_global_pause(
                        raw_wait.unwrap_or(Duration::from_secs_f64(DISCORD_MAX_RETRY_WAIT_SECS)),
                    );
                }
                if let Some(wait) = raw_wait
                    && attempt < DISCORD_MAX_RATE_LIMIT_RETRIES
                {
                    attempt += 1;
                    tokio::time::sleep(wait).await;
                    continue;
                }
            }

            decode_discord_json::<serde_json::Value>(status, &resp_bytes)?;
            return Ok(());
        }
    }

    async fn request_json<P: serde::Serialize, T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        route: &'static str,
        body: Option<&P>,
        policy: RequestPolicy,
    ) -> Result<T> {
        let url = format!("{}{path}", self.api_base);
        let is_public_interaction =
            path.starts_with("/webhooks/") || path.starts_with("/interactions/");
        let mut attempt = 0u8;

        loop {
            if !is_public_interaction {
                self.wait_global_pause(policy).await?;
            }
            let mut req = self
                .http
                .trusted
                .request(method.clone(), &url)
                .timeout(policy.timeout())
                .header(USER_AGENT, DISCORD_UA);
            if !is_public_interaction {
                req = req.header(AUTHORIZATION, &self.auth_header);
            }
            if let Some(payload) = body {
                req = req.json(payload);
            }
            let resp = req.send().await.map_err(|e| {
                let clean = e.without_url();
                DomainError::wrap(
                    ErrorKind::Unavailable,
                    format!("discord {route}: {clean}"),
                    clean,
                )
            })?;
            let status = resp.status().as_u16();
            let header_retry = header_retry_after(&resp);
            let header_global = header_is_global_rate_limit(&resp);
            let bytes = read_bytes_limited_for("Discord", resp, MAX_DISCORD_RESP_BYTES).await?;

            if status == 429 {
                let raw_wait = retry_after_wait_opt(&bytes, header_retry);
                let is_global = header_global || body_is_global_rate_limit(&bytes);
                tracing::warn!(
                    route,
                    is_global,
                    attempt,
                    wait_ms = raw_wait.map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                    "discord API rate limited"
                );
                if is_global {
                    self.record_global_pause(
                        raw_wait.unwrap_or(Duration::from_secs_f64(DISCORD_MAX_RETRY_WAIT_SECS)),
                    );
                }
                if let Some(wait) = raw_wait
                    && attempt < policy.max_retries()
                {
                    attempt += 1;
                    tokio::time::sleep(wait).await;
                    continue;
                }
            }

            return decode_discord_json(status, &bytes);
        }
    }
}

fn header_retry_after(resp: &reqwest::Response) -> Option<f64> {
    resp.headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
}

fn header_is_global_rate_limit(resp: &reqwest::Response) -> bool {
    resp.headers()
        .get("x-ratelimit-global")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("true"))
}

fn body_is_global_rate_limit(bytes: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|v| v.get("global")?.as_bool())
        .unwrap_or(false)
}

fn retry_after_wait_opt(bytes: &[u8], header_retry: Option<f64>) -> Option<Duration> {
    let body_retry = serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|v| v.get("retry_after")?.as_f64());
    sanitize_retry_after_secs(body_retry, header_retry)
        .map(|d| d + rb_core::media::jitter_duration(Duration::ZERO, Duration::from_millis(250)))
}

fn sanitize_retry_after_secs(
    body_retry: Option<f64>,
    header_retry: Option<f64>,
) -> Option<Duration> {
    let raw = body_retry
        .filter(|v| v.is_finite())
        .or_else(|| header_retry.filter(|v| v.is_finite()))
        .unwrap_or(1.0);
    if raw > DISCORD_MAX_RETRY_WAIT_SECS {
        return None;
    }
    Some(Duration::from_secs_f64(raw.max(0.1)))
}

fn is_allowed_discord_cdn_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed.host_str().is_some_and(|h| {
            h.eq_ignore_ascii_case("cdn.discordapp.com")
                || h.eq_ignore_ascii_case("media.discordapp.net")
        })
}

fn decode_discord_json<T: DeserializeOwned>(status: u16, bytes: &[u8]) -> Result<T> {
    if status >= 400 {
        let msg = if let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes)
            && let Some(m) = v.get("message").and_then(serde_json::Value::as_str)
        {
            match v.get("code").and_then(serde_json::Value::as_i64) {
                Some(code) => format!(
                    "discord api error ({status}, code {code}): {}",
                    truncate_chars(m, 240)
                ),
                None => format!("discord api error ({status}): {}", truncate_chars(m, 240)),
            }
        } else {
            let detail = String::from_utf8_lossy(bytes);
            format!(
                "discord api error ({status}): {}",
                truncate_chars(&detail, 240)
            )
        };
        return Err(
            DomainError::new(ErrorKind::from_http_status(status).kind, msg)
                .with_http_status(status),
        );
    }
    if status == 204 || bytes.is_empty() {
        return serde_json::from_slice(b"null").map_err(|e| {
            DomainError::wrap(
                ErrorKind::Unavailable,
                format!("decode discord empty response (status {status}): {e}"),
                e,
            )
        });
    }
    serde_json::from_slice(bytes).map_err(|e| {
        DomainError::wrap(
            ErrorKind::Unavailable,
            format!("decode discord response (status {status}): {e}"),
            e,
        )
    })
}

/// Converts [`ActionButton`] rows to Discord `ActionRow` (`type: 1`) + styled Button (`type: 2`) JSON.
///
/// Discord caps action rows at 5 rows and 5 buttons per row, `label` at 80 chars, and `custom_id`
/// at 100 chars (must be unique per message).
pub fn build_components(buttons: &[Vec<ActionButton>]) -> Vec<serde_json::Value> {
    use crate::common::{UiButtonStyle, infer_button_style};

    let mut rows = Vec::new();
    let mut seen_custom_ids = std::collections::HashSet::new();
    for row in buttons {
        if rows.len() == 5 {
            break;
        }
        let mut comps = Vec::new();
        for btn in row {
            if btn.label.trim().is_empty()
                || btn.data.is_empty()
                || btn.data.chars().count() > 100
                || !seen_custom_ids.insert(btn.data.as_str())
            {
                continue;
            }
            let style: u8 = match infer_button_style(&btn.data) {
                UiButtonStyle::Primary => 1,
                UiButtonStyle::Default => 2,
                UiButtonStyle::Success => 3,
                UiButtonStyle::Danger => 4,
            };
            comps.push(serde_json::json!({
                "type": 2,
                "style": style,
                "label": truncate_chars(&btn.label, 80),
                "custom_id": btn.data,
            }));
            if comps.len() == 5 {
                break;
            }
        }
        if !comps.is_empty() {
            rows.push(serde_json::json!({
                "type": 1,
                "components": comps,
            }));
        }
    }
    rows
}

fn build_global_commands_payload(include_user_install: bool) -> serde_json::Value {
    let mut cmds = serde_json::json!([
        {
            "name": "x",
            "description": "AI chat or skill command (e.g. /g hello, news, match)",
            "type": 1,
            "options": [
                {
                    "name": "input",
                    "description": "DSL route, prompt, or command arguments",
                    "type": 3,
                    "required": false,
                    "autocomplete": true
                },
                {
                    "name": "file",
                    "description": "Optional image or PDF attachment",
                    "type": 11,
                    "required": false
                }
            ]
        },
        {
            "name": "todo",
            "description": "View or manage todos in natural language",
            "type": 1,
            "options": [
                {
                    "name": "input",
                    "description": "Leave empty to view board, or enter natural language request",
                    "type": 3,
                    "required": false
                },
                {
                    "name": "file",
                    "description": "Optional image or PDF attachment",
                    "type": 11,
                    "required": false
                }
            ]
        },
        {
            "name": "vote",
            "description": "Start, inspect, vote on, or close a group poll",
            "type": 1,
            "options": [{
                "name": "input",
                "description": "topic | opt1 | opt2, option number, or close",
                "type": 3,
                "required": false
            }]
        },
        {
            "name": "card",
            "description": "Lookup Genius Invokation TCG card (EN)",
            "type": 1,
            "options": [{
                "name": "query",
                "description": "Card name",
                "type": 3,
                "required": true
            }]
        },
        {
            "name": "7s",
            "description": "Lookup Genius Invokation TCG card (ZH)",
            "type": 1,
            "options": [{
                "name": "query",
                "description": "Card name (ZH)",
                "description_localizations": {
                    "zh-CN": "卡牌名称",
                    "zh-TW": "卡牌名稱"
                },
                "type": 3,
                "required": true
            }]
        },
        {
            "name": "help",
            "description": "Show quick guide, category commands, or ask AI",
            "type": 1,
            "options": [{
                "name": "topic",
                "description": "Category, command name, full, or question",
                "type": 3,
                "required": false,
                "autocomplete": true
            }]
        },
        {
            "name": "Ask Rachibot",
            "type": 3
        },
        {
            "name": "Add to Todo",
            "type": 3
        }
    ]);
    if include_user_install && let Some(arr) = cmds.as_array_mut() {
        for cmd in arr {
            if let Some(obj) = cmd.as_object_mut() {
                obj.insert("integration_types".to_string(), serde_json::json!([0, 1]));
                obj.insert("contexts".to_string(), serde_json::json!([0, 1, 2]));
            }
        }
    }
    cmds
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_infra::test_support::{MockHttpServer, MockResponse, shared_http};

    #[tokio::test]
    async fn global_commands_and_autocomplete_payload_constraints() {
        let cmds = build_global_commands_payload(true);
        let arr = cmds.as_array().unwrap();
        assert_eq!(arr.len(), 8);
        for cmd in arr {
            assert_eq!(cmd["integration_types"], serde_json::json!([0, 1]));
            assert_eq!(cmd["contexts"], serde_json::json!([0, 1, 2]));
        }
        let guild_cmds = build_global_commands_payload(false);
        for cmd in guild_cmds.as_array().unwrap() {
            assert!(cmd.get("integration_types").is_none());
            assert!(cmd.get("contexts").is_none());
        }
        let x_cmd = arr.iter().find(|c| c["name"] == "x").unwrap();
        assert_eq!(x_cmd["options"][0]["autocomplete"], true);
        let help_cmd = arr.iter().find(|c| c["name"] == "help").unwrap();
        assert_eq!(help_cmd["options"][0]["autocomplete"], true);
        assert!(
            arr.iter()
                .any(|c| c["name"] == "Ask Rachibot" && c["type"] == 3)
        );
        assert!(
            arr.iter()
                .any(|c| c["name"] == "Add to Todo" && c["type"] == 3)
        );

        let srv =
            MockHttpServer::spawn_handler(|_, _| MockResponse::status(204, "No Content", "", ""))
                .await
                .unwrap();
        let api = DiscordApi::new("tok", shared_http().unwrap()).with_api_base(srv.url());
        let long_name = "a".repeat(120);
        let long_val = "b".repeat(120);
        let mut choices: Vec<(String, String)> = (0..30)
            .map(|i| (format!("{i}-{long_name}"), format!("{i}-{long_val}")))
            .collect();
        choices.push(("  ".to_string(), "skip".to_string()));
        api.respond_autocomplete("int1", "tok1", &choices)
            .await
            .unwrap();
        let reqs = srv.requests();
        assert_eq!(reqs.len(), 1);
        let body: serde_json::Value = serde_json::from_str(&reqs[0].body).unwrap();
        assert_eq!(body["type"], 8);
        let list = body["data"]["choices"].as_array().unwrap();
        assert_eq!(list.len(), 25);
        assert_eq!(list[0]["name"].as_str().unwrap().chars().count(), 100);
        assert_eq!(list[0]["value"].as_str().unwrap().chars().count(), 100);
    }

    #[tokio::test]
    async fn register_global_commands_falls_back_without_user_install_on_400() {
        let srv = MockHttpServer::spawn_sequence(vec![
            MockResponse::status(
                400,
                "Bad Request",
                "application/json",
                r#"{"code":50035,"message":"Invalid Form Body"}"#,
            ),
            MockResponse::json("[]"),
        ])
        .await
        .unwrap();
        let api = DiscordApi::new("tok", shared_http().unwrap()).with_api_base(srv.url());
        api.register_global_commands("app123").await.unwrap();
        let reqs = srv.requests();
        assert_eq!(reqs.len(), 2);
        let first: serde_json::Value = serde_json::from_str(&reqs[0].body).unwrap();
        let second: serde_json::Value = serde_json::from_str(&reqs[1].body).unwrap();
        assert!(first[0].get("integration_types").is_some());
        assert!(first[0].get("contexts").is_some());
        assert!(second[0].get("integration_types").is_none());
        assert!(second[0].get("contexts").is_none());
    }

    #[test]
    fn decode_discord_json_checks_error_status_before_empty_body() {
        let err = decode_discord_json::<()>(500, b"").unwrap_err();
        assert_eq!(err.upstream_status(), Some(500));
        assert_eq!(err.spec().http_status, 502);
        let err_400 = decode_discord_json::<serde_json::Value>(
            400,
            br#"{"code":50035,"message":"Invalid Form Body","errors":{"secret":"dump"}}"#,
        )
        .unwrap_err();
        assert_eq!(err_400.upstream_status(), Some(400));
        assert_eq!(err_400.spec().http_status, 400);
        let msg = err_400.to_string();
        assert!(msg.contains("50035") && msg.contains("Invalid Form Body"));
        assert!(!msg.contains("secret"));
        decode_discord_json::<()>(204, b"").unwrap();
    }

    #[test]
    fn allowed_discord_cdn_url_filters_schemes_and_hosts() {
        assert!(is_allowed_discord_cdn_url(
            "https://cdn.discordapp.com/attachments/1/2/a.png"
        ));
        assert!(is_allowed_discord_cdn_url(
            "https://media.discordapp.net/attachments/1/2/a.webp"
        ));
        assert!(!is_allowed_discord_cdn_url(
            "http://cdn.discordapp.com/attachments/1/2/a.png"
        ));
        assert!(!is_allowed_discord_cdn_url(
            "https://cdn.discordapp.com.evil.com/a.png"
        ));
        assert!(!is_allowed_discord_cdn_url("http://169.254.169.254/latest"));
    }

    #[test]
    fn sanitize_retry_after_handles_nan_infinity_and_clamping() {
        assert_eq!(
            sanitize_retry_after_secs(Some(f64::NAN), Some(f64::NAN)),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            sanitize_retry_after_secs(Some(f64::INFINITY), Some(2.5)),
            Some(Duration::from_secs_f64(2.5))
        );
        assert_eq!(
            sanitize_retry_after_secs(None, Some(f64::NEG_INFINITY)),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            sanitize_retry_after_secs(Some(-3.0), None),
            Some(Duration::from_millis(100))
        );
        assert_eq!(sanitize_retry_after_secs(Some(99.0), None), None);
    }

    #[tokio::test]
    async fn edit_interaction_original_file_sends_patch_multipart_without_bot_auth() {
        let server = MockHttpServer::spawn_sequence(vec![MockResponse::json("{}")])
            .await
            .unwrap();
        let api =
            DiscordApi::new("secret-bot-token", shared_http().unwrap()).with_api_base(server.url());
        api.edit_interaction_original_file(
            "app1",
            "tok1",
            "card.webp",
            Bytes::from_static(b"RIFFwebp"),
            "",
        )
        .await
        .unwrap();

        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        let req = &reqs[0];
        assert!(
            req.request_line
                .starts_with("PATCH /webhooks/app1/tok1/messages/@original "),
            "req_line={}",
            req.request_line
        );
        assert!(
            !req.header_contains_ci("authorization:"),
            "unexpected auth header on webhook request: {}",
            req.headers
        );
        assert!(req.body.contains("payload_json"), "body={}", req.body);
        assert!(
            req.body.contains("\"allowed_mentions\""),
            "body={}",
            req.body
        );
        assert!(req.body.contains("\"attachments\""), "body={}", req.body);
        assert!(req.body.contains("\"card.webp\""), "body={}", req.body);
        assert!(req.body.contains("RIFFwebp"), "body={}", req.body);
    }

    #[tokio::test]
    async fn send_message_429_retry_and_allowed_mentions_and_defer_edit() {
        let server = MockHttpServer::spawn_sequence(vec![
            MockResponse::status(
                429,
                "Too Many Requests",
                "application/json",
                r#"{"retry_after":0.01}"#,
            ),
            MockResponse::json(r#"{"id":"m1","channel_id":"c1"}"#),
            MockResponse::json("{}"),
            MockResponse::json("{}"),
        ])
        .await
        .unwrap();
        let api =
            DiscordApi::new("secret-bot-token", shared_http().unwrap()).with_api_base(server.url());
        let sent = api
            .send_message("c1", Some("orig"), "hello @everyone", &[], &[])
            .await
            .unwrap();
        assert_eq!(sent, "m1");
        api.defer_interaction("int1", "tok1", false).await.unwrap();
        api.edit_interaction_original("app1", "tok1", "updated", &[], &[])
            .await
            .unwrap();

        let reqs = server.requests();
        assert_eq!(reqs.len(), 4);
        assert_eq!(reqs[0].path(), "/channels/c1/messages");
        assert_eq!(reqs[1].path(), "/channels/c1/messages");
        let send_body: serde_json::Value = serde_json::from_str(&reqs[1].body).unwrap();
        assert_eq!(
            send_body["allowed_mentions"]["parse"],
            serde_json::json!([])
        );
        assert!(
            reqs[2]
                .path()
                .starts_with("/interactions/int1/tok1/callback")
        );
        assert_eq!(reqs[3].method(), "PATCH");
        assert_eq!(reqs[3].path(), "/webhooks/app1/tok1/messages/@original");
    }

    #[test]
    fn build_components_maps_semantic_button_styles() {
        let rows = build_components(&[vec![
            ActionButton {
                label: "Rollback".to_string(),
                data: "hri:42:#sys".to_string(),
            },
            ActionButton {
                label: "Done".to_string(),
                data: "t:d:3:u1".to_string(),
            },
            ActionButton {
                label: "Log".to_string(),
                data: "log:1".to_string(),
            },
            ActionButton {
                label: "Card".to_string(),
                data: "c:zh:Klee".to_string(),
            },
            ActionButton {
                label: "Status".to_string(),
                data: "v:status".to_string(),
            },
        ]]);
        let btns = rows[0]["components"].as_array().unwrap();
        assert_eq!(btns[0]["style"], 4);
        assert_eq!(btns[1]["style"], 3);
        assert_eq!(btns[2]["style"], 1);
        assert_eq!(btns[3]["style"], 1);
        assert_eq!(btns[4]["style"], 1);

        let rows2 = build_components(&[vec![
            ActionButton {
                label: "Vote 1".to_string(),
                data: "v:1".to_string(),
            },
            ActionButton {
                label: "List".to_string(),
                data: "t:ls".to_string(),
            },
        ]]);
        let btns2 = rows2[0]["components"].as_array().unwrap();
        assert_eq!(btns2[0]["style"], 2);
        assert_eq!(btns2[1]["style"], 2);
    }
}
