//! Thin `reqwest`-based Discord REST v10 client reusing [`HttpClients`].

use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use rb_core::i18n::LocaleTable;
use rb_core::media::truncate_chars;
use rb_core::{ActionButton, DomainError, ErrorKind, Result};
use reqwest::header::{AUTHORIZATION, USER_AGENT};
use reqwest::multipart::{Form, Part as MultipartPart};
use serde::de::DeserializeOwned;

use crate::edge::discord::types::{DcSentMessage, GatewayBotResp};
use crate::infra::{HttpClients, read_bytes_limited_for, resolve_mime_type};

const DISCORD_API_BASE: &str = "https://discord.com/api/v10";
const DISCORD_UA: &str = "DiscordBot (https://github.com/xqm32/rachibot, 3.0.0)";
const MAX_DISCORD_RESP_BYTES: usize = 12 << 20;
const DISCORD_API_TIMEOUT: Duration = Duration::from_secs(20);
const DISCORD_FILE_TIMEOUT: Duration = Duration::from_secs(60);
const DISCORD_MAX_RATE_LIMIT_RETRIES: u8 = 2;

struct DiscordApiText {
    file_too_big: &'static str,
    download_failed: &'static str,
    download_status_failed: &'static str,
}

static TEXT: LocaleTable<DiscordApiText> = LocaleTable {
    zh: &DiscordApiText {
        file_too_big: "❌ 文件过大（上限 {mb} MB）",
        download_failed: "下载 Discord 附件失败: {err}",
        download_status_failed: "下载 Discord 附件失败（状态码 {status}）",
    },
    en: &DiscordApiText {
        file_too_big: "❌ File too large (max {mb} MB)",
        download_failed: "Failed to download Discord attachment: {err}",
        download_status_failed: "Failed to download Discord attachment (status {status})",
    },
};

/// Thin async client for `https://discord.com/api/v10`.
#[derive(Clone)]
pub struct DiscordApi {
    api_base: String,
    auth_header: String,
    http: HttpClients,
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

    /// Queries the recommended Gateway WebSocket URL and `session_start_limit` via `GET /gateway/bot`.
    pub async fn get_gateway_bot(&self) -> Result<GatewayBotResp> {
        let resp: GatewayBotResp = self
            .request_json(
                reqwest::Method::GET,
                "/gateway/bot",
                "/gateway/bot",
                None::<&()>,
            )
            .await?;
        if resp.url.trim().is_empty() {
            return Err(DomainError::unavailable(
                "discord /gateway/bot returned empty url",
            ));
        }
        Ok(resp)
    }

