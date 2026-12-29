//! Thin `reqwest`-based Telegram Bot HTTP API adapter reusing `Runtime::http::trusted`.

use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use rb_core::{ActionButton, DomainError, ErrorKind, Result, locale_text};
use reqwest::multipart::{Form, Part as MultipartPart};
use serde::{Serialize, de::DeserializeOwned};

use crate::render::count_http_urls;
use crate::render::telegram::{MAX_TELEGRAM_CHARS, telegram_html_to_plain};
use crate::telegram::types::{
    ApiResponse, BotMe, EphemeralMessageParameters, FileInfo, InlineButton, InlineKeyboardMarkup,
    LinkPreviewOptions, ReplyTarget, SentMessage, Update,
};
use rb_infra::{HttpClients, read_bytes_limited_for, resolve_mime_type};

locale_text!(TEXT => {
    file_too_big: { zh: "❌ 文件过大（上限 {mb} MB）", en: "❌ File too large (max {mb} MB)" },
    empty_file_path: {
        zh: "Telegram 返回了空文件路径",
        en: "Telegram returned an empty file path",
    },
    download_failed: {
        zh: "下载 Telegram 文件失败: {err}",
        en: "Failed to download Telegram file: {err}",
    },
    download_status_failed: {
        zh: "下载 Telegram 文件失败（状态码 {status}）",
        en: "Failed to download Telegram file (status {status})",
    },
});

const MAX_TG_RESP_BYTES: usize = 12 << 20;
const TG_API_TIMEOUT: Duration = Duration::from_secs(20);
const TG_BEST_EFFORT_TIMEOUT: Duration = Duration::from_secs(5);
const TG_FILE_TIMEOUT: Duration = Duration::from_secs(60);
const TG_MAX_RATE_LIMIT_RETRIES: u8 = 2;
const TG_MAX_RETRY_WAIT_SECS: u64 = 35;

#[derive(Clone, Copy)]
enum RequestPolicy {
    BestEffort,
    Delivery,
}

impl RequestPolicy {
    const fn timeout(self) -> Duration {
        match self {
            Self::BestEffort => TG_BEST_EFFORT_TIMEOUT,
            Self::Delivery => TG_API_TIMEOUT,
        }
    }

    const fn max_retries(self) -> u8 {
        match self {
            Self::BestEffort => 0,
            Self::Delivery => TG_MAX_RATE_LIMIT_RETRIES,
        }
    }
}

fn should_disable_link_preview(text: &str, parse_html: bool) -> bool {
    if parse_html {
        count_http_urls(&telegram_html_to_plain(text)) >= 2
    } else {
        count_http_urls(text) >= 2
    }
}

/// Thin async client for `https://api.telegram.org/bot<token>`.
#[derive(Clone)]
pub struct TelegramApi {
    token: String,
    api_base: String,
    file_base: String,
    http: HttpClients,
}

impl fmt::Debug for TelegramApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramApi")
            .field("configured", &self.configured())
            .finish()
    }
}

