//! Progressive in-place editing & fence-aware chunking for Discord channels and interactions.

use std::time::Duration;

use futures_util::StreamExt;
use rb_core::{ActionButton, Reply, TurnEvent};

use crate::edge::common::{PreviewTracker, TypingHeartbeat, split_fenced_chunks};
use crate::edge::discord::api::DiscordApi;
use crate::engine::TurnStream;

pub const MAX_DISCORD_CHARS: usize = 2000;
const PREVIEW_MAX_CHARS: usize = MAX_DISCORD_CHARS - 8;
const SPLIT_BUDGET_CHARS: usize = 1900;
const FIRST_PREVIEW_DELAY: Duration = Duration::from_millis(350);
const FIRST_PREVIEW_CHARS: usize = 40;
const EDIT_THROTTLE: Duration = Duration::from_millis(1200);
const TYPING_INTERVAL: Duration = Duration::from_secs(8);
const STREAM_CURSOR: &str = " ▌";

fn start_typing(api: &DiscordApi, channel_id: &str) -> TypingHeartbeat {
    let api = api.clone();
    let ch = channel_id.to_string();
    TypingHeartbeat::spawn(TYPING_INTERVAL, move || {
        let api = api.clone();
        let ch = ch.clone();
        async move {
            let _ = api.trigger_typing(&ch).await;
        }
    })
}

/// Streams a [`TurnStream`] into a normal Discord channel message (typing + progressive edits).
pub async fn deliver_channel_stream(
    api: &DiscordApi,
    channel_id: &str,
    reply_to_id: &str,
    mut stream: TurnStream,
) {
    let mut typing = Some(start_typing(api, channel_id));
    let mut sent_msg_id: Option<String> = None;
    let mut tracker = PreviewTracker::new(
        FIRST_PREVIEW_DELAY,
        FIRST_PREVIEW_CHARS,
        EDIT_THROTTLE,
        PREVIEW_MAX_CHARS,
    );

    while let Some(item) = stream.next().await {
        match item {
            Ok(TurnEvent::Delta(chunk)) => {
                tracker.push_delta(&chunk);
                if tracker.ready_to_flush()
                    && let Some(preview) =
                        tracker.next_preview_text(|raw| format!("{raw}{STREAM_CURSOR}"))
                {
                    if let Some(mid) = sent_msg_id.as_deref() {
                        if api
                            .edit_message(channel_id, mid, &preview, &[])
                            .await
                            .is_ok()
                        {
                            tracker.record_success(preview);
                        } else {
                            tracker.record_failure();
                        }
                    } else if let Ok(mid) = api
                        .send_message(channel_id, Some(reply_to_id), &preview, &[])
                        .await
                    {
                        sent_msg_id = Some(mid);
                        tracker.record_success(preview);
                    } else {
                        tracker.record_failure();
                    }
                }
            }
            Ok(TurnEvent::ImageUploaded(_)) => {}
            Ok(TurnEvent::Detached { memo_url }) => {
                drop(typing.take());
                deliver_channel_text(
                    api,
                    channel_id,
                    reply_to_id,
                    sent_msg_id.as_deref(),
                    &memo_url,
                    &[],
                )
                .await;
                return;
            }
            Ok(TurnEvent::Done(reply)) => {
                drop(typing.take());
                deliver_channel_final(api, channel_id, reply_to_id, sent_msg_id.as_deref(), reply)
                    .await;
                return;
            }
            Err(err) => {
                drop(typing.take());
                deliver_channel_text(
                    api,
                    channel_id,
                    reply_to_id,
                    sent_msg_id.as_deref(),
                    &err.user_message(),
                    &[],
                )
                .await;
                return;
            }
        }
    }

    drop(typing.take());
    if let Some(mid) = sent_msg_id.as_deref() {
        let _ = api.delete_message(channel_id, mid).await;
    }
}

