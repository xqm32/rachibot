//! Progressive streaming consumer over [`TurnStream`] with native `sendMessageDraft` (private chats),
//! `editMessageText` fallback, and `stopped_message_generation` cancellation.

use std::time::Duration;

use rb_core::{ActionButton, Reply, TextFormat};
use rb_engine::TurnStream;
use tokio_util::sync::CancellationToken;

use crate::common::{PreviewSink, PreviewTracker, TypingHeartbeat, drive_turn_stream_cancellable};
use crate::render::telegram::{MAX_TELEGRAM_CHARS, TelegramChunk, prepare_telegram_chunks};
use crate::telegram::api::TelegramApi;
use crate::telegram::types::ReplyTarget;

const FIRST_PREVIEW_DELAY: Duration = Duration::from_millis(350);
const FIRST_PREVIEW_CHARS: usize = 40;
const EDIT_THROTTLE: Duration = Duration::from_secs(1);
const TYPING_INTERVAL: Duration = Duration::from_secs(4);
const STREAM_CURSOR: &str = " ▌";
const SATURATED_SUFFIX: &str = "\n…";
const PREVIEW_MAX_CHARS: usize = MAX_TELEGRAM_CHARS - 16;

enum PreviewState {
    None,
    DraftPending { draft_id: i64 },
    DraftActive { draft_id: i64 },
    Message(i64),
}

impl PreviewState {
    const fn message_id(&self) -> Option<i64> {
        match self {
            Self::Message(id) => Some(*id),
            Self::None | Self::DraftPending { .. } | Self::DraftActive { .. } => None,
        }
    }
}

struct TgPreviewSink<'a> {
    api: &'a TelegramApi,
    target: ReplyTarget,
    preview: PreviewState,
    can_stop: bool,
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
        let draft_opt = match self.preview {
            PreviewState::DraftPending { draft_id } => Some((draft_id, false)),
            PreviewState::DraftActive { draft_id } => Some((draft_id, true)),
            PreviewState::None | PreviewState::Message(_) => None,
        };
        if let Some((draft_id, active)) = draft_opt {
            match self
                .api
                .send_message_draft_best_effort(self.target, draft_id, preview, self.can_stop)
                .await
            {
                Ok(()) => {
                    self.preview = PreviewState::DraftActive { draft_id };
                    return true;
                }
                Err(err) if !active && matches!(err.upstream_status(), Some(400 | 404)) => {
                    self.preview = PreviewState::None;
                }
                Err(_) => return false,
            }
        }
        if let Some(msg_id) = self.preview.message_id() {
            self.api
                .edit_message_text_best_effort(self.target.chat_id, msg_id, preview, &[])
                .await
                .is_ok()
        } else if let Ok(msg_id) = self
            .api
            .send_message_best_effort(self.target, preview, &[])
            .await
        {
            self.preview = PreviewState::Message(msg_id);
            true
        } else {
            false
        }
    }

    async fn deliver_detached(&mut self, memo_url: &str) {
        deliver_text_chunks(
            self.api,
            self.target,
            self.preview.message_id(),
            memo_url,
            TextFormat::Plain,
            &[],
        )
        .await;
    }

    async fn deliver_final(&mut self, reply: Reply) {
        deliver_final_reply(self.api, self.target, self.preview.message_id(), reply).await;
    }

    async fn deliver_error(&mut self, msg: &str) {
        if let Some(msg_id) = self.preview.message_id()
            && self
                .api
                .edit_message_text(self.target.chat_id, msg_id, msg, &[])
                .await
                .is_ok()
        {
            return;
        }
        if let Err(err) = self.api.send_message(self.target, msg, &[]).await {
            tracing::error!(chat_id = self.target.chat_id, error = %err, "telegram send error failed");
        }
    }

    async fn deliver_stopped(&mut self, partial: &str, saturated: bool) {
        if partial.trim().is_empty() {
            self.cleanup_empty().await;
            return;
        }
        let body = if saturated {
            format!("{}{SATURATED_SUFFIX}\n\n⏹", partial.trim_end())
        } else {
            format!("{}\n\n⏹", partial.trim_end())
        };
        deliver_text_chunks(
            self.api,
            self.target,
            self.preview.message_id(),
            &body,
            TextFormat::Plain,
            &[],
        )
        .await;
    }

    async fn cleanup_empty(&mut self) {
        if let Some(msg_id) = self.preview.message_id() {
            let _ = self.api.delete_message(self.target.chat_id, msg_id).await;
        }
    }
}

/// Drives `stream` to completion, progressively editing a Telegram preview message roughly
/// once per second during generation and delivering final formatted HTML/images/buttons cleanly.
pub async fn deliver_streaming_reply(api: &TelegramApi, target: ReplyTarget, stream: TurnStream) {
    deliver_streaming_reply_with_stop(api, target, stream, None, None).await;
}