impl TelegramApi {
    /// Creates a new Telegram Bot API client reusing an existing pooled [`HttpClients`].
    pub fn new(token: impl Into<String>, http: HttpClients) -> Self {
        let token = token.into();
        let api_base = format!("https://api.telegram.org/bot{token}");
        let file_base = format!("https://api.telegram.org/file/bot{token}");
        Self {
            token,
            api_base,
            file_base,
            http,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_bases(
        token: impl Into<String>,
        api_base: impl Into<String>,
        file_base: impl Into<String>,
        http: HttpClients,
    ) -> Self {
        Self {
            token: token.into(),
            api_base: api_base.into().trim_end_matches('/').to_string(),
            file_base: file_base.into().trim_end_matches('/').to_string(),
            http,
        }
    }

    pub fn configured(&self) -> bool {
        !self.token.trim().is_empty()
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Queries the bot's own username via `getMe`.
    pub async fn get_me(&self) -> Result<String> {
        let me: BotMe = self.call_json("getMe", &serde_json::json!({})).await?;
        Ok(me.username)
    }

    /// Long-polls Telegram `getUpdates`.
    pub async fn get_updates(&self, offset: i64, timeout_secs: u64) -> Result<Vec<Update>> {
        self.call_json_with_timeout(
            "getUpdates",
            &serde_json::json!({
                "offset": offset,
                "timeout": timeout_secs,
                "allowed_updates": ["message", "callback_query", "stopped_message_generation"],
            }),
            Duration::from_secs(timeout_secs.saturating_add(15)),
            TG_MAX_RATE_LIMIT_RETRIES,
        )
        .await
    }

    /// Sends a best-effort native streaming draft preview (private chats only; supports `can_stop`).
    pub async fn send_message_draft_best_effort(
        &self,
        target: ReplyTarget,
        draft_id: i64,
        text: &str,
        can_stop: bool,
    ) -> Result<()> {
        #[derive(Serialize)]
        struct SendDraftReq<'a> {
            chat_id: i64,
            draft_id: i64,
            text: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            message_thread_id: Option<i64>,
            #[serde(skip_serializing_if = "Option::is_none")]
            can_stop: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            keep_on_stop: Option<bool>,
        }
        let payload = SendDraftReq {
            chat_id: target.chat_id,
            draft_id,
            text: rb_core::media::truncate_utf16(text, MAX_TELEGRAM_CHARS),
            message_thread_id: (target.thread_id > 0).then_some(target.thread_id),
            can_stop: can_stop.then_some(true),
            keep_on_stop: can_stop.then_some(false),
        };
        let _: serde_json::Value = self
            .call_json_with_timeout(
                "sendMessageDraft",
                &payload,
                RequestPolicy::BestEffort.timeout(),
                RequestPolicy::BestEffort.max_retries(),
            )
            .await?;
        Ok(())
    }

    /// Sends a text message (optionally HTML-formatted with inline buttons), falling back to plain
    /// text automatically if Telegram rejects malformed HTML markup. Returns the sent `message_id`.
    pub async fn send_message(
        &self,
        target: ReplyTarget,
        text: &str,
        parse_html: bool,
        buttons: &[Vec<ActionButton>],
    ) -> Result<i64> {
        self.send_message_with_policy(
            target,
            text,
            parse_html,
            buttons,
            RequestPolicy::Delivery,
            None,
        )
        .await
    }

    /// Sends a best-effort streaming preview message with short timeout and no retries.
    pub async fn send_message_best_effort(
        &self,
        target: ReplyTarget,
        text: &str,
        parse_html: bool,
        buttons: &[Vec<ActionButton>],
    ) -> Result<i64> {
        self.send_message_with_policy(
            target,
            text,
            parse_html,
            buttons,
            RequestPolicy::BestEffort,
            None,
        )
        .await
    }

    /// Sends a group message visible only to `receiver_user_id` when supported (Bot API 10.3+),
    /// keeping ephemeral mode across HTML-parse fallback and falling back to a normal `sendMessage`
    /// only if Telegram rejects with a remaining HTTP 400.
    pub async fn send_message_ephemeral_or_fallback(
        &self,
        target: ReplyTarget,
        receiver_user_id: i64,
        text: &str,
        parse_html: bool,
        buttons: &[Vec<ActionButton>],
    ) -> Result<i64> {
        if !target.is_private && receiver_user_id > 0 {
            match self
                .send_message_with_policy(
                    target,
                    text,
                    parse_html,
                    buttons,
                    RequestPolicy::Delivery,
                    Some(receiver_user_id),
                )
                .await
            {
                Ok(id) => return Ok(id),
                Err(err) if err.upstream_status() == Some(400) => {
                    tracing::debug!(
                        chat_id = target.chat_id,
                        error = %err,
                        "ephemeral sendMessage rejected; falling back to normal reply"
                    );
                }
                Err(err) => return Err(err),
            }
        }
        self.send_message(target, text, parse_html, buttons).await
    }

    async fn send_message_with_policy(
        &self,
        target: ReplyTarget,
        text: &str,
        parse_html: bool,
        buttons: &[Vec<ActionButton>],
        policy: RequestPolicy,
        ephemeral_receiver_user_id: Option<i64>,
    ) -> Result<i64> {
        let payload_text = if parse_html {
            text
        } else {
            rb_core::media::truncate_utf16(text, MAX_TELEGRAM_CHARS)
        };
        match self
            .send_message_once(
                target,
                payload_text,
                parse_html,
                buttons,
                policy,
                ephemeral_receiver_user_id,
            )
            .await
        {
            Ok(id) => Ok(id),
            Err(err) if parse_html && is_html_parse_error(&err) => {
                let plain = telegram_html_to_plain(text);
                let capped = rb_core::media::truncate_utf16(&plain, MAX_TELEGRAM_CHARS);
                self.send_message_once(
                    target,
                    capped,
                    false,
                    buttons,
                    policy,
                    ephemeral_receiver_user_id,
                )
                .await
            }
            Err(err) => Err(err),
        }
    }

    async fn send_message_once(
        &self,
        target: ReplyTarget,
        text: &str,
        parse_html: bool,
        buttons: &[Vec<ActionButton>],
        policy: RequestPolicy,
        ephemeral_receiver_user_id: Option<i64>,
    ) -> Result<i64> {
        #[derive(Serialize)]
        struct SendMessageReq<'a> {
            chat_id: i64,
            text: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            parse_mode: Option<&'static str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            message_thread_id: Option<i64>,
            #[serde(skip_serializing_if = "Option::is_none")]
            reply_to_message_id: Option<i64>,
            #[serde(skip_serializing_if = "Option::is_none")]
            allow_sending_without_reply: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            link_preview_options: Option<LinkPreviewOptions>,
            #[serde(skip_serializing_if = "Option::is_none")]
            ephemeral_message_parameters: Option<EphemeralMessageParameters>,
            #[serde(skip_serializing_if = "Option::is_none")]
            reply_markup: Option<InlineKeyboardMarkup>,
        }

        let payload = SendMessageReq {
            chat_id: target.chat_id,
            text,
            parse_mode: parse_html.then_some("HTML"),
            message_thread_id: (target.thread_id > 0).then_some(target.thread_id),
            reply_to_message_id: (target.message_id > 0).then_some(target.message_id),
            allow_sending_without_reply: (target.message_id > 0).then_some(true),
            link_preview_options: should_disable_link_preview(text, parse_html)
                .then_some(LinkPreviewOptions { is_disabled: true }),
            ephemeral_message_parameters: ephemeral_receiver_user_id
                .map(|receiver_user_id| EphemeralMessageParameters { receiver_user_id }),
            reply_markup: build_inline_keyboard(buttons),
        };
        let sent: SentMessage = self
            .call_json_with_timeout(
                "sendMessage",
                &payload,
                policy.timeout(),
                policy.max_retries(),
            )
            .await?;
        Ok(sent.message_id)
    }

    /// Edits an existing message in place (ignores `"message is not modified"`).
    pub async fn edit_message_text(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        parse_html: bool,
        buttons: &[Vec<ActionButton>],
    ) -> Result<()> {
        self.edit_message_text_with_policy(
            chat_id,
            message_id,
            text,
            parse_html,
            buttons,
            RequestPolicy::Delivery,
        )
        .await
    }

    /// Edits a streaming preview message best-effort with short timeout and no retries.
    pub async fn edit_message_text_best_effort(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        parse_html: bool,
        buttons: &[Vec<ActionButton>],
    ) -> Result<()> {
        self.edit_message_text_with_policy(
            chat_id,
            message_id,
            text,
            parse_html,
            buttons,
            RequestPolicy::BestEffort,
        )
        .await
    }

    async fn edit_message_text_with_policy(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        parse_html: bool,
        buttons: &[Vec<ActionButton>],
        policy: RequestPolicy,
    ) -> Result<()> {
        let payload_text = if parse_html {
            text
        } else {
            rb_core::media::truncate_utf16(text, MAX_TELEGRAM_CHARS)
        };
        match self
            .edit_message_once(
                chat_id,
                message_id,
                payload_text,
                parse_html,
                buttons,
                policy,
            )
            .await
        {
            Ok(()) => Ok(()),
            Err(err) if is_not_modified_error(&err) => Ok(()),
            Err(err) if parse_html && is_html_parse_error(&err) => {
                let plain = telegram_html_to_plain(text);
                let capped = rb_core::media::truncate_utf16(&plain, MAX_TELEGRAM_CHARS);
                match self
                    .edit_message_once(chat_id, message_id, capped, false, buttons, policy)
                    .await
                {
                    Ok(()) => Ok(()),
                    Err(e2) if is_not_modified_error(&e2) => Ok(()),
                    Err(e2) => Err(e2),
                }
            }
            Err(err) => Err(err),
        }
    }

    async fn edit_message_once(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        parse_html: bool,
        buttons: &[Vec<ActionButton>],
        policy: RequestPolicy,
    ) -> Result<()> {
        #[derive(Serialize)]
        struct EditMessageReq<'a> {
            chat_id: i64,
            message_id: i64,
            text: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            parse_mode: Option<&'static str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            link_preview_options: Option<LinkPreviewOptions>,
            reply_markup: InlineKeyboardMarkup,
        }

        let payload = EditMessageReq {
            chat_id,
            message_id,
            text,
            parse_mode: parse_html.then_some("HTML"),
            link_preview_options: should_disable_link_preview(text, parse_html)
                .then_some(LinkPreviewOptions { is_disabled: true }),
            reply_markup: build_inline_keyboard(buttons).unwrap_or(InlineKeyboardMarkup {
                inline_keyboard: Vec::new(),
            }),
        };
        let _: serde_json::Value = self
            .call_json_with_timeout(
                "editMessageText",
                &payload,
                policy.timeout(),
                policy.max_retries(),
            )
            .await?;
        Ok(())
    }

