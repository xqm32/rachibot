//! Thin `reqwest`-based Discord REST v10 client reusing `Runtime::http::trusted`.

use std::fmt;

use bytes::Bytes;
use rb_core::i18n::LocaleTable;
use rb_core::media::truncate_chars;
use rb_core::{ActionButton, DomainError, ErrorKind, Result};
use reqwest::Client;
use reqwest::header::{AUTHORIZATION, USER_AGENT};
use reqwest::multipart::{Form, Part as MultipartPart};
use serde::de::DeserializeOwned;

use crate::edge::discord::types::{DcSentMessage, GatewayBotResp};
use crate::infra::{read_bytes_limited, resolve_mime_type};

const DISCORD_API_BASE: &str = "https://discord.com/api/v10";
const DISCORD_UA: &str = "DiscordBot (https://github.com/xqm32/rachibot, 3.0.0)";
const MAX_DISCORD_RESP_BYTES: usize = 12 << 20;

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
    auth_header: String,
    http: Client,
}

impl fmt::Debug for DiscordApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscordApi")
            .field("configured", &self.configured())
            .finish()
    }
}

impl DiscordApi {
    /// Creates a new Discord REST API client reusing a pooled [`Client`].
    pub fn new(token: &str, http: Client) -> Self {
        let trimmed = token.trim();
        let auth_header = if trimmed.is_empty() {
            String::new()
        } else {
            format!("Bot {trimmed}")
        };
        Self { auth_header, http }
    }

    pub fn configured(&self) -> bool {
        !self.auth_header.is_empty()
    }

    /// Queries the recommended Gateway WebSocket URL via `GET /gateway/bot`.
    pub async fn get_gateway_bot(&self) -> Result<String> {
        let resp: GatewayBotResp = self
            .request_json(reqwest::Method::GET, "/gateway/bot", None::<&()>)
            .await?;
        if resp.url.trim().is_empty() {
            return Err(DomainError::unavailable(
                "discord /gateway/bot returned empty url",
            ));
        }
        Ok(resp.url)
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
            .request_json(reqwest::Method::PUT, &path, Some(&commands))
            .await?;
        Ok(())
    }