    /// Registers global Discord Slash Commands (`/x`, `/todo`, `/vote`, `/card`, `/7s`, `/help`).
    pub async fn register_global_commands(&self, app_id: &str) -> Result<()> {
        let commands = serde_json::json!([
            {
                "name": "x",
                "description": "AI chat or skill command (e.g. /g hello, news, match)",
                "type": 1,
                "options": [{
                    "name": "input",
                    "description": "DSL route, prompt, or command arguments",
                    "type": 3,
                    "required": false
                }]
            },
            {
                "name": "todo",
                "description": "View or manage todos in natural language",
                "type": 1,
                "options": [{
                    "name": "input",
                    "description": "Leave empty to view board, or enter natural language request",
                    "type": 3,
                    "required": false
                }]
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
                    "description": "卡牌名称",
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
                    "required": false
                }]
            }
        ]);
        let path = format!("/applications/{app_id}/commands");
        let _: serde_json::Value = self
            .request_json(
                reqwest::Method::PUT,
                &path,
                "/applications/{id}/commands",
                Some(&commands),
            )
            .await?;
        Ok(())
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
        buttons: &[Vec<ActionButton>],
    ) -> Result<String> {
        let mut body = serde_json::Map::new();
        body.insert(
            "content".to_string(),
            serde_json::Value::String(truncate_chars(content, 2000).to_string()),
        );
        if let Some(mid) = reply_to.filter(|s| !s.is_empty()) {
            body.insert(
                "message_reference".to_string(),
                serde_json::json!({ "message_id": mid, "fail_if_not_exists": false }),
            );
        }
        let components = build_components(buttons);
        if !components.is_empty() {
            body.insert(
                "components".to_string(),
                serde_json::Value::Array(components),
            );
        }
        let path = format!("/channels/{channel_id}/messages");
        let sent: DcSentMessage = self
            .request_json(
                reqwest::Method::POST,
                &path,
                "/channels/{id}/messages",
                Some(&serde_json::Value::Object(body)),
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
        buttons: &[Vec<ActionButton>],
    ) -> Result<()> {
        let mut body = serde_json::Map::new();
        body.insert(
            "content".to_string(),
            serde_json::Value::String(truncate_chars(content, 2000).to_string()),
        );
        body.insert(
            "components".to_string(),
            serde_json::Value::Array(build_components(buttons)),
        );
        let path = format!("/channels/{channel_id}/messages/{message_id}");
        let _: serde_json::Value = self
            .request_json(
                reqwest::Method::PATCH,
                &path,
                "/channels/{id}/messages/{mid}",
                Some(&serde_json::Value::Object(body)),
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
            }
        });
        let _: serde_json::Value = self
            .request_json(
                reqwest::Method::POST,
                &path,
                "/interactions/{id}/callback",
                Some(&body),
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
        buttons: &[Vec<ActionButton>],
    ) -> Result<()> {
        let mut body = serde_json::Map::new();
        body.insert(
            "content".to_string(),
            serde_json::Value::String(truncate_chars(content, 2000).to_string()),
        );
        body.insert(
            "components".to_string(),
            serde_json::Value::Array(build_components(buttons)),
        );
        let path = format!("/webhooks/{app_id}/{token}/messages/@original");
        let _: serde_json::Value = self
            .request_json(
                reqwest::Method::PATCH,
                &path,
                "/webhooks/{id}/messages/@original",
                Some(&serde_json::Value::Object(body)),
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
        buttons: &[Vec<ActionButton>],
    ) -> Result<()> {
        self.send_interaction_followup_inner(app_id, token, content, buttons, false)
            .await
    }

    /// Sends an ephemeral interaction followup message visible only to the invoking user (`flags: 64`).
    pub async fn send_interaction_ephemeral_followup(
        &self,
        app_id: &str,
        token: &str,
        content: &str,
        buttons: &[Vec<ActionButton>],
    ) -> Result<()> {
        self.send_interaction_followup_inner(app_id, token, content, buttons, true)
            .await
    }

    async fn send_interaction_followup_inner(
        &self,
        app_id: &str,
        token: &str,
        content: &str,
        buttons: &[Vec<ActionButton>],
        ephemeral: bool,
    ) -> Result<()> {
        let mut body = serde_json::Map::new();
        body.insert(
            "content".to_string(),
            serde_json::Value::String(truncate_chars(content, 2000).to_string()),
        );
        if ephemeral {
            body.insert("flags".to_string(), serde_json::Value::from(64));
        }
        let components = build_components(buttons);
        if !components.is_empty() {
            body.insert(
                "components".to_string(),
                serde_json::Value::Array(components),
            );
        }
        let path = format!("/webhooks/{app_id}/{token}");
        let _: serde_json::Value = self
            .request_json(
                reqwest::Method::POST,
                &path,
                "/webhooks/{id}",
                Some(&serde_json::Value::Object(body)),
            )
            .await?;
        Ok(())
    }

    /// Uploads a file as an interaction followup.
    pub async fn send_interaction_file(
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
        let path = format!("/webhooks/{app_id}/{token}");
        self.send_multipart_file(
            reqwest::Method::POST,
            &path,
            "/webhooks/{id}",
            &serde_json::Value::Object(payload),
            filename,
            bytes,
            true,
        )
        .await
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

    #[allow(clippy::too_many_arguments)]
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
        let form = Form::new().text("payload_json", payload_str).part(
            "files[0]",
            MultipartPart::stream_with_length(bytes, len).file_name(filename.to_string()),
        );
        let url = format!("{}{path}", self.api_base);
        let mut req = self
            .http
            .trusted
            .request(method, &url)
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
        let status = resp.status();
        let resp_bytes = read_bytes_limited_for("Discord", resp, MAX_DISCORD_RESP_BYTES).await?;
        decode_discord_json::<serde_json::Value>(status.as_u16(), &resp_bytes)?;
        Ok(())
    }

    async fn request_json<P: serde::Serialize, T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        route: &'static str,
        body: Option<&P>,
    ) -> Result<T> {
        let url = format!("{}{path}", self.api_base);
        let is_public_interaction =
            path.starts_with("/webhooks/") || path.starts_with("/interactions/");
        let mut attempt = 0u8;

        loop {
            let mut req = self
                .http
                .trusted
                .request(method.clone(), &url)
                .timeout(DISCORD_API_TIMEOUT)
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
            let header_retry = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<f64>().ok());
            let bytes = read_bytes_limited_for("Discord", resp, MAX_DISCORD_RESP_BYTES).await?;

            if status == 429 && attempt < DISCORD_MAX_RATE_LIMIT_RETRIES {
                let body_retry = serde_json::from_slice::<serde_json::Value>(&bytes)
                    .ok()
                    .and_then(|v| v.get("retry_after")?.as_f64());
                attempt += 1;
                let wait = sanitize_retry_after_secs(body_retry, header_retry)
                    + rb_core::media::jitter_duration(Duration::ZERO, Duration::from_millis(250));
                tokio::time::sleep(wait).await;
                continue;
            }

            return decode_discord_json(status, &bytes);
        }
    }
}

