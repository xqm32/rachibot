//! Progressive in-place editing & fence-aware chunking for Discord channels and interactions.

use std::time::Duration;

use rb_core::{ActionButton, Reply};
use rb_engine::TurnStream;

use crate::common::{
    PreviewSink, PreviewTracker, TypingHeartbeat, drive_turn_stream, split_fenced_chunks,
};
use crate::discord::api::DiscordApi;
use crate::render::discord::{close_open_fences_for_preview, format_for_discord};

pub const MAX_DISCORD_CHARS: usize = 2000;
const PREVIEW_MAX_CHARS: usize = MAX_DISCORD_CHARS - 32;
const SPLIT_BUDGET_CHARS: usize = 1900;
const FIRST_PREVIEW_DELAY: Duration = Duration::from_millis(350);
const FIRST_PREVIEW_CHARS: usize = 40;
const EDIT_THROTTLE: Duration = Duration::from_millis(1200);
const TYPING_INTERVAL: Duration = Duration::from_secs(8);
const STREAM_CURSOR: &str = " ▌";
const SATURATED_SUFFIX: &str = "\n… (generating)";

fn format_preview_text(raw: &str, saturated: bool) -> String {
    let suffix = if saturated {
        SATURATED_SUFFIX
    } else {
        STREAM_CURSOR
    };
    let with_cursor = format!("{raw}{suffix}");
    let closed = close_open_fences_for_preview(&with_cursor);
    if closed.chars().count() <= MAX_DISCORD_CHARS {
        closed
    } else {
        with_cursor
    }
}

fn valid_discord_image_embeds(urls: &[String]) -> Option<Vec<serde_json::Value>> {
    if urls.is_empty() || urls.len() > 10 {
        return None;
    }
    let all_valid = urls.iter().all(|u| {
        (u.starts_with("http://") || u.starts_with("https://"))
            && u.len() <= 2048
            && !u.contains(char::is_whitespace)
    });
    all_valid.then(|| {
        urls.iter()
            .map(|u| serde_json::json!({ "image": { "url": u } }))
            .collect()
    })
}

fn prepare_reply_payload(reply: Reply) -> (String, Vec<serde_json::Value>, Vec<Vec<ActionButton>>) {
    match reply {
        Reply::Images { urls, text, format } => {
            let txt = text.trim();
            if let Some(embeds) = valid_discord_image_embeds(&urls) {
                let content = if txt.is_empty() {
                    String::new()
                } else {
                    format_for_discord(txt, format)
                };
                return (content, embeds, Vec::new());
            }
            let mut combined = urls.join("\n");
            if !txt.is_empty() {
                if !combined.is_empty() {
                    combined.push_str("\n\n");
                }
                combined.push_str(&format_for_discord(txt, format));
            }
            (combined, Vec::new(), Vec::new())
        }
        Reply::Text {
            text,
            format,
            buttons,
        } => (format_for_discord(&text, format), Vec::new(), buttons),
        Reply::Json(val) => {
            let pretty = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
            (format!("```json\n{pretty}\n```"), Vec::new(), Vec::new())
        }
    }
}

struct DcChannelSink<'a> {
    api: &'a DiscordApi,
    channel_id: &'a str,
    reply_to_id: &'a str,
    sent_msg_id: Option<String>,
}

impl PreviewSink for DcChannelSink<'_> {
    fn start_typing(&self) -> Option<TypingHeartbeat> {
        let api = self.api.clone();
        let ch = self.channel_id.to_string();
        Some(TypingHeartbeat::spawn(TYPING_INTERVAL, move || {
            let api = api.clone();
            let ch = ch.clone();
            async move {
                let _ = api.trigger_typing(&ch).await;
            }
        }))
    }

    fn format_preview(&self, raw: &str, saturated: bool) -> String {
        format_preview_text(raw, saturated)
    }

    async fn send_or_edit_preview(&mut self, preview: &str) -> bool {
        if let Some(mid) = self.sent_msg_id.as_deref() {
            self.api
                .edit_message_best_effort(self.channel_id, mid, preview, &[], &[])
                .await
                .is_ok()
        } else if let Ok(mid) = self
            .api
            .send_message_best_effort(self.channel_id, Some(self.reply_to_id), preview, &[], &[])
            .await
        {
            self.sent_msg_id = Some(mid);
            true
        } else {
            false
        }
    }

    async fn deliver_detached(&mut self, memo_url: &str) {
        deliver_channel_text(
            self.api,
            self.channel_id,
            self.reply_to_id,
            self.sent_msg_id.as_deref(),
            memo_url,
            &[],
            &[],
        )
        .await;
    }

    async fn deliver_final(&mut self, reply: Reply) {
        let (text, embeds, buttons) = prepare_reply_payload(reply);
        deliver_channel_text(
            self.api,
            self.channel_id,
            self.reply_to_id,
            self.sent_msg_id.as_deref(),
            &text,
            &embeds,
            &buttons,
        )
        .await;
    }

    async fn deliver_error(&mut self, msg: &str) {
        deliver_channel_text(
            self.api,
            self.channel_id,
            self.reply_to_id,
            self.sent_msg_id.as_deref(),
            msg,
            &[],
            &[],
        )
        .await;
    }

    async fn cleanup_empty(&mut self) {
        if let Some(mid) = self.sent_msg_id.as_deref() {
            let _ = self.api.delete_message(self.channel_id, mid).await;
        }
    }
}