    /// Uploads raw photo bytes via `sendPhoto` multipart form with 429 retries.
    pub async fn send_photo_bytes(
        &self,
        target: ReplyTarget,
        bytes: Bytes,
        filename: &str,
        caption: &str,
    ) -> Result<()> {
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let capped_caption = rb_core::media::truncate_utf16(caption.trim(), 1024);
        let url = format!("{}/sendPhoto", self.api_base);
        let mut attempt = 0u8;
        loop {
            let mut form = Form::new()
                .text("chat_id", target.chat_id.to_string())
                .part(
                    "photo",
                    MultipartPart::stream_with_length(bytes.clone(), len)
                        .file_name(filename.to_string()),
                );
            if target.thread_id > 0 {
                form = form.text("message_thread_id", target.thread_id.to_string());
            }
            if target.message_id > 0 {
                form = form
                    .text("reply_to_message_id", target.message_id.to_string())
                    .text("allow_sending_without_reply", "true");
            }
            if !capped_caption.is_empty() {
                form = form.text("caption", capped_caption.to_string());
            }

            let resp = self
                .http
                .trusted
                .post(&url)
                .timeout(TG_FILE_TIMEOUT)
                .multipart(form)
                .send()
                .await
                .map_err(|e| {
                    let clean = e.without_url();
                    DomainError::wrap(
                        ErrorKind::Unavailable,
                        format!("telegram sendPhoto: {clean}"),
                        clean,
                    )
                })?;
            let status = resp.status().as_u16();
            let retry_header = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());
            let resp_bytes = read_bytes_limited_for("Telegram", resp, MAX_TG_RESP_BYTES).await?;
            match decode_tg_response::<serde_json::Value>(status, retry_header, &resp_bytes) {
                TgDecodeOutcome::Ok(_) => return Ok(()),
                TgDecodeOutcome::RateLimited(secs)
                    if attempt < TG_MAX_RATE_LIMIT_RETRIES && secs <= TG_MAX_RETRY_WAIT_SECS =>
                {
                    attempt += 1;
                    tracing::warn!(
                        method = "sendPhoto",
                        attempt,
                        retry_after_secs = secs,
                        "telegram rate limited; retrying"
                    );
                    let delay = Duration::from_secs(secs.max(1))
                        + rb_core::media::jitter_duration(
                            Duration::ZERO,
                            Duration::from_millis(250),
                        );
                    tokio::time::sleep(delay).await;
                }
                TgDecodeOutcome::RateLimited(secs) => {
                    tracing::warn!(
                        method = "sendPhoto",
                        attempt,
                        retry_after_secs = secs,
                        "telegram rate limited; failing fast"
                    );
                    return Err(DomainError::new(
                        ErrorKind::RateLimited,
                        format!("telegram sendPhoto rate limited (retry after {secs}s)"),
                    )
                    .with_http_status(429));
                }
                TgDecodeOutcome::Err(err) => return Err(err),
            }
        }
    }

    /// Sends an external photo URL via `sendPhoto`.
    pub async fn send_photo_url(
        &self,
        target: ReplyTarget,
        photo_url: &str,
        caption: &str,
    ) -> Result<()> {
        let mut body = serde_json::Map::new();
        body.insert(
            "chat_id".to_string(),
            serde_json::Value::from(target.chat_id),
        );
        body.insert(
            "photo".to_string(),
            serde_json::Value::String(photo_url.to_string()),
        );
        if target.thread_id > 0 {
            body.insert(
                "message_thread_id".to_string(),
                serde_json::Value::from(target.thread_id),
            );
        }
        if target.message_id > 0 {
            body.insert(
                "reply_to_message_id".to_string(),
                serde_json::Value::from(target.message_id),
            );
            body.insert(
                "allow_sending_without_reply".to_string(),
                serde_json::Value::Bool(true),
            );
        }
        let capped_caption = rb_core::media::truncate_utf16(caption.trim(), 1024);
        if !capped_caption.is_empty() {
            body.insert(
                "caption".to_string(),
                serde_json::Value::String(capped_caption.to_string()),
            );
        }
        let _: serde_json::Value = self
            .call_json("sendPhoto", &serde_json::Value::Object(body))
            .await?;
        Ok(())
    }

    /// Sends a `sendChatAction` indicator (best-effort).
    pub async fn send_chat_action(&self, target: ReplyTarget, action: &str) -> Result<()> {
        let mut body = serde_json::Map::new();
        body.insert(
            "chat_id".to_string(),
            serde_json::Value::from(target.chat_id),
        );
        body.insert(
            "action".to_string(),
            serde_json::Value::String(action.to_string()),
        );
        if target.thread_id > 0 {
            body.insert(
                "message_thread_id".to_string(),
                serde_json::Value::from(target.thread_id),
            );
        }
        let _: serde_json::Value = self
            .call_json_with_timeout(
                "sendChatAction",
                &serde_json::Value::Object(body),
                TG_BEST_EFFORT_TIMEOUT,
                0,
            )
            .await?;
        Ok(())
    }

    /// Sets or clears (`emoji: None`) a single emoji reaction on a message (best-effort).
    pub async fn set_message_reaction(
        &self,
        chat_id: i64,
        message_id: i64,
        emoji: Option<&str>,
    ) -> Result<()> {
        let reaction = match emoji {
            Some(e) => serde_json::json!([{ "type": "emoji", "emoji": e }]),
            None => serde_json::json!([]),
        };
        let payload = serde_json::json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "reaction": reaction,
        });
        let _: serde_json::Value = self
            .call_json_with_timeout(
                "setMessageReaction",
                &payload,
                RequestPolicy::BestEffort.timeout(),
                RequestPolicy::BestEffort.max_retries(),
            )
            .await?;
        Ok(())
    }

    /// Deletes a previously sent message (best-effort cleanup for orphan previews).
    pub async fn delete_message(&self, chat_id: i64, message_id: i64) -> Result<()> {
        let payload = serde_json::json!({
            "chat_id": chat_id,
            "message_id": message_id,
        });
        let _: serde_json::Value = self
            .call_json_with_timeout("deleteMessage", &payload, TG_BEST_EFFORT_TIMEOUT, 0)
            .await?;
        Ok(())
    }

    /// Registers the slash command menu shown in Telegram clients via `setMyCommands`.
    pub async fn set_my_commands(&self) -> Result<()> {
        let payload = serde_json::json!({
            "commands": [
                { "command": "x", "description": "AI chat or built-in skill (/x help)" },
                { "command": "xm", "description": "Check Memos async task status" },
                { "command": "xd", "description": "Genius Invokation TCG decks" },
                { "command": "xr", "description": "Genius Invokation TCG rooms" },
                { "command": "7s", "description": "Lookup TCG card (ZH)" },
                { "command": "card", "description": "Lookup TCG card (EN)" },
                { "command": "start", "description": "Show welcome & quick guide" },
            ]
        });
        let _: serde_json::Value = self.call_json("setMyCommands", &payload).await?;
        Ok(())
    }

    /// Acknowledges an inline keyboard callback query.
    pub async fn answer_callback_query(
        &self,
        query_id: &str,
        text: &str,
        show_alert: bool,
    ) -> Result<()> {
        let mut body = serde_json::Map::new();
        body.insert(
            "callback_query_id".to_string(),
            serde_json::Value::String(query_id.to_string()),
        );
        if !text.is_empty() {
            body.insert(
                "text".to_string(),
                serde_json::Value::String(rb_core::media::truncate_utf16(text, 200).to_string()),
            );
        }
        if show_alert {
            body.insert("show_alert".to_string(), serde_json::Value::Bool(true));
        }
        let _: serde_json::Value = self
            .call_json("answerCallbackQuery", &serde_json::Value::Object(body))
            .await?;
        Ok(())
    }

    /// Downloads a Telegram file attachment up to `max_bytes`, returning `(bytes, media_type)`.
    pub async fn download_file(
        &self,
        file_id: &str,
        hint_mime: Option<&str>,
        max_bytes: usize,
    ) -> Result<(Bytes, String)> {
        let info: FileInfo = self
            .call_json("getFile", &serde_json::json!({ "file_id": file_id }))
            .await?;
        let mb = (max_bytes / (1024 * 1024)).max(1).to_string();
        if info.file_size > 0 && usize::try_from(info.file_size).is_ok_and(|sz| sz > max_bytes) {
            return Err(DomainError::i18n_tpl(
                ErrorKind::InvalidInput,
                |loc| TEXT.get(loc).file_too_big,
                &[("mb", &mb)],
            ));
        }
        if info.file_path.trim().is_empty() {
            return Err(DomainError::i18n(ErrorKind::Unavailable, |loc| {
                TEXT.get(loc).empty_file_path
            }));
        }

        let _media_permit = self.http.acquire_media_permit().await?;
        let dl_url = format!(
            "{}/{}",
            self.file_base,
            info.file_path.trim_start_matches('/')
        );
        let resp = self
            .http
            .trusted
            .get(&dl_url)
            .timeout(TG_FILE_TIMEOUT)
            .send()
            .await
            .map_err(|e| {
                let clean = e.without_url();
                let err_str = clean.to_string();
                DomainError::i18n_wrap(
                    ErrorKind::Unavailable,
                    |loc| TEXT.get(loc).download_failed,
                    &[("err", &err_str)],
                    clean,
                )
            })?;
        let status = resp.status();
        if !status.is_success() {
            let code = status.as_u16();
            let code_str = code.to_string();
            return Err(DomainError::i18n_tpl(
                ErrorKind::Unavailable,
                |loc| TEXT.get(loc).download_status_failed,
                &[("status", &code_str)],
            )
            .with_http_status(code));
        }
        let data = read_bytes_limited_for("Telegram", resp, max_bytes)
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

    async fn call_json<P: serde::Serialize, T: DeserializeOwned>(
        &self,
        method: &str,
        payload: &P,
    ) -> Result<T> {
        self.call_json_with_timeout(method, payload, TG_API_TIMEOUT, TG_MAX_RATE_LIMIT_RETRIES)
            .await
    }

    async fn call_json_with_timeout<P: serde::Serialize, T: DeserializeOwned>(
        &self,
        method: &str,
        payload: &P,
        timeout: Duration,
        max_retries: u8,
    ) -> Result<T> {
        let url = format!("{}/{method}", self.api_base);
        let mut attempt = 0u8;
        loop {
            let resp = self
                .http
                .trusted
                .post(&url)
                .timeout(timeout)
                .json(payload)
                .send()
                .await
                .map_err(|e| {
                    let clean = e.without_url();
                    DomainError::wrap(
                        ErrorKind::Unavailable,
                        format!("telegram {method}: {clean}"),
                        clean,
                    )
                })?;
            let status = resp.status().as_u16();
            let retry_header = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());
            let bytes = read_bytes_limited_for("Telegram", resp, MAX_TG_RESP_BYTES).await?;
            match decode_tg_response(status, retry_header, &bytes) {
                TgDecodeOutcome::Ok(v) => return Ok(v),
                TgDecodeOutcome::RateLimited(wait_secs)
                    if attempt < max_retries && wait_secs <= TG_MAX_RETRY_WAIT_SECS =>
                {
                    attempt += 1;
                    tracing::warn!(
                        method,
                        attempt,
                        retry_after_secs = wait_secs,
                        "telegram rate limited; retrying"
                    );
                    let delay = Duration::from_secs(wait_secs.max(1))
                        + rb_core::media::jitter_duration(
                            Duration::ZERO,
                            Duration::from_millis(250),
                        );
                    tokio::time::sleep(delay).await;
                }
                TgDecodeOutcome::RateLimited(wait_secs) => {
                    tracing::warn!(
                        method,
                        attempt,
                        retry_after_secs = wait_secs,
                        "telegram rate limited; failing fast"
                    );
                    return Err(DomainError::new(
                        ErrorKind::RateLimited,
                        format!("telegram {method} rate limited"),
                    )
                    .with_http_status(429));
                }
                TgDecodeOutcome::Err(err) => return Err(err),
            }
        }
    }
}

