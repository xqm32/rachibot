//! Progressive in-place `editMessageText` streaming consumer over [`TurnStream`].

use std::time::{Duration, Instant};

use futures_util::StreamExt;
use rb_core::media::truncate_chars;
use rb_core::{ActionButton, Reply, TurnEvent};

use crate::edge::telegram::api::TelegramApi;
use crate::edge::telegram::html::{
    MAX_TELEGRAM_CHARS, markdown_to_telegram_html, split_telegram_chunks,
};
use crate::edge::telegram::types::ReplyTarget;
use crate::engine::TurnStream;

const FIRST_PREVIEW_DELAY: Duration = Duration::from_millis(350);
const FIRST_PREVIEW_CHARS: usize = 40;
const EDIT_THROTTLE: Duration = Duration::from_secs(1);
const TYPING_INTERVAL: Duration = Duration::from_secs(4);
const STREAM_CURSOR: &str = " ▌";
const PREVIEW_MAX_CHARS: usize = MAX_TELEGRAM_CHARS - 8;
// Leave headroom before Markdown->HTML escaping expands `<`, `>`, `&`.
const SPLIT_MD_BUDGET_CHARS: usize = 3500;

struct TypingHeartbeat(tokio::task::JoinHandle<()>);

impl Drop for TypingHeartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn start_typing(api: &TelegramApi, target: ReplyTarget) -> TypingHeartbeat {
    let api = api.clone();
    let handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(TYPING_INTERVAL);
        loop {
            interval.tick().await;
            let _ = api.send_chat_action(target, "typing").await;
        }
    });
    TypingHeartbeat(handle)
}

/// Drives `stream` to completion, progressively editing a Telegram preview message roughly
/// once per second during generation and delivering final formatted HTML/images/buttons cleanly.
pub async fn deliver_streaming_reply(
    api: &TelegramApi,
    target: ReplyTarget,
    mut stream: TurnStream,
) {
    let mut typing = Some(start_typing(api, target));
    let mut sent_msg_id: Option<i64> = None;
    let mut buf = String::new();
    let started = Instant::now();
    let mut last_edit = Instant::now();

    while let Some(item) = stream.next().await {
        match item {
            Ok(TurnEvent::Delta(chunk)) => {
                buf.push_str(&chunk);
                let trimmed_non_empty = !buf.trim().is_empty();
                let should_send_initial = sent_msg_id.is_none()
                    && trimmed_non_empty
                    && (started.elapsed() >= FIRST_PREVIEW_DELAY
                        || buf.chars().count() >= FIRST_PREVIEW_CHARS);
                let should_edit = sent_msg_id.is_some() && last_edit.elapsed() >= EDIT_THROTTLE;

                if should_send_initial {
                    let preview =
                        format!("{}{STREAM_CURSOR}", truncate_chars(&buf, PREVIEW_MAX_CHARS));
                    if let Ok(msg_id) = api.send_message(target, &preview, false, &[]).await {
                        sent_msg_id = Some(msg_id);
                        last_edit = Instant::now();
                    }
                } else if should_edit && let Some(msg_id) = sent_msg_id {
                    let preview =
                        format!("{}{STREAM_CURSOR}", truncate_chars(&buf, PREVIEW_MAX_CHARS));
                    if api
                        .edit_message_text(target.chat_id, msg_id, &preview, false, &[])
                        .await
                        .is_ok()
                    {
                        last_edit = Instant::now();
                    }
                }
            }
            Ok(TurnEvent::ImageUploaded(_)) => {
                // Images are delivered atomically on Done(Reply::Images { urls, text }).
            }
            Ok(TurnEvent::Detached { memo_url }) => {
                drop(typing.take());
                deliver_text_chunks(api, target, sent_msg_id, &memo_url, &[]).await;
                return;
            }
            Ok(TurnEvent::Done(reply)) => {
                drop(typing.take());
                deliver_final_reply(api, target, sent_msg_id, reply).await;
                return;
            }
            Err(err) => {
                drop(typing.take());
                let msg = err.user_message();
                deliver_plain_error(api, target, sent_msg_id, &msg).await;
                return;
            }
        }
    }
}

async fn deliver_plain_error(
    api: &TelegramApi,
    target: ReplyTarget,
    sent_msg_id: Option<i64>,
    msg: &str,
) {
    if let Some(msg_id) = sent_msg_id
        && api
            .edit_message_text(target.chat_id, msg_id, msg, false, &[])
            .await
            .is_ok()
    {
        return;
    }
    if let Err(err) = api.send_message(target, msg, false, &[]).await {
        tracing::error!(chat_id = target.chat_id, %err, "telegram send error failed");
    }
}

async fn deliver_final_reply(
    api: &TelegramApi,
    target: ReplyTarget,
    sent_msg_id: Option<i64>,
    reply: Reply,
) {
    match reply {
        Reply::Images { urls, text } => {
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
                    tracing::warn!(chat_id = target.chat_id, %err, "sendPhotoUrl failed; falling back to text");
                    let _ = api.send_message(photo_target, url, false, &[]).await;
                }
            }
            if !text.trim().is_empty() {
                let txt_target = if urls.is_empty() {
                    target
                } else {
                    target.without_reply()
                };
                deliver_text_chunks(api, txt_target, sent_msg_id, &text, &[]).await;
            } else if let Some(msg_id) = sent_msg_id {
                let _ = api.delete_message(target.chat_id, msg_id).await;
            }
        }
        Reply::Text { text, buttons } => {
            deliver_text_chunks(api, target, sent_msg_id, &text, &buttons).await;
        }
        Reply::Json(val) => {
            let pretty = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
            let md = format!("```json\n{pretty}\n```");
            deliver_text_chunks(api, target, sent_msg_id, &md, &[]).await;
        }
    }
}

async fn deliver_text_chunks(
    api: &TelegramApi,
    target: ReplyTarget,
    sent_msg_id: Option<i64>,
    raw_text: &str,
    buttons: &[Vec<ActionButton>],
) {
    let md_chunks = split_telegram_chunks(raw_text, SPLIT_MD_BUDGET_CHARS);
    if md_chunks.is_empty() {
        return;
    }

    let mut html_chunks = Vec::with_capacity(md_chunks.len());
    for md in md_chunks {
        let html = markdown_to_telegram_html(&md);
        if html.chars().count() <= MAX_TELEGRAM_CHARS {
            html_chunks.push((html, true));
        } else {
            for plain in split_telegram_chunks(&md, MAX_TELEGRAM_CHARS) {
                html_chunks.push((plain, false));
            }
        }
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
            tracing::error!(chat_id = target.chat_id, idx, %err, "telegram send chunk failed");
        }
    }
}