async fn deliver_channel_final(
    api: &DiscordApi,
    channel_id: &str,
    reply_to_id: &str,
    sent_msg_id: Option<&str>,
    reply: Reply,
) {
    match reply {
        Reply::Images { urls, text } => {
            let mut combined = urls.join("\n");
            let txt = text.trim();
            if !txt.is_empty() {
                if !combined.is_empty() {
                    combined.push_str("\n\n");
                }
                combined.push_str(txt);
            }
            if combined.is_empty() {
                if let Some(mid) = sent_msg_id {
                    let _ = api.delete_message(channel_id, mid).await;
                }
                return;
            }
            deliver_channel_text(api, channel_id, reply_to_id, sent_msg_id, &combined, &[]).await;
        }
        Reply::Text { text, buttons } => {
            deliver_channel_text(api, channel_id, reply_to_id, sent_msg_id, &text, &buttons).await;
        }
        Reply::Json(val) => {
            let pretty = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
            let md = format!("```json\n{pretty}\n```");
            deliver_channel_text(api, channel_id, reply_to_id, sent_msg_id, &md, &[]).await;
        }
    }
}

async fn deliver_channel_text(
    api: &DiscordApi,
    channel_id: &str,
    reply_to_id: &str,
    sent_msg_id: Option<&str>,
    raw_text: &str,
    buttons: &[Vec<ActionButton>],
) {
    let chunks = split_discord_chunks(raw_text, SPLIT_BUDGET_CHARS);
    if chunks.is_empty() {
        if let Some(mid) = sent_msg_id {
            let _ = api.delete_message(channel_id, mid).await;
        }
        return;
    }
    let last_idx = chunks.len().saturating_sub(1);
    for (idx, body) in chunks.into_iter().enumerate() {
        let row_buttons: &[Vec<ActionButton>] = if idx == last_idx { buttons } else { &[] };
        if idx == 0
            && let Some(mid) = sent_msg_id
            && api
                .edit_message(channel_id, mid, &body, row_buttons)
                .await
                .is_ok()
        {
            continue;
        }
        let reply_arg = (idx == 0).then_some(reply_to_id);
        if let Err(err) = api
            .send_message(channel_id, reply_arg, &body, row_buttons)
            .await
        {
            tracing::error!(channel_id, idx, %err, "discord send chunk failed");
        }
    }
}

/// Streams a [`TurnStream`] into a deferred Discord Slash Command interaction (`@original` + followups).
pub async fn deliver_interaction_stream(
    api: &DiscordApi,
    app_id: &str,
    token: &str,
    mut stream: TurnStream,
) {
    let mut tracker = PreviewTracker::new(
        FIRST_PREVIEW_DELAY,
        FIRST_PREVIEW_CHARS,
        EDIT_THROTTLE,
        PREVIEW_MAX_CHARS,
    );

    while let Some(item) = stream.next().await {
        match item {
            Ok(TurnEvent::Delta(chunk)) => {
                tracker.push_delta(&chunk);
                if tracker.ready_to_flush()
                    && let Some(preview) =
                        tracker.next_preview_text(|raw| format!("{raw}{STREAM_CURSOR}"))
                {
                    if api
                        .edit_interaction_original(app_id, token, &preview, &[])
                        .await
                        .is_ok()
                    {
                        tracker.record_success(preview);
                    } else {
                        tracker.record_failure();
                    }
                }
            }
            Ok(TurnEvent::ImageUploaded(_)) => {}
            Ok(TurnEvent::Detached { memo_url }) => {
                deliver_interaction_text(api, app_id, token, &memo_url, &[]).await;
                return;
            }
            Ok(TurnEvent::Done(reply)) => {
                deliver_interaction_reply(api, app_id, token, reply).await;
                return;
            }
            Err(err) => {
                deliver_interaction_text(api, app_id, token, &err.user_message(), &[]).await;
                return;
            }
        }
    }

    let _ = api.delete_interaction_original(app_id, token).await;
}

pub(crate) async fn deliver_interaction_reply(
    api: &DiscordApi,
    app_id: &str,
    token: &str,
    reply: Reply,
) {
    deliver_interaction_reply_mode(api, app_id, token, reply, true).await;
}

pub(crate) async fn deliver_interaction_followup_reply(
    api: &DiscordApi,
    app_id: &str,
    token: &str,
    reply: Reply,
) {
    deliver_interaction_reply_mode(api, app_id, token, reply, false).await;
}