enum TgDecodeOutcome<T> {
    Ok(T),
    RateLimited(u64),
    Err(DomainError),
}

fn decode_tg_response<T: DeserializeOwned>(
    status: u16,
    retry_header: Option<u64>,
    bytes: &[u8],
) -> TgDecodeOutcome<T> {
    let parsed: ApiResponse<T> = match serde_json::from_slice(bytes) {
        Ok(v) => v,
        Err(e) => {
            if status == 429 {
                return TgDecodeOutcome::RateLimited(retry_header.unwrap_or(1));
            }
            return TgDecodeOutcome::Err(DomainError::wrap(
                ErrorKind::Unavailable,
                format!("decode telegram response (status {status}): {e}"),
                e,
            ));
        }
    };
    if !parsed.ok || status >= 400 {
        let code = if parsed.error_code > 0 {
            u16::try_from(parsed.error_code).unwrap_or(status)
        } else {
            status
        };
        if code == 429 {
            let wait = parsed
                .parameters
                .and_then(|p| p.retry_after)
                .or(retry_header)
                .unwrap_or(1);
            return TgDecodeOutcome::RateLimited(wait);
        }
        let msg = if parsed.description.trim().is_empty() {
            format!("telegram api error ({code})")
        } else {
            parsed.description
        };
        return TgDecodeOutcome::Err(
            DomainError::new(ErrorKind::from_http_status(code).kind, msg).with_http_status(code),
        );
    }
    match parsed.result {
        Some(res) => TgDecodeOutcome::Ok(res),
        None => TgDecodeOutcome::Err(DomainError::unavailable(
            "telegram response missing result field",
        )),
    }
}

