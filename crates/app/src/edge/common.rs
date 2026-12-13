//! Shared edge delivery helpers (code-fence-aware chunking, typing heartbeat,
//! streaming preview throttling, and card suggestion layout).

use std::borrow::Cow;
use std::time::{Duration, Instant};

use rb_core::ActionButton;
use rb_core::i18n::Locale;
use rb_core::media::truncate_chars;
use tokio_util::sync::CancellationToken;

const MAX_FENCE_LANG_CHARS: usize = 32;
const FENCE_CLOSING: &str = "\n```";
const MAX_BACKOFF_SHIFT: u32 = 4;

/// Splits `text` into chunks each at most `max_chars` Unicode scalar values,
/// preserving fenced code blocks across splits and keeping leading indentation.
pub(crate) fn split_fenced_chunks(text: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 || text.trim().is_empty() {
        return Vec::new();
    }
    let normalized: Cow<'_, str> = if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    };
    if normalized.chars().count() <= max_chars {
        return vec![normalized.into_owned()];
    }

    let closing_chars = FENCE_CLOSING.chars().count();
    let mut chunks = Vec::new();
    let mut open_fence: Option<String> = None;
    let mut rem = normalized.as_ref();

    while !rem.is_empty() {
        let prefix = open_fence
            .as_deref()
            .filter(|fence| fence.chars().count() + 1 + closing_chars < max_chars)
            .map_or_else(String::new, |fence| format!("{fence}\n"));
        let prefix_chars = prefix.chars().count();

        if prefix_chars + rem.chars().count() <= max_chars {
            let chunk = if prefix.is_empty() {
                rem.to_string()
            } else {
                format!("{prefix}{rem}")
            };
            if !chunk.is_empty() {
                chunks.push(chunk);
            }
            break;
        }

        // Reserve space for the closing fence in case a block stays open at chunk end.
        let budget = max_chars
            .saturating_sub(prefix_chars)
            .saturating_sub(closing_chars)
            .max(1)
            .min(max_chars.saturating_sub(prefix_chars).max(1));

        let max_byte = byte_offset_for_chars(rem, budget);
        let slice = &rem[..max_byte];

        let (head, raw_next_rem, split_on_nl) = if let Some(nl) = slice.rfind('\n') {
            let raw_head = rem[..nl].trim_end_matches('\n');
            if raw_head.is_empty() {
                (slice, &rem[max_byte..], false)
            } else {
                (raw_head, &rem[nl + 1..], true)
            }
        } else if let Some((ws, ch)) = slice.char_indices().rfind(|(_, c)| c.is_whitespace()) {
            if rem[..ws].trim().is_empty() {
                (slice, &rem[max_byte..], false)
            } else {
                (&rem[..ws], &rem[ws + ch.len_utf8()..], false)
            }
        } else {
            (slice, &rem[max_byte..], false)
        };

        // Ensure strict forward progress even on degenerate inputs where head is empty.
        let (head, raw_next_rem, split_on_nl) =
            if head.is_empty() && raw_next_rem.len() == rem.len() {
                (slice, &rem[max_byte..], false)
            } else {
                (head, raw_next_rem, split_on_nl)
            };

        let mut next_fence = open_fence.clone();
        for line in head.split('\n') {
            update_fence_state(line, &mut next_fence);
        }

        let append_closing = next_fence.is_some()
            && prefix_chars + head.chars().count() + closing_chars <= max_chars;
        if let Some(ref fence) = next_fence
            && (!append_closing || fence.chars().count() + 1 + closing_chars >= max_chars)
        {
            next_fence = None;
        }

        let mut chunk = String::with_capacity(
            prefix.len()
                + head.len()
                + if append_closing {
                    FENCE_CLOSING.len()
                } else {
                    0
                },
        );
        chunk.push_str(&prefix);
        chunk.push_str(head);
        if append_closing {
            chunk.push_str(FENCE_CLOSING);
        }
        if !chunk.is_empty() {
            chunks.push(chunk);
        }

        rem = if split_on_nl && next_fence.is_none() {
            raw_next_rem.trim_start_matches('\n')
        } else {
            raw_next_rem
        };
        open_fence = next_fence;
    }

    chunks
}

fn byte_offset_for_chars(s: &str, max_chars: usize) -> usize {
    if max_chars == 0 {
        return 0;
    }
    s.char_indices()
        .nth(max_chars)
        .map_or(s.len(), |(idx, _)| idx)
}

fn update_fence_state(line: &str, open_fence: &mut Option<String>) {
    let trimmed = line.trim_end_matches('\r').trim_start();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return;
    };
    if open_fence.is_some() {
        if rest.trim().is_empty() {
            *open_fence = None;
        }
    } else if !rest.contains('`') {
        let info = rest.trim();
        let token = info.split_whitespace().next().unwrap_or("");
        let capped: String = token.chars().take(MAX_FENCE_LANG_CHARS).collect();
        let fence = if capped.is_empty() {
            "```".to_string()
        } else {
            format!("```{capped}")
        };
        *open_fence = Some(fence);
    }
}

/// Cancels the background typing indicator task when dropped.
pub(crate) struct TypingHeartbeat {
    cancel: CancellationToken,
}

impl TypingHeartbeat {
    /// Spawns a background task invoking `tick` on `period` with delayed missed-tick handling.
    pub(crate) fn spawn<F, Fut>(period: Duration, mut tick: F) -> Self
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let cancel = CancellationToken::new();
        let child = cancel.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    () = child.cancelled() => break,
                    _ = interval.tick() => {
                        tick().await;
                    }
                }
            }
        });
        Self { cancel }
    }
}