async fn deliver_interaction_reply_mode(
    api: &DiscordApi,
    app_id: &str,
    token: &str,
    reply: Reply,
    edit_first: bool,
) {
    match reply {
        Reply::Images { urls, text } => {
            let mut combined = urls.join("\n");
            let txt = text.trim();
            if !txt.is_empty() {
                if !combined.is_empty() {
                    combined.push_str("\n\n");
                }
                combined.push_str(txt);
            }
            if combined.is_empty() {
                if edit_first {
                    let _ = api.delete_interaction_original(app_id, token).await;
                }
                return;
            }
            deliver_interaction_text_mode(api, app_id, token, &combined, &[], edit_first).await;
        }
        Reply::Text { text, buttons } => {
            deliver_interaction_text_mode(api, app_id, token, &text, &buttons, edit_first).await;
        }
        Reply::Json(val) => {
            let pretty = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
            let md = format!("```json\n{pretty}\n```");
            deliver_interaction_text_mode(api, app_id, token, &md, &[], edit_first).await;
        }
    }
}

async fn deliver_interaction_text(
    api: &DiscordApi,
    app_id: &str,
    token: &str,
    raw_text: &str,
    buttons: &[Vec<ActionButton>],
) {
    deliver_interaction_text_mode(api, app_id, token, raw_text, buttons, true).await;
}

async fn deliver_interaction_text_mode(
    api: &DiscordApi,
    app_id: &str,
    token: &str,
    raw_text: &str,
    buttons: &[Vec<ActionButton>],
    edit_first: bool,
) {
    let chunks = split_discord_chunks(raw_text, SPLIT_BUDGET_CHARS);
    if chunks.is_empty() {
        if edit_first {
            let _ = api.delete_interaction_original(app_id, token).await;
        }
        return;
    }
    let last_idx = chunks.len().saturating_sub(1);
    for (idx, body) in chunks.into_iter().enumerate() {
        let row_buttons: &[Vec<ActionButton>] = if idx == last_idx { buttons } else { &[] };
        let res = if edit_first && idx == 0 {
            api.edit_interaction_original(app_id, token, &body, row_buttons)
                .await
        } else {
            api.send_interaction_followup(app_id, token, &body, row_buttons)
                .await
        };
        if let Err(err) = res {
            tracing::error!(idx, %err, "discord interaction send chunk failed");
        }
    }
}

/// Splits Markdown across Discord's 2000-character limit while preserving fenced code blocks.
pub fn split_discord_chunks(text: &str, max_chars: usize) -> Vec<String> {
    split_fenced_chunks(text, max_chars)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::edge::discord::api::build_components;

    #[test]
    fn split_discord_chunks_preserves_fences_and_char_budget() {
        use std::fmt::Write as _;

        let mut big = String::from("```rust\n");
        for i in 0..180 {
            let _ = writeln!(big, "let var_{i} = \"你好世界\";");
        }
        big.push_str("```");

        let chunks = split_discord_chunks(&big, MAX_DISCORD_CHARS);
        assert!(chunks.len() >= 2);
        for c in &chunks {
            assert!(c.chars().count() <= MAX_DISCORD_CHARS);
            assert!(c.starts_with("```rust\n"));
            assert!(c.ends_with("```"));
        }
    }

    #[test]
    fn build_components_respects_discord_row_and_button_caps() {
        let rows: Vec<Vec<ActionButton>> = (0..6)
            .map(|r| {
                (0..7)
                    .map(|i| ActionButton {
                        label: format!("Btn {r}.{i}"),
                        data: format!("v:{r}:{i}"),
                    })
                    .collect()
            })
            .collect();
        let out = build_components(&rows);
        assert_eq!(out.len(), 5);
        assert_eq!(out[0]["components"].as_array().unwrap().len(), 5);

        let mixed = vec![
            vec![
                ActionButton {
                    label: "Keep".to_string(),
                    data: "dup:1".to_string(),
                },
                ActionButton {
                    label: "TooLong".to_string(),
                    data: "x".repeat(101),
                },
            ],
            vec![ActionButton {
                label: "DupDrop".to_string(),
                data: "dup:1".to_string(),
            }],
        ];
        let filtered = build_components(&mixed);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0]["components"].as_array().unwrap().len(), 1);
    }
}