fn sanitize_retry_after_secs(body_retry: Option<f64>, header_retry: Option<f64>) -> Duration {
    let wait = body_retry
        .filter(|v| v.is_finite())
        .or_else(|| header_retry.filter(|v| v.is_finite()))
        .unwrap_or(1.0)
        .clamp(0.1, 10.0);
    Duration::from_secs_f64(wait)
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
        let detail = String::from_utf8_lossy(bytes);
        return Err(DomainError::new(
            ErrorKind::from_http_status(status).kind,
            format!(
                "discord api error ({status}): {}",
                truncate_chars(&detail, 240)
            ),
        )
        .with_http_status(status));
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

/// Converts [`ActionButton`] rows to Discord `ActionRow` (`type: 1`) + Secondary Button (`type: 2`, `style: 2`) JSON.
///
/// Discord caps action rows at 5 rows and 5 buttons per row, `label` at 80 chars, and `custom_id`
/// at 100 chars (must be unique per message).
pub fn build_components(buttons: &[Vec<ActionButton>]) -> Vec<serde_json::Value> {
    let mut rows = Vec::new();
    let mut seen_custom_ids = std::collections::HashSet::new();
    for row in buttons {
        if rows.len() == 5 {
            break;
        }
        let mut comps = Vec::new();
        for btn in row {
            if btn.label.is_empty()
                || btn.data.is_empty()
                || btn.data.chars().count() > 100
                || !seen_custom_ids.insert(btn.data.as_str())
            {
                continue;
            }
            comps.push(serde_json::json!({
                "type": 2,
                "style": 2,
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn decode_discord_json_checks_error_status_before_empty_body() {
        let err = decode_discord_json::<()>(500, b"").unwrap_err();
        assert_eq!(err.upstream_status(), Some(500));
        assert_eq!(err.spec().http_status, 502);
        let err_400 = decode_discord_json::<serde_json::Value>(400, b"").unwrap_err();
        assert_eq!(err_400.upstream_status(), Some(400));
        assert_eq!(err_400.spec().http_status, 400);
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
            Duration::from_secs(1)
        );
        assert_eq!(
            sanitize_retry_after_secs(Some(f64::INFINITY), Some(2.5)),
            Duration::from_secs_f64(2.5)
        );
        assert_eq!(
            sanitize_retry_after_secs(None, Some(f64::NEG_INFINITY)),
            Duration::from_secs(1)
        );
        assert_eq!(
            sanitize_retry_after_secs(Some(-3.0), None),
            Duration::from_millis(100)
        );
        assert_eq!(
            sanitize_retry_after_secs(Some(99.0), None),
            Duration::from_secs(10)
        );
    }

    #[tokio::test]
    async fn edit_interaction_original_file_sends_patch_multipart_without_bot_auth() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end = loop {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
                let n = sock.read(&mut tmp).await.unwrap();
                assert!(n != 0, "unexpected EOF before HTTP headers completed");
                buf.extend_from_slice(&tmp[..n]);
            };

            let hdr_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
            let content_len = hdr_text
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while buf.len() < header_end + content_len {
                let n = sock.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }

            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            )
            .await
            .unwrap();
            let _ = sock.shutdown().await;
            (hdr_text, buf.split_off(header_end))
        });

        let api = DiscordApi::new("secret-bot-token", HttpClients::new().unwrap())
            .with_api_base(format!("http://{addr}"));
        api.edit_interaction_original_file(
            "app1",
            "tok1",
            "card.webp",
            Bytes::from_static(b"RIFFwebp"),
            "",
        )
        .await
        .unwrap();

        let (hdr_text, body_bytes) = server.await.unwrap();
        let mut lines = hdr_text.lines();
        let req_line = lines.next().unwrap();
        assert!(
            req_line.starts_with("PATCH /webhooks/app1/tok1/messages/@original "),
            "req_line={req_line}"
        );
        for hdr in lines {
            assert!(
                !hdr.to_ascii_lowercase().starts_with("authorization:"),
                "unexpected auth header on webhook request: {hdr}"
            );
        }
        let body_text = String::from_utf8_lossy(&body_bytes);
        assert!(body_text.contains("payload_json"), "body={body_text}");
        assert!(body_text.contains("\"attachments\""), "body={body_text}");
        assert!(body_text.contains("\"card.webp\""), "body={body_text}");
        assert!(body_text.contains("RIFFwebp"), "body={body_text}");
    }
}