impl Drop for TypingHeartbeat {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Coordinates rate-limited streaming preview edits with duplicate suppression and failure backoff.
pub(crate) struct PreviewTracker {
    buf: String,
    started: Instant,
    last_edit: Option<Instant>,
    last_sent: String,
    consecutive_failures: u32,
    first_delay: Duration,
    first_chars: usize,
    edit_throttle: Duration,
    max_chars: usize,
}

impl PreviewTracker {
    /// Creates a new preview tracker with platform throttling and character limits.
    pub(crate) fn new(
        first_delay: Duration,
        first_chars: usize,
        edit_throttle: Duration,
        max_chars: usize,
    ) -> Self {
        Self {
            buf: String::new(),
            started: Instant::now(),
            last_edit: None,
            last_sent: String::new(),
            consecutive_failures: 0,
            first_delay,
            first_chars,
            edit_throttle,
            max_chars,
        }
    }

    /// Appends a streamed text delta.
    pub(crate) fn push_delta(&mut self, delta: &str) {
        self.buf.push_str(delta);
    }

    /// Returns true when timing, buffer length, and failure backoff allow sending a preview update.
    pub(crate) fn ready_to_flush(&self) -> bool {
        if self.buf.trim().is_empty() {
            return false;
        }
        if let Some(last) = self.last_edit {
            return last.elapsed() >= self.effective_throttle();
        }
        self.started.elapsed() >= self.first_delay || self.buf.chars().count() >= self.first_chars
    }

    /// Returns a preview candidate truncated to `max_chars` if it changed since the last send.
    pub(crate) fn next_preview_text<F>(&self, format_fn: F) -> Option<String>
    where
        F: FnOnce(&str) -> String,
    {
        let preview_src = truncate_chars(&self.buf, self.max_chars);
        let formatted = format_fn(preview_src);
        if formatted.is_empty() || formatted == self.last_sent {
            return None;
        }
        Some(formatted)
    }

    /// Records a successful initial post or edit with its rendered text.
    pub(crate) fn record_success(&mut self, formatted: String) {
        self.last_edit = Some(Instant::now());
        self.last_sent = formatted;
        self.consecutive_failures = 0;
    }

    /// Records a failed post or edit and widens the backoff window.
    pub(crate) fn record_failure(&mut self) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.last_edit = Some(Instant::now());
    }

    fn effective_throttle(&self) -> Duration {
        let shift = self.consecutive_failures.min(MAX_BACKOFF_SHIFT);
        self.edit_throttle.saturating_mul(1u32 << shift)
    }
}

/// Packs button items into fixed-width rows for platform inline keyboards/action rows.
pub(crate) fn pack_button_rows<T>(items: Vec<T>, max_per_row: usize) -> Vec<Vec<T>> {
    let per_row = max_per_row.max(1);
    let mut rows = Vec::new();
    let mut current = Vec::with_capacity(per_row);
    for item in items {
        current.push(item);
        if current.len() == per_row {
            rows.push(std::mem::replace(&mut current, Vec::with_capacity(per_row)));
        }
    }
    if !current.is_empty() {
        rows.push(current);
    }
    rows
}

/// Parses card suggestion callback data (`c:zh:`, `c:en:`, `card:chs:`, `card:en:`).
pub(crate) fn parse_card_callback(data: &str) -> Option<(bool, Locale, &str)> {
    data.strip_prefix("c:zh:")
        .map(|q| (true, Locale::Zh, q))
        .or_else(|| data.strip_prefix("c:en:").map(|q| (false, Locale::En, q)))
        .or_else(|| {
            data.strip_prefix("card:chs:")
                .map(|q| (true, Locale::Zh, q))
        })
        .or_else(|| {
            data.strip_prefix("card:en:")
                .map(|q| (false, Locale::En, q))
        })
}

/// Builds up to 3 rows of 2 card suggestion buttons respecting platform `callback_data`/`custom_id` byte caps.
pub(crate) fn build_card_suggestion_rows(
    names: &[String],
    is_chs: bool,
    max_data_bytes: usize,
) -> Vec<Vec<ActionButton>> {
    let prefix = if is_chs { "c:zh:" } else { "c:en:" };
    let items: Vec<ActionButton> = names
        .iter()
        .filter(|name| prefix.len() + name.len() <= max_data_bytes)
        .take(6)
        .map(|name| ActionButton {
            label: name.clone(),
            data: format!("{prefix}{name}"),
        })
        .collect();
    pack_button_rows(items, 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_fenced_chunks_preserves_indentation_and_caps_fence_lang() {
        let long_lang = "a".repeat(64);
        let body = format!("```{long_lang}\n    line_one\n    line_two\n    line_three\n```");
        let chunks = split_fenced_chunks(&body, 88);
        assert!(chunks.len() >= 2);
        for chunk in &chunks {
            assert!(
                chunk.chars().count() <= 88,
                "chunk exceeded limit: {} chars: {chunk:?}",
                chunk.chars().count()
            );
        }
        let expected_fence = format!("```{}", "a".repeat(MAX_FENCE_LANG_CHARS));
        assert!(chunks[0].starts_with(&expected_fence));
        assert!(chunks[1].starts_with(&format!("{expected_fence}\n    line_")));
    }

    #[test]
    fn card_helpers_parse_and_pack_suggestions() {
        assert_eq!(
            parse_card_callback("c:zh:可莉"),
            Some((true, Locale::Zh, "可莉"))
        );
        assert_eq!(
            parse_card_callback("card:en:Klee"),
            Some((false, Locale::En, "Klee"))
        );
        assert_eq!(parse_card_callback("other:x"), None);

        let names: Vec<String> = (0..8).map(|i| format!("Card_{i}")).collect();
        let rows = build_card_suggestion_rows(&names, false, 64);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].len(), 2);
        assert_eq!(rows[0][0].data, "c:en:Card_0");
    }
}
