//! Progressive in-place `editMessageText` streaming consumer over [`TurnStream`].

use std::time::Duration;

use rb_core::{ActionButton, Reply, TextFormat};
use rb_engine::TurnStream;

use crate::common::{PreviewSink, PreviewTracker, TypingHeartbeat, drive_turn_stream};
use crate::render::telegram::{MAX_TELEGRAM_CHARS, prepare_telegram_chunks};
use crate::telegram::api::TelegramApi;
use crate::telegram::types::ReplyTarget;

const FIRST_PREVIEW_DELAY: Duration = Duration::from_millis(350);
const FIRST_PREVIEW_CHARS: usize = 40;
const EDIT_THROTTLE: Duration = Duration::from_secs(1);
const TYPING_INTERVAL: Duration = Duration::from_secs(4);
const STREAM_CURSOR: &str = " ▌";
const SATURATED_SUFFIX: &str = "\n…";
const PREVIEW_MAX_CHARS: usize = MAX_TELEGRAM_CHARS - 16;

struct TgPreviewSink<'a> {
    api: &'a TelegramApi,
    target: ReplyTarget,
    sent_msg_id: Option<i64>,
}

impl PreviewSink for TgPreviewSink<'_> {
    fn start_typing(&self) -> Option<TypingHeartbeat> {
        let api = self.api.clone();
        let target = self.target;
        Some(TypingHeartbeat::spawn(TYPING_INTERVAL, move || {
            let api = api.clone();
            async move {
                let _ = api.send_chat_action(target, "typing").await;
            }
        }))
    }

    fn format_preview(&self, raw: &str, saturated: bool) -> String {
        if saturated {
            format!("{raw}{SATURATED_SUFFIX}")
        } else {
            format!("{raw}{STREAM_CURSOR}")
        }
    }

    async fn send_or_edit_preview(&mut self, preview: &str) -> bool {
        if let Some(msg_id) = self.sent_msg_id {
            self.api
                .edit_message_text_best_effort(self.target.chat_id, msg_id, preview, false, &[])
                .await
                .is_ok()
        } else if let Ok(msg_id) = self
            .api
            .send_message_best_effort(self.target, preview, false, &[])
            .await
        {
            self.sent_msg_id = Some(msg_id);
            true
        } else {
            false
        }
    }

    async fn deliver_detached(&mut self, memo_url: &str) {
        deliver_text_chunks(
            self.api,
            self.target,
            self.sent_msg_id,
            memo_url,
            TextFormat::Plain,
            &[],
        )
        .await;
    }

    async fn deliver_final(&mut self, reply: Reply) {
        deliver_final_reply(self.api, self.target, self.sent_msg_id, reply).await;
    }

    async fn deliver_error(&mut self, msg: &str) {
        if let Some(msg_id) = self.sent_msg_id
            && self
                .api
                .edit_message_text(self.target.chat_id, msg_id, msg, false, &[])
                .await
                .is_ok()
        {
            return;
        }
        if let Err(err) = self.api.send_message(self.target, msg, false, &[]).await {
            tracing::error!(chat_id = self.target.chat_id, error = %err, "telegram send error failed");
        }
    }

    async fn cleanup_empty(&mut self) {
        if let Some(msg_id) = self.sent_msg_id {
            let _ = self.api.delete_message(self.target.chat_id, msg_id).await;
        }
    }
}

/// Drives `stream` to completion, progressively editing a Telegram preview message roughly
/// once per second during generation and delivering final formatted HTML/images/buttons cleanly.
pub async fn deliver_streaming_reply(api: &TelegramApi, target: ReplyTarget, stream: TurnStream) {
    let tracker = PreviewTracker::new(
        FIRST_PREVIEW_DELAY,
        FIRST_PREVIEW_CHARS,
        EDIT_THROTTLE,
        PREVIEW_MAX_CHARS,
    )
    .with_utf16(true);
    let mut sink = TgPreviewSink {
        api,
        target,
        sent_msg_id: None,
    };
    drive_turn_stream(stream, tracker, &mut sink).await;
}

pub(crate) async fn deliver_final_reply(
    api: &TelegramApi,
    target: ReplyTarget,
    sent_msg_id: Option<i64>,
    reply: Reply,
) {
    match reply {
        Reply::Images { urls, text, format } => {
            if !urls.is_empty() {
                let _ = api.send_chat_action(target, "upload_photo").await;
            }
            for (idx, url) in urls.iter().enumerate() {
                if url.is_empty() {
                    continue;
                }
                let photo_target = if idx == 0 {
                    target
                } else {
                    target.without_reply()
                };
                if let Err(err) = api.send_photo_url(photo_target, url, "").await {
                    tracing::warn!(chat_id = target.chat_id, error = %err, "sendPhotoUrl failed; falling back to text");
                    let _ = api.send_message(photo_target, url, false, &[]).await;
                }
            }
            if !text.trim().is_empty() {
                let txt_target = if urls.is_empty() {
                    target
                } else {
                    target.without_reply()
                };
                deliver_text_chunks(api, txt_target, sent_msg_id, &text, format, &[]).await;
            } else if let Some(msg_id) = sent_msg_id {
                let _ = api.delete_message(target.chat_id, msg_id).await;
            }
        }
        Reply::Text {
            text,
            format,
            buttons,
        } => {
            deliver_text_chunks(api, target, sent_msg_id, &text, format, &buttons).await;
        }
        Reply::Json(val) => {
            let pretty = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
            let md = format!("```json\n{pretty}\n```");
            deliver_text_chunks(api, target, sent_msg_id, &md, TextFormat::Markdown, &[]).await;
        }
    }
}

async fn deliver_text_chunks(
    api: &TelegramApi,
    target: ReplyTarget,
    sent_msg_id: Option<i64>,
    raw_text: &str,
    format: TextFormat,
    buttons: &[Vec<ActionButton>],
) {
    let html_chunks = prepare_telegram_chunks(raw_text, format);
    if html_chunks.is_empty() {
        if let Some(msg_id) = sent_msg_id {
            let _ = api.delete_message(target.chat_id, msg_id).await;
        }
        return;
    }

    let last_idx = html_chunks.len().saturating_sub(1);
    for (idx, (body, is_html)) in html_chunks.into_iter().enumerate() {
        let row_buttons: &[Vec<ActionButton>] = if idx == last_idx { buttons } else { &[] };
        if idx == 0
            && let Some(msg_id) = sent_msg_id
            && api
                .edit_message_text(target.chat_id, msg_id, &body, is_html, row_buttons)
                .await
                .is_ok()
        {
            continue;
        }
        let chunk_target = if idx == 0 {
            target
        } else {
            target.without_reply()
        };
        if let Err(err) = api
            .send_message(chunk_target, &body, is_html, row_buttons)
            .await
        {
            tracing::error!(chat_id = target.chat_id, idx, error = %err, "telegram send chunk failed");
        }
    }
}