    /// Triggers typing indicator in a Discord channel (best-effort).
    pub async fn trigger_typing(&self, channel_id: &str) -> Result<()> {
        let path = format!("/channels/{channel_id}/typing");
        let _: serde_json::Value = self
            .request_json(reqwest::Method::POST, &path, Some(&serde_json::json!({})))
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
            serde_json::Value::String(content.to_string()),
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
            serde_json::Value::String(content.to_string()),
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
                Some(&serde_json::Value::Object(body)),
            )
            .await?;
        Ok(())
    }

    /// Deletes a channel message (best-effort cleanup).
    pub async fn delete_message(&self, channel_id: &str, message_id: &str) -> Result<()> {
        let path = format!("/channels/{channel_id}/messages/{message_id}");
        let _: serde_json::Value = self
            .request_json(reqwest::Method::DELETE, &path, None::<&()>)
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
                serde_json::Value::String(caption.to_string()),
            );
        }
        if let Some(mid) = reply_to.filter(|s| !s.is_empty()) {
            payload.insert(
                "message_reference".to_string(),
                serde_json::json!({ "message_id": mid, "fail_if_not_exists": false }),
            );
        }
        let path = format!("/channels/{channel_id}/messages");
        self.post_multipart_file(
            &path,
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
            .request_json(reqwest::Method::POST, &path, Some(&body))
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
            serde_json::Value::String(content.to_string()),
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
                Some(&serde_json::Value::Object(body)),
            )
            .await?;
        Ok(())
    }

    /// Deletes the original deferred interaction response (`@original`).
    pub async fn delete_interaction_original(&self, app_id: &str, token: &str) -> Result<()> {
        let path = format!("/webhooks/{app_id}/{token}/messages/@original");
        let _: serde_json::Value = self
            .request_json(reqwest::Method::DELETE, &path, None::<&()>)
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
        let mut body = serde_json::Map::new();
        body.insert(
            "content".to_string(),
            serde_json::Value::String(content.to_string()),
        );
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
                serde_json::Value::String(caption.to_string()),
            );
        }
        let path = format!("/webhooks/{app_id}/{token}");
        self.post_multipart_file(
            &path,
            &serde_json::Value::Object(payload),
            filename,
            bytes,
            true,
        )
        .await
    }

    /// Downloads a Discord attachment URL up to `max_bytes` without forwarding bot auth headers.
    pub async fn download_attachment(
        &self,
        url: &str,
        hint_mime: Option<&str>,
        max_bytes: usize,
    ) -> Result<(Bytes, String)> {
        let resp = self
            .http
            .get(url)
            .header(USER_AGENT, DISCORD_UA)
            .send()
            .await
            .map_err(|e| {
                let err_s = e.to_string();
                DomainError::i18n_tpl(
                    ErrorKind::Unavailable,
                    |loc| TEXT.get(loc).download_failed,
                    &[("err", &err_s)],
                )
            })?;
        let status = resp.status();
        let data = read_bytes_limited(resp, max_bytes).await.map_err(|err| {
            let mb = (max_bytes >> 20).max(1).to_string();
            DomainError::i18n_tpl(err.kind(), |loc| TEXT.get(loc).file_too_big, &[("mb", &mb)])
        })?;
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
        let fallback = hint_mime.unwrap_or("application/octet-stream");
        let mime = resolve_mime_type("", fallback, &data);
        Ok((data, mime))
    }

    async fn post_multipart_file(
        &self,
        path: &str,
        payload_json: &serde_json::Value,
        filename: &str,
        bytes: Bytes,
        webhook: bool,
    ) -> Result<()> {
        let payload_str = serde_json::to_string(payload_json).unwrap_or_else(|_| "{}".to_string());
        let form = Form::new().text("payload_json", payload_str).part(
            "files[0]",
            MultipartPart::bytes(bytes.to_vec()).file_name(filename.to_string()),
        );
        let url = format!("{DISCORD_API_BASE}{path}");
        let mut req = self
            .http
            .post(&url)
            .header(USER_AGENT, DISCORD_UA)
            .multipart(form);
        if !webhook {
            req = req.header(AUTHORIZATION, &self.auth_header);
        }
        let resp = req.send().await.map_err(|e| {
            DomainError::wrap(ErrorKind::Unavailable, format!("discord {path}: {e}"), e)
        })?;
        let status = resp.status();
        let resp_bytes = read_bytes_limited(resp, MAX_DISCORD_RESP_BYTES).await?;
        decode_discord_json::<serde_json::Value>(status.as_u16(), &resp_bytes)?;
        Ok(())
    }

    async fn request_json<P: serde::Serialize, T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&P>,
    ) -> Result<T> {
        let url = format!("{DISCORD_API_BASE}{path}");
        let mut req = self
            .http
            .request(method, &url)
            .header(USER_AGENT, DISCORD_UA);
        if !path.starts_with("/webhooks/") && !path.starts_with("/interactions/") {
            req = req.header(AUTHORIZATION, &self.auth_header);
        }
        if let Some(payload) = body {
            req = req.json(payload);
        }
        let resp = req.send().await.map_err(|e| {
            DomainError::wrap(ErrorKind::Unavailable, format!("discord {path}: {e}"), e)
        })?;
        let status = resp.status();
        let bytes = read_bytes_limited(resp, MAX_DISCORD_RESP_BYTES).await?;
        decode_discord_json(status.as_u16(), &bytes)
    }
}

fn decode_discord_json<T: DeserializeOwned>(status: u16, bytes: &[u8]) -> Result<T> {
    if status == 204 || bytes.is_empty() {
        return serde_json::from_slice(b"null").map_err(|e| {
            DomainError::wrap(
                ErrorKind::Unavailable,
                format!("decode discord empty response (status {status}): {e}"),
                e,
            )
        });
    }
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
/// Discord caps action rows at 5 rows and 5 buttons per row, `label` at 80 chars, and `custom_id` at 100 chars.
pub fn build_components(buttons: &[Vec<ActionButton>]) -> Vec<serde_json::Value> {
    let mut rows = Vec::new();
    for row in buttons.iter().take(5) {
        let mut comps = Vec::new();
        for btn in row {
            if btn.label.is_empty() || btn.data.is_empty() {
                continue;
            }
            comps.push(serde_json::json!({
                "type": 2,
                "style": 2,
                "label": truncate_chars(&btn.label, 80),
                "custom_id": truncate_chars(&btn.data, 100),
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