/// Streams a [`TurnStream`] into a normal Discord channel message (typing + progressive edits).
pub async fn deliver_channel_stream(
    api: &DiscordApi,
    channel_id: &str,
    reply_to_id: &str,
    stream: TurnStream,
) {
    let tracker = PreviewTracker::new(
        FIRST_PREVIEW_DELAY,
        FIRST_PREVIEW_CHARS,
        EDIT_THROTTLE,
        PREVIEW_MAX_CHARS,
    );
    let mut sink = DcChannelSink {
        api,
        channel_id,
        reply_to_id,
        sent_msg_id: None,
    };
    drive_turn_stream(stream, tracker, &mut sink).await;
}

async fn deliver_channel_text(
    api: &DiscordApi,
    channel_id: &str,
    reply_to_id: &str,
    sent_msg_id: Option<&str>,
    raw_text: &str,
    embeds: &[serde_json::Value],
    buttons: &[Vec<ActionButton>],
) {
    let mut chunks = split_discord_chunks(raw_text, SPLIT_BUDGET_CHARS);
    if chunks.is_empty() && !embeds.is_empty() {
        chunks.push(String::new());
    }
    if chunks.is_empty() {
        if let Some(mid) = sent_msg_id {
            let _ = api.delete_message(channel_id, mid).await;
        }
        return;
    }
    let last_idx = chunks.len().saturating_sub(1);
    for (idx, body) in chunks.into_iter().enumerate() {
        let row_buttons: &[Vec<ActionButton>] = if idx == last_idx { buttons } else { &[] };
        let chunk_embeds: &[serde_json::Value] = if idx == 0 { embeds } else { &[] };
        if idx == 0
            && let Some(mid) = sent_msg_id
            && api
                .edit_message(channel_id, mid, &body, chunk_embeds, row_buttons)
                .await
                .is_ok()
        {
            continue;
        }
        let reply_arg = (idx == 0).then_some(reply_to_id);
        if let Err(err) = api
            .send_message(channel_id, reply_arg, &body, chunk_embeds, row_buttons)
            .await
        {
            tracing::error!(channel_id, idx, error = %err, "discord send chunk failed");
        }
    }
}

#[derive(Clone, Copy)]
struct InteractionTarget<'a> {
    app_id: &'a str,
    token: &'a str,
    fallback_channel_id: Option<&'a str>,
}

#[derive(Clone, Copy)]
enum InteractionDeliveryMode {
    StreamFinal,
    UpdateInPlace,
    Followup,
}

impl InteractionDeliveryMode {
    const fn edit_first(self) -> bool {
        matches!(self, Self::StreamFinal | Self::UpdateInPlace)
    }

    const fn delete_on_empty(self) -> bool {
        matches!(self, Self::StreamFinal)
    }
}

struct DcInteractionSink<'a> {
    api: &'a DiscordApi,
    target: InteractionTarget<'a>,
}

impl PreviewSink for DcInteractionSink<'_> {
    fn format_preview(&self, raw: &str, saturated: bool) -> String {
        format_preview_text(raw, saturated)
    }

    async fn send_or_edit_preview(&mut self, preview: &str) -> bool {
        self.api
            .edit_interaction_original_best_effort(
                self.target.app_id,
                self.target.token,
                preview,
                &[],
                &[],
            )
            .await
            .is_ok()
    }

    async fn deliver_detached(&mut self, memo_url: &str) {
        deliver_interaction_text_mode(
            self.api,
            self.target,
            memo_url,
            &[],
            &[],
            InteractionDeliveryMode::StreamFinal,
        )
        .await;
    }

    async fn deliver_final(&mut self, reply: Reply) {
        deliver_interaction_reply_mode(
            self.api,
            self.target,
            reply,
            InteractionDeliveryMode::StreamFinal,
        )
        .await;
    }

    async fn deliver_error(&mut self, msg: &str) {
        deliver_interaction_text_mode(
            self.api,
            self.target,
            msg,
            &[],
            &[],
            InteractionDeliveryMode::StreamFinal,
        )
        .await;
    }

    async fn cleanup_empty(&mut self) {
        let _ = self
            .api
            .delete_interaction_original(self.target.app_id, self.target.token)
            .await;
    }
}