fn build_inline_keyboard(buttons: &[Vec<ActionButton>]) -> Option<InlineKeyboardMarkup> {
    use crate::common::{UiButtonStyle, infer_button_style};

    let mut rows = Vec::new();
    for row in buttons {
        let btns: Vec<InlineButton> = row
            .iter()
            .filter(|b| !b.label.trim().is_empty() && !b.data.is_empty() && b.data.len() <= 64)
            .map(|b| {
                let style = match infer_button_style(&b.data) {
                    UiButtonStyle::Primary => Some("primary"),
                    UiButtonStyle::Success => Some("success"),
                    UiButtonStyle::Danger => Some("danger"),
                    UiButtonStyle::Default => None,
                };
                InlineButton {
                    text: b.label.clone(),
                    callback_data: b.data.clone(),
                    style,
                }
            })
            .collect();
        if !btns.is_empty() {
            rows.push(btns);
        }
    }
    (!rows.is_empty()).then_some(InlineKeyboardMarkup {
        inline_keyboard: rows,
    })
}

fn is_not_modified_error(err: &DomainError) -> bool {
    err.user_message()
        .to_ascii_lowercase()
        .contains("message is not modified")
}

fn is_html_parse_error(err: &DomainError) -> bool {
    let lower = err.user_message().to_ascii_lowercase();
    lower.contains("can't parse entities") || lower.contains("parse entities")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rb_infra::test_support::{MockHttpServer, MockResponse, shared_http};

    use super::*;

    #[test]
    fn build_inline_keyboard_serializes_semantic_styles_and_omits_default() {
        let kb = build_inline_keyboard(&[vec![
            ActionButton {
                label: "Rollback".to_string(),
                data: "hri:42:#sys".to_string(),
            },
            ActionButton {
                label: "Done".to_string(),
                data: "tg:d:7".to_string(),
            },
            ActionButton {
                label: "Log".to_string(),
                data: "log:1".to_string(),
            },
            ActionButton {
                label: "Vote 1".to_string(),
                data: "v:1".to_string(),
            },
            ActionButton {
                label: "   ".to_string(),
                data: "v:2".to_string(),
            },
        ]])
        .unwrap();
        let json = serde_json::to_value(&kb).unwrap();
        let row = json["inline_keyboard"][0].as_array().unwrap();
        assert_eq!(row.len(), 4);
        assert_eq!(row[0]["style"], "danger");
        assert_eq!(row[1]["style"], "success");
        assert_eq!(row[2]["style"], "primary");
        assert!(row[3].get("style").is_none());
    }

    #[tokio::test]
    async fn set_message_reaction_and_ephemeral_fallback_work() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_bg = Arc::clone(&calls);
        let srv = MockHttpServer::spawn_handler(move |_, req| {
            if req.path().contains("sendMessage") {
                match calls_bg.fetch_add(1, Ordering::Relaxed) {
                    1 => {
                        return MockResponse::status(
                            400,
                            "Bad Request",
                            "application/json",
                            r#"{"ok":false,"error_code":400,"description":"ephemeral not supported"}"#,
                        );
                    }
                    3 => {
                        return MockResponse::status(
                            400,
                            "Bad Request",
                            "application/json",
                            r#"{"ok":false,"error_code":400,"description":"Bad Request: can't parse entities"}"#,
                        );
                    }
                    _ => return MockResponse::json(r#"{"ok":true,"result":{"message_id":9}}"#),
                }
            }
            MockResponse::json(r#"{"ok":true,"result":true}"#)
        })
        .await
        .unwrap();
        let api = TelegramApi::with_bases("tok", srv.url(), srv.url(), shared_http().unwrap());

        api.set_message_reaction(-100, 5, Some("👀")).await.unwrap();
        api.set_message_reaction(-100, 5, None).await.unwrap();

        let grp = ReplyTarget {
            chat_id: -100,
            thread_id: 0,
            message_id: 5,
            is_private: false,
        };
        // First call succeeds with ephemeral_message_parameters.
        assert_eq!(
            api.send_message_ephemeral_or_fallback(grp, 42, "hi", false, &[])
                .await
                .unwrap(),
            9
        );
        // Second call hits 400 and falls back cleanly without ephemeral_message_parameters.
        assert_eq!(
            api.send_message_ephemeral_or_fallback(grp, 42, "hi2", false, &[])
                .await
                .unwrap(),
            9
        );
        // Third call hits HTML parse 400 and retries plain text while staying ephemeral.
        assert_eq!(
            api.send_message_ephemeral_or_fallback(grp, 42, "<b>broken", true, &[])
                .await
                .unwrap(),
            9
        );

        let reqs = srv.requests();
        assert!(reqs[0].path().contains("setMessageReaction"));
        assert!(reqs[0].body.contains("👀"));
        assert!(reqs[1].path().contains("setMessageReaction"));
        assert!(reqs[1].body.contains("\"reaction\":[]"));
        assert!(reqs[2].body.contains("\"ephemeral_message_parameters\""));
        assert!(reqs[3].body.contains("\"ephemeral_message_parameters\""));
        assert!(!reqs[4].body.contains("ephemeral_message_parameters"));
        assert!(reqs[5].body.contains("\"ephemeral_message_parameters\""));
        assert!(reqs[5].body.contains("\"parse_mode\":\"HTML\""));
        assert!(reqs[6].body.contains("\"ephemeral_message_parameters\""));
        assert!(!reqs[6].body.contains("parse_mode"));
    }
}
