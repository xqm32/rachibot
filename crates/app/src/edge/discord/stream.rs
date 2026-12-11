//! Progressive in-place editing & fence-aware chunking for Discord channels and interactions.

use std::time::{Duration, Instant};

use futures_util::StreamExt;
use rb_core::media::truncate_chars;
use rb_core::{ActionButton, Reply, TurnEvent};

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

struct TypingHeartbeat(tokio::task::JoinHandle<()>);

impl Drop for TypingHeartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn start_typing(api: &DiscordApi, channel_id: &str) -> TypingHeartbeat {
    let api = api.clone();
    let ch = channel_id.to_string();
    let handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(TYPING_INTERVAL);
        loop {
            interval.tick().await;
            let _ = api.trigger_typing(&ch).await;
        }
    });
    TypingHeartbeat(handle)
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
    let mut buf = String::new();
    let started = Instant::now();
    let mut last_edit = Instant::now();

    while let Some(item) = stream.next().await {
        match item {
            Ok(TurnEvent::Delta(chunk)) => {
                buf.push_str(&chunk);
                let non_empty = !buf.trim().is_empty();
                let should_send = sent_msg_id.is_none()
                    && non_empty
                    && (started.elapsed() >= FIRST_PREVIEW_DELAY
                        || buf.chars().count() >= FIRST_PREVIEW_CHARS);
                let should_edit = sent_msg_id.is_some() && last_edit.elapsed() >= EDIT_THROTTLE;

                if should_send {
                    let preview =
                        format!("{}{STREAM_CURSOR}", truncate_chars(&buf, PREVIEW_MAX_CHARS));
                    if let Ok(mid) = api
                        .send_message(channel_id, Some(reply_to_id), &preview, &[])
                        .await
                    {
                        sent_msg_id = Some(mid);
                        last_edit = Instant::now();
                    }
                } else if should_edit && let Some(mid) = sent_msg_id.as_deref() {
                    let preview =
                        format!("{}{STREAM_CURSOR}", truncate_chars(&buf, PREVIEW_MAX_CHARS));
                    if api
                        .edit_message(channel_id, mid, &preview, &[])
                        .await
                        .is_ok()
                    {
                        last_edit = Instant::now();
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
    let mut buf = String::new();
    let mut last_edit = Instant::now();
    let mut edited_once = false;

    while let Some(item) = stream.next().await {
        match item {
            Ok(TurnEvent::Delta(chunk)) => {
                buf.push_str(&chunk);
                let non_empty = !buf.trim().is_empty();
                let should_edit = non_empty
                    && (!edited_once && buf.chars().count() >= FIRST_PREVIEW_CHARS
                        || last_edit.elapsed() >= EDIT_THROTTLE);
                if should_edit {
                    let preview =
                        format!("{}{STREAM_CURSOR}", truncate_chars(&buf, PREVIEW_MAX_CHARS));
                    if api
                        .edit_interaction_original(app_id, token, &preview, &[])
                        .await
                        .is_ok()
                    {
                        edited_once = true;
                        last_edit = Instant::now();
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
}

pub(crate) async fn deliver_interaction_reply(
    api: &DiscordApi,
    app_id: &str,
    token: &str,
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
                let _ = api.delete_interaction_original(app_id, token).await;
                return;
            }
            deliver_interaction_text(api, app_id, token, &combined, &[]).await;
        }
        Reply::Text { text, buttons } => {
            deliver_interaction_text(api, app_id, token, &text, &buttons).await;
        }
        Reply::Json(val) => {
            let pretty = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
            let md = format!("```json\n{pretty}\n```");
            deliver_interaction_text(api, app_id, token, &md, &[]).await;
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
    let chunks = split_discord_chunks(raw_text, SPLIT_BUDGET_CHARS);
    if chunks.is_empty() {
        return;
    }
    let last_idx = chunks.len().saturating_sub(1);
    for (idx, body) in chunks.into_iter().enumerate() {
        let row_buttons: &[Vec<ActionButton>] = if idx == last_idx { buttons } else { &[] };
        let res = if idx == 0 {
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
    if max_chars == 0 || text.trim().is_empty() {
        return Vec::new();
    }
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    if normalized.chars().count() <= max_chars {
        return vec![normalized];
    }

    let mut chunks = Vec::new();
    let mut rem = normalized.as_str();
    let mut open_fence: Option<String> = None;

    while !rem.trim().is_empty() {
        let prefix = open_fence
            .as_ref()
            .map_or_else(String::new, |lang| format!("```{lang}\n"));
        let prefix_chars = prefix.chars().count();
        let footer_reserve = 5;
        let budget = max_chars
            .saturating_sub(prefix_chars + footer_reserve)
            .max(1);

        if rem.chars().count() <= max_chars.saturating_sub(prefix_chars) {
            chunks.push(format!("{prefix}{rem}"));
            rem = "";
            break;
        }

        let (split_at, slice) = split_chunk_bounds(rem, budget);
        let combined = format!("{prefix}{slice}");
        let (still_open, lang) = fence_state_at_end(&combined);
        if still_open {
            chunks.push(format!("{combined}\n```"));
            open_fence = Some(lang);
        } else {
            chunks.push(combined);
            open_fence = None;
        }
        rem = rem[split_at..].trim_start();
    }

    if !rem.trim().is_empty() {
        chunks.push(rem.to_string());
    }
    chunks
}

fn split_chunk_bounds(rem: &str, budget: usize) -> (usize, &str) {
    let byte_cut = rem
        .char_indices()
        .nth(budget)
        .map_or(rem.len(), |(idx, _)| idx);
    let half_cut = rem
        .char_indices()
        .nth((budget / 2).max(1))
        .map_or(rem.len(), |(idx, _)| idx);
    let window = &rem[..byte_cut];

    let mut split_at = byte_cut;
    if let Some(idx) = window.rfind("\n\n")
        && idx >= half_cut
    {
        split_at = idx + 2;
    } else if let Some(idx) = window.rfind('\n')
        && idx >= half_cut
    {
        split_at = idx + 1;
    } else if let Some((idx, ch)) = window.char_indices().rfind(|&(_, c)| c.is_whitespace())
        && idx >= half_cut
    {
        split_at = idx + ch.len_utf8();
    }

    (split_at, rem[..split_at].trim_end())
}

fn fence_state_at_end(s: &str) -> (bool, String) {
    let mut in_fence = false;
    let mut lang = String::new();
    for line in s.split('\n') {
        let trimmed = line.trim_start();
        if !in_fence {
            if let Some(rest) = trimmed.strip_prefix("```") {
                let candidate = rest.trim();
                if !candidate.contains('`') {
                    in_fence = true;
                    lang = candidate.to_string();
                }
            }
        } else if trimmed
            .strip_prefix("```")
            .is_some_and(|rest| rest.bytes().all(|b| matches!(b, b'`' | b' ' | b'\t')))
        {
            in_fence = false;
            lang.clear();
        }
    }
    (in_fence, lang)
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
        let row: Vec<ActionButton> = (0..7)
            .map(|i| ActionButton {
                label: format!("Btn {i}"),
                data: format!("v:{i}"),
            })
            .collect();
        let rows = vec![row.clone(); 6];
        let out = build_components(&rows);
        assert_eq!(out.len(), 5);
        assert_eq!(out[0]["components"].as_array().unwrap().len(), 5);
    }
}