/// Drives `stream` using native `sendMessageDraft` (when `draft_id` is `Some`) with automatic
/// fallback to `sendMessage`/`editMessageText` and optional `stopped_message_generation` cancel.
pub async fn deliver_streaming_reply_with_stop(
    api: &TelegramApi,
    target: ReplyTarget,
    stream: TurnStream,
    draft_id: Option<i64>,
    stop_cancel: Option<CancellationToken>,
) {
    let tracker = PreviewTracker::new(
        FIRST_PREVIEW_DELAY,
        FIRST_PREVIEW_CHARS,
        EDIT_THROTTLE,
        PREVIEW_MAX_CHARS,
    )
    .with_utf16(true);
    let can_stop = stop_cancel.is_some();
    let mut sink = TgPreviewSink {
        api,
        target,
        preview: match draft_id {
            Some(id) => PreviewState::DraftPending { draft_id: id },
            None => PreviewState::None,
        },
        can_stop,
    };
    drive_turn_stream_cancellable(stream, tracker, &mut sink, stop_cancel).await;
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
                    let _ = api.send_message(photo_target, url, &[]).await;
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
    let html_chunks: Vec<TelegramChunk> = prepare_telegram_chunks(raw_text, format);
    if html_chunks.is_empty() {
        if let Some(msg_id) = sent_msg_id {
            let _ = api.delete_message(target.chat_id, msg_id).await;
        }
        return;
    }

    let last_idx = html_chunks.len().saturating_sub(1);
    for (idx, chunk) in html_chunks.into_iter().enumerate() {
        let row_buttons: &[Vec<ActionButton>] = if idx == last_idx { buttons } else { &[] };
        if idx == 0
            && let Some(msg_id) = sent_msg_id
            && api
                .edit_chunk(target.chat_id, msg_id, &chunk, row_buttons)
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
        if let Err(err) = api.send_chunk(chunk_target, &chunk, row_buttons).await {
            tracing::error!(chat_id = target.chat_id, idx, error = %err, "telegram send chunk failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rb_infra::test_support::{MockHttpServer, MockResponse, shared_http};

    use super::*;

    fn test_api(base: &str) -> TelegramApi {
        TelegramApi::with_bases("tok", base, base, shared_http().unwrap())
    }

    async fn run_sink_preview_cycle<'a>(
        api: &'a TelegramApi,
        target: ReplyTarget,
        draft_id: Option<i64>,
        stop_cancel: Option<CancellationToken>,
        preview_text: &str,
    ) -> TgPreviewSink<'a> {
        let mut sink = TgPreviewSink {
            api,
            target,
            preview: match draft_id {
                Some(id) => PreviewState::DraftPending { draft_id: id },
                None => PreviewState::None,
            },
            can_stop: stop_cancel.is_some(),
        };
        assert!(sink.send_or_edit_preview(preview_text).await);
        sink
    }

    #[tokio::test]
    async fn draft_streams_in_private_falls_back_on_400_and_persists_partial_on_stop() {
        // 1. Private chat uses sendMessageDraft with can_stop/keep_on_stop, then finalizes via sendMessage.
        let srv_ok = MockHttpServer::spawn_handler(|_, req| {
            if req.path().contains("sendMessageDraft") {
                MockResponse::json(r#"{"ok":true,"result":true}"#)
            } else {
                MockResponse::json(r#"{"ok":true,"result":{"message_id":11}}"#)
            }
        })
        .await
        .unwrap();
        let api_ok = test_api(srv_ok.url());
        let dm = ReplyTarget {
            chat_id: 7,
            thread_id: 0,
            message_id: 3,
            is_private: true,
        };
        let cancel = CancellationToken::new();
        let mut sink = run_sink_preview_cycle(&api_ok, dm, Some(42), Some(cancel), "hello").await;
        assert!(matches!(
            sink.preview,
            PreviewState::DraftActive { draft_id: 42 }
        ));
        sink.deliver_final(Reply::text("hello world")).await;
        let reqs = srv_ok.requests();
        assert!(reqs.iter().any(|r| {
            r.path().contains("sendMessageDraft")
                && r.body.contains("\"draft_id\":42")
                && r.body.contains("\"can_stop\":true")
                && r.body.contains("\"keep_on_stop\":false")
        }));
        assert!(reqs.iter().any(|r| r.path().contains("sendMessage")));

        // 2. HTTP 400 on initial sendMessageDraft falls back immediately to sendMessage.
        let draft_calls = Arc::new(AtomicUsize::new(0));
        let draft_calls_bg = Arc::clone(&draft_calls);
        let srv_400 = MockHttpServer::spawn_handler(move |_, req| {
            if req.path().contains("sendMessageDraft") {
                draft_calls_bg.fetch_add(1, Ordering::Relaxed);
                MockResponse::status(
                    400,
                    "Bad Request",
                    "application/json",
                    r#"{"ok":false,"error_code":400,"description":"Bad Request: forum mode required"}"#,
                )
            } else {
                MockResponse::json(r#"{"ok":true,"result":{"message_id":55}}"#)
            }
        })
        .await
        .unwrap();
        let api_400 = test_api(srv_400.url());
        let mut sink_400 = run_sink_preview_cycle(&api_400, dm, Some(9), None, "fallback").await;
        assert_eq!(sink_400.preview.message_id(), Some(55));
        // Next preview edits message 55 without retrying sendMessageDraft.
        assert!(sink_400.send_or_edit_preview("fallback 2").await);
        assert_eq!(draft_calls.load(Ordering::Relaxed), 1);

        // 2b. Transient 500 before success returns false for backoff without falling back.
        let srv_500 = MockHttpServer::spawn_handler(|_, _| {
            MockResponse::status(
                500,
                "Internal Server Error",
                "application/json",
                r#"{"ok":false,"error_code":500,"description":"transient"}"#,
            )
        })
        .await
        .unwrap();
        let api_500 = test_api(srv_500.url());
        let mut sink_500 = TgPreviewSink {
            api: &api_500,
            target: dm,
            preview: PreviewState::DraftPending { draft_id: 12 },
            can_stop: false,
        };
        assert!(!sink_500.send_or_edit_preview("retry me").await);
        assert!(matches!(
            sink_500.preview,
            PreviewState::DraftPending { draft_id: 12 }
        ));

        // 2c. HTTP 400 after an earlier draft succeeded returns false without falling back.
        let calls_after_ok = Arc::new(AtomicUsize::new(0));
        let calls_after_ok_bg = Arc::clone(&calls_after_ok);
        let srv_late_400 = MockHttpServer::spawn_handler(move |_, req| {
            if req.path().contains("sendMessageDraft")
                && calls_after_ok_bg.fetch_add(1, Ordering::Relaxed) == 0
            {
                MockResponse::json(r#"{"ok":true,"result":true}"#)
            } else {
                MockResponse::status(
                    400,
                    "Bad Request",
                    "application/json",
                    r#"{"ok":false,"error_code":400,"description":"late error"}"#,
                )
            }
        })
        .await
        .unwrap();
        let api_late = test_api(srv_late_400.url());
        let mut sink_late = run_sink_preview_cycle(&api_late, dm, Some(13), None, "first").await;
        assert!(matches!(
            sink_late.preview,
            PreviewState::DraftActive { draft_id: 13 }
        ));
        assert!(!sink_late.send_or_edit_preview("second").await);
        assert!(matches!(
            sink_late.preview,
            PreviewState::DraftActive { draft_id: 13 }
        ));

        // 3. Group chat (draft_id: None) skips sendMessageDraft entirely.
        let grp = ReplyTarget {
            chat_id: -100,
            thread_id: 0,
            message_id: 8,
            is_private: false,
        };
        let mut sink_grp = run_sink_preview_cycle(&api_ok, grp, None, None, "grp").await;
        assert_eq!(sink_grp.preview.message_id(), Some(11));
        sink_grp.cleanup_empty().await;

        // 4. Stop cancellation halts stream and persists partial text + stop marker (and ellipsis when saturated).
        let srv_stop = MockHttpServer::spawn_handler(|_, _| {
            MockResponse::json(r#"{"ok":true,"result":{"message_id":77}}"#)
        })
        .await
        .unwrap();
        let api_stop = test_api(srv_stop.url());
        let mut tracker =
            PreviewTracker::new(Duration::from_secs(60), 1000, Duration::from_secs(1), 1000);
        tracker.push_delta("partial answer");
        let mut sink_stop = TgPreviewSink {
            api: &api_stop,
            target: dm,
            preview: PreviewState::DraftPending { draft_id: 3 },
            can_stop: true,
        };
        sink_stop.deliver_stopped(tracker.raw_text(), false).await;
        sink_stop.deliver_stopped(tracker.raw_text(), true).await;
        let stop_reqs = srv_stop.requests();
        assert!(stop_reqs.iter().any(|r| {
            r.path().contains("sendMessage") && r.body.contains("partial answer\\n\\n⏹")
        }));
        assert!(stop_reqs.iter().any(|r| {
            r.path().contains("sendMessage") && r.body.contains("partial answer\\n…\\n\\n⏹")
        }));
    }
}