/// Streams a [`TurnStream`] into a deferred Discord Slash Command interaction (`@original` + followups).
pub async fn deliver_interaction_stream(
    api: &DiscordApi,
    app_id: &str,
    token: &str,
    fallback_channel_id: Option<&str>,
    stream: TurnStream,
) {
    let tracker = PreviewTracker::new(
        FIRST_PREVIEW_DELAY,
        FIRST_PREVIEW_CHARS,
        EDIT_THROTTLE,
        PREVIEW_MAX_CHARS,
    );
    let mut sink = DcInteractionSink {
        api,
        target: InteractionTarget {
            app_id,
            token,
            fallback_channel_id,
        },
    };
    drive_turn_stream(stream, tracker, &mut sink).await;
}

pub(crate) async fn deliver_interaction_update_reply(
    api: &DiscordApi,
    app_id: &str,
    token: &str,
    reply: Reply,
) {
    let target = InteractionTarget {
        app_id,
        token,
        fallback_channel_id: None,
    };
    deliver_interaction_reply_mode(api, target, reply, InteractionDeliveryMode::UpdateInPlace)
        .await;
}

pub(crate) async fn deliver_interaction_followup_reply(
    api: &DiscordApi,
    app_id: &str,
    token: &str,
    reply: Reply,
) {
    let target = InteractionTarget {
        app_id,
        token,
        fallback_channel_id: None,
    };
    deliver_interaction_reply_mode(api, target, reply, InteractionDeliveryMode::Followup).await;
}

async fn deliver_interaction_reply_mode(
    api: &DiscordApi,
    target: InteractionTarget<'_>,
    reply: Reply,
    mode: InteractionDeliveryMode,
) {
    let (text, embeds, buttons) = prepare_reply_payload(reply);
    deliver_interaction_text_mode(api, target, &text, &embeds, &buttons, mode).await;
}

async fn deliver_interaction_text_mode(
    api: &DiscordApi,
    target: InteractionTarget<'_>,
    raw_text: &str,
    embeds: &[serde_json::Value],
    buttons: &[Vec<ActionButton>],
    mode: InteractionDeliveryMode,
) {
    let edit_first = mode.edit_first();
    let delete_on_empty = mode.delete_on_empty();
    let mut chunks = if matches!(mode, InteractionDeliveryMode::UpdateInPlace) {
        if raw_text.trim().is_empty() {
            Vec::new()
        } else if raw_text.chars().count() <= MAX_DISCORD_CHARS {
            vec![raw_text.to_string()]
        } else {
            let truncated = rb_core::media::truncate_chars(raw_text, MAX_DISCORD_CHARS - 8);
            let mut closed = crate::render::discord::close_open_fences_for_preview(truncated);
            if closed.chars().count() < MAX_DISCORD_CHARS {
                closed.push('…');
            }
            if closed.chars().count() > MAX_DISCORD_CHARS {
                let tight = rb_core::media::truncate_chars(&closed, MAX_DISCORD_CHARS - 1);
                closed = format!("{tight}…");
            }
            vec![closed]
        }
    } else {
        split_discord_chunks(raw_text, SPLIT_BUDGET_CHARS)
    };
    if chunks.is_empty() && !embeds.is_empty() {
        chunks.push(String::new());
    }
    if chunks.is_empty() {
        if edit_first && delete_on_empty {
            let _ = api
                .delete_interaction_original(target.app_id, target.token)
                .await;
        }
        return;
    }
    let last_idx = chunks.len().saturating_sub(1);
    let mut webhook_expired = false;
    for (idx, body) in chunks.into_iter().enumerate() {
        let row_buttons: &[Vec<ActionButton>] = if idx == last_idx { buttons } else { &[] };
        let chunk_embeds: &[serde_json::Value] = if idx == 0 { embeds } else { &[] };
        if !webhook_expired {
            let res = if edit_first && idx == 0 {
                api.edit_interaction_original(
                    target.app_id,
                    target.token,
                    &body,
                    chunk_embeds,
                    row_buttons,
                )
                .await
            } else {
                api.send_interaction_followup(
                    target.app_id,
                    target.token,
                    &body,
                    chunk_embeds,
                    row_buttons,
                )
                .await
            };
            match res {
                Ok(()) => continue,
                Err(err) => {
                    if matches!(err.upstream_status(), Some(401 | 404))
                        && target.fallback_channel_id.is_some_and(|c| !c.is_empty())
                    {
                        tracing::warn!(idx, error = %err, "discord interaction webhook expired; falling back to channel message");
                        webhook_expired = true;
                    } else {
                        tracing::error!(idx, error = %err, "discord interaction send chunk failed");
                        continue;
                    }
                }
            }
        }
        if let Some(ch) = target.fallback_channel_id.filter(|c| !c.is_empty())
            && let Err(err) = api
                .send_message(ch, None, &body, chunk_embeds, row_buttons)
                .await
        {
            tracing::error!(channel_id = ch, idx, error = %err, "discord fallback channel send failed");
        }
    }
}

/// Splits Markdown across Discord's 2000-character limit while preserving fenced code blocks.
pub fn split_discord_chunks(text: &str, max_chars: usize) -> Vec<String> {
    split_fenced_chunks(text, max_chars)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discord::api::build_components;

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
