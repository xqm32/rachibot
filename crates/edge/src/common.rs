//! Shared edge delivery helpers (code-fence-aware chunking, typing heartbeat,
//! streaming preview throttling, and card suggestion layout).

use std::borrow::Cow;
use std::time::{Duration, Instant};

use rb_core::ActionButton;
use rb_core::i18n::Locale;
use rb_core::media::{truncate_chars, truncate_utf16, utf16_len};
use tokio_util::sync::CancellationToken;

const MAX_FENCE_LANG_CHARS: usize = 32;
const FENCE_CLOSING: &str = "\n```";
const MAX_BACKOFF_SHIFT: u32 = 4;

#[derive(Clone)]
struct OpenFence {
    ticks: usize,
    opener: String,
    closing: String,
}

/// Strips up to 3 leading ASCII spaces per `CommonMark` block/fence indentation rules.
pub(crate) fn trim_up_to_3_spaces(s: &str) -> &str {
    let spaces = s.bytes().take(3).take_while(|&b| b == b' ').count();
    s.get(spaces..).unwrap_or("")
}

/// Parses an opening backtick fence line, returning `(backtick_count, lang_token)`.
pub(crate) fn parse_fence_open(line: &str) -> Option<(usize, &str)> {
    let trimmed = trim_up_to_3_spaces(line.trim_end_matches('\r'));
    let ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
    if ticks < 3 {
        return None;
    }
    let info = trimmed.get(ticks..)?.trim();
    if info.contains('`') {
        return None;
    }
    let lang = info.split_whitespace().next().unwrap_or("");
    Some((ticks, lang))
}

/// Reports whether `line` is a closing `CommonMark` backtick fence with at least `min_ticks` backticks.
pub(crate) fn is_fence_close(line: &str, min_ticks: usize) -> bool {
    let trimmed = trim_up_to_3_spaces(line.trim_end_matches('\r'));
    let ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
    if ticks < min_ticks.max(3) {
        return false;
    }
    trimmed
        .get(ticks..)
        .is_some_and(|rest| rest.bytes().all(|b| matches!(b, b' ' | b'\t')))
}

fn measure_units(s: &str, utf16: bool) -> usize {
    if utf16 {
        utf16_len(s)
    } else {
        s.chars().count()
    }
}

fn fits_within_units(s: &str, max_units: usize, utf16: bool) -> bool {
    if s.len() <= max_units {
        return true;
    }
    let mut count = 0usize;
    if utf16 {
        for ch in s.chars() {
            count += ch.len_utf16();
            if count > max_units {
                return false;
            }
        }
    } else {
        for _ in s.chars() {
            count += 1;
            if count > max_units {
                return false;
            }
        }
    }
    true
}

fn byte_offset_for_units(s: &str, max_units: usize, utf16: bool) -> usize {
    if max_units == 0 {
        return 0;
    }
    if utf16 {
        truncate_utf16(s, max_units).len()
    } else {
        s.char_indices()
            .nth(max_units)
            .map_or(s.len(), |(idx, _)| idx)
    }
}

/// Splits `text` into chunks each at most `max_chars` Unicode scalar values,
/// preserving fenced code blocks across splits and keeping leading indentation.
pub(crate) fn split_fenced_chunks(text: &str, max_chars: usize) -> Vec<String> {
    split_fenced_chunks_inner(text, max_chars, false)
}

/// Splits `text` into chunks each at most `max_utf16` UTF-16 code units,
/// preserving fenced code blocks across splits and keeping leading indentation.
pub(crate) fn split_fenced_chunks_utf16(text: &str, max_utf16: usize) -> Vec<String> {
    split_fenced_chunks_inner(text, max_utf16, true)
}

fn split_fenced_chunks_inner(text: &str, max_units: usize, utf16: bool) -> Vec<String> {
    if max_units == 0 || text.trim().is_empty() {
        return Vec::new();
    }
    let normalized: Cow<'_, str> = if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    };
    if fits_within_units(&normalized, max_units, utf16) {
        return vec![normalized.into_owned()];
    }

    let default_closing_units = measure_units(FENCE_CLOSING, utf16);
    let mut chunks = Vec::new();
    let mut open_fence: Option<OpenFence> = None;
    let mut rem = normalized.as_ref();

    while !rem.is_empty() {
        if let Some(ref fence) = open_fence
            && let Some(after_close) = consume_leading_fence_close(rem, fence.ticks)
        {
            open_fence = None;
            rem = after_close;
            continue;
        }
        if rem.trim().is_empty() {
            break;
        }

        let (prefix, active_closing_units) = match open_fence.as_ref() {
            Some(fence) => {
                let c_units = measure_units(&fence.closing, utf16);
                if measure_units(&fence.opener, utf16) + 1 + c_units < max_units {
                    (format!("{}\n", fence.opener), c_units)
                } else {
                    (String::new(), default_closing_units)
                }
            }
            None => (String::new(), default_closing_units),
        };
        let prefix_units = measure_units(&prefix, utf16);

        if prefix_units <= max_units && fits_within_units(rem, max_units - prefix_units, utf16) {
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

        let mut cur_budget = max_units
            .saturating_sub(prefix_units)
            .saturating_sub(active_closing_units)
            .max(1)
            .min(max_units.saturating_sub(prefix_units).max(1));

        let (head, raw_next_rem, split_on_nl, mut next_fence, append_closing) = loop {
            let (mut head, mut raw_next_rem, mut split_on_nl) =
                pick_chunk_split(rem, cur_budget, utf16);
            let mut next_fence = open_fence.clone();
            for line in head.split('\n') {
                update_fence_state(line, &mut next_fence);
            }

            if let Some((open_start, open_end)) =
                find_empty_trailing_fence_open(head, open_fence.as_ref())
            {
                let before_open = rem.get(..open_start).unwrap_or("").trim_end_matches('\n');
                if before_open.trim().is_empty() {
                    let min_split_byte = if rem.as_bytes().get(open_end) == Some(&b'\n') {
                        open_end + 1
                    } else {
                        open_end
                    };
                    (head, raw_next_rem, split_on_nl) =
                        pick_chunk_split_after(rem, cur_budget, utf16, min_split_byte);
                } else {
                    head = before_open;
                    raw_next_rem = rem.get(open_start..).unwrap_or("");
                    split_on_nl = false;
                }
                next_fence.clone_from(&open_fence);
                for line in head.split('\n') {
                    update_fence_state(line, &mut next_fence);
                }
            }

            let next_closing_units = next_fence
                .as_ref()
                .map_or(0, |f| measure_units(&f.closing, utf16));
            let append_closing = next_fence.is_some()
                && prefix_units + measure_units(head, utf16) + next_closing_units <= max_units;
            if next_fence.is_some()
                && !append_closing
                && prefix_units + next_closing_units < max_units
            {
                let retry_budget = max_units
                    .saturating_sub(prefix_units)
                    .saturating_sub(next_closing_units);
                if retry_budget >= 1 && retry_budget < cur_budget {
                    cur_budget = retry_budget;
                    continue;
                }
            }
            break (head, raw_next_rem, split_on_nl, next_fence, append_closing);
        };

        let closing_slice = if append_closing {
            next_fence.as_ref().map_or("", |f| f.closing.as_str())
        } else {
            ""
        };
        let next_closing_units = measure_units(closing_slice, utf16);
        if !head.trim().is_empty() {
            let mut chunk = String::with_capacity(prefix.len() + head.len() + closing_slice.len());
            chunk.push_str(&prefix);
            chunk.push_str(head);
            chunk.push_str(closing_slice);
            chunks.push(chunk);
        }
        if let Some(ref fence) = next_fence
            && (!append_closing
                || measure_units(&fence.opener, utf16) + 1 + next_closing_units >= max_units)
        {
            next_fence = None;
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

fn consume_leading_fence_close(rem: &str, ticks: usize) -> Option<&str> {
    let mut offset = 0usize;
    for line in rem.split('\n') {
        let line_end = offset + line.len();
        let after = if line_end < rem.len() {
            rem.get(line_end + 1..).unwrap_or("")
        } else {
            ""
        };
        if is_fence_close(line, ticks) {
            return Some(after.trim_start_matches('\n'));
        }
        if !line.trim().is_empty() {
            return None;
        }
        offset = line_end.saturating_add(1);
    }
    None
}

fn find_empty_trailing_fence_open(
    head: &str,
    initial_fence: Option<&OpenFence>,
) -> Option<(usize, usize)> {
    let mut state = initial_fence.cloned();
    let mut last_open: Option<(usize, usize)> = None;
    let mut has_content_after_open = false;
    let mut offset = 0usize;
    for line in head.split('\n') {
        let line_end = offset + line.len();
        let was_open = state.is_some();
        update_fence_state(line, &mut state);
        if !was_open && state.is_some() {
            last_open = Some((offset, line_end));
            has_content_after_open = false;
        } else if state.is_none() {
            last_open = None;
            has_content_after_open = false;
        } else if last_open.is_some() && !line.trim().is_empty() {
            has_content_after_open = true;
        }
        offset = line_end.saturating_add(1);
    }
    if state.is_some() && !has_content_after_open {
        last_open
    } else {
        None
    }
}

fn pick_chunk_split_after(
    rem: &str,
    budget: usize,
    utf16: bool,
    min_split_byte: usize,
) -> (&str, &str, bool) {
    let mut max_byte = byte_offset_for_units(rem, budget, utf16);
    if max_byte == 0 {
        max_byte = rem.chars().next().map_or(rem.len(), char::len_utf8);
    }
    if max_byte <= min_split_byte {
        return pick_chunk_split(rem, budget, utf16);
    }
    let slice = rem.get(..max_byte).unwrap_or(rem);
    let tail_after_max = rem.get(max_byte..).unwrap_or("");
    let searchable = slice.get(min_split_byte..).unwrap_or("");
    if let Some((rel_ws, ch)) = searchable.char_indices().rfind(|(_, c)| c.is_whitespace()) {
        let abs_ws = min_split_byte + rel_ws;
        if let (Some(before_ws), Some(after_ws)) =
            (rem.get(..abs_ws), rem.get(abs_ws + ch.len_utf8()..))
            && !before_ws
                .get(min_split_byte..)
                .unwrap_or("")
                .trim()
                .is_empty()
        {
            return (before_ws, after_ws, ch == '\n');
        }
    }
    (slice, tail_after_max, false)
}

fn pick_chunk_split(rem: &str, budget: usize, utf16: bool) -> (&str, &str, bool) {
    let mut max_byte = byte_offset_for_units(rem, budget, utf16);
    if max_byte == 0 {
        // Single non-BMP scalar exceeds budget=1 UTF-16 unit; emit at least one char to advance.
        max_byte = rem.chars().next().map_or(rem.len(), char::len_utf8);
    }
    let slice = rem.get(..max_byte).unwrap_or(rem);
    let tail_after_max = rem.get(max_byte..).unwrap_or("");

    let (head, raw_next_rem, split_on_nl) = if let Some((raw_before_nl, after_nl)) = slice
        .rfind('\n')
        .and_then(|nl| Some((rem.get(..nl)?, rem.get(nl + 1..)?)))
    {
        let raw_head = raw_before_nl.trim_end_matches('\n');
        if raw_head.trim().is_empty() {
            (slice, tail_after_max, false)
        } else {
            (raw_head, after_nl, true)
        }
    } else if let Some((before_ws, after_ws)) = slice
        .char_indices()
        .rfind(|(_, c)| c.is_whitespace())
        .and_then(|(ws, ch)| Some((rem.get(..ws)?, rem.get(ws + ch.len_utf8()..)?)))
    {
        if before_ws.trim().is_empty() {
            (slice, tail_after_max, false)
        } else {
            (before_ws, after_ws, false)
        }
    } else {
        (slice, tail_after_max, false)
    };

    // Ensure strict forward progress even on degenerate inputs where head is empty.
    if head.is_empty() && raw_next_rem.len() == rem.len() {
        (slice, tail_after_max, false)
    } else {
        (head, raw_next_rem, split_on_nl)
    }
}

fn update_fence_state(line: &str, open_fence: &mut Option<OpenFence>) {
    if let Some(fence) = open_fence {
        if is_fence_close(line, fence.ticks) {
            *open_fence = None;
        }
        return;
    }
    if let Some((ticks, lang)) = parse_fence_open(line) {
        let capped: String = lang.chars().take(MAX_FENCE_LANG_CHARS).collect();
        let ticks_str = "`".repeat(ticks);
        let opener = format!("{ticks_str}{capped}");
        let closing = format!("\n{ticks_str}");
        *open_fence = Some(OpenFence {
            ticks,
            opener,
            closing,
        });
    }
}

pub(crate) fn is_valid_context_header(mods: &str) -> bool {
    mods == ">"
        || mods
            .strip_prefix('<')
            .and_then(|s| s.strip_suffix('>'))
            .is_some_and(|n| {
                !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<u32>().is_ok()
            })
}

/// Rewrites `<known_cmd>[<dsl_mods>]` + `tail` into `[<dsl_mods> ]<lower_cmd>[ <tail>]`
/// when the base command prefix before DSL delimiters (`#`, `>`, `<`) is registered.
pub fn rewrite_known_command_token(cmd_with_mods: &str, tail: &str) -> Option<String> {
    if cmd_with_mods.is_empty() {
        return None;
    }
    let mod_idx = cmd_with_mods.find(['#', '>', '<']);
    let (base, mods) = match mod_idx {
        Some(idx) => (
            cmd_with_mods.get(..idx).unwrap_or(""),
            cmd_with_mods.get(idx..).unwrap_or(""),
        ),
        None => (cmd_with_mods, ""),
    };
    if base.is_empty() || base.contains('/') || !rb_skills::is_known_command(base) {
        return None;
    }
    let lower_base = base.to_ascii_lowercase();
    let mut forwarded = if mods.is_empty() {
        lower_base
    } else if mods.starts_with('#') || is_valid_context_header(mods) {
        format!("{mods} {lower_base}")
    } else {
        // Keep malformed `>` / `<` modifiers in command-header position so `rb_core::dsl::parse`
        // reports a syntax error instead of treating `<bad>` / `>bad` as plain chat text.
        format!("/{lower_base}{mods}")
    };
    if !tail.is_empty() {
        forwarded.push(' ');
        forwarded.push_str(tail);
    }
    Some(forwarded)
}

/// Lowers `/x ...`, `/x/model ...`, `/x#tag ...`, and `/x<cmd>[#tag] ...` into engine DSL input.
pub fn lower_x_slash_command(cmd: &str, tail: &str) -> Option<String> {
    let after_x = cmd.strip_prefix(['x', 'X'])?;
    if after_x.is_empty() {
        return Some(tail.to_string());
    }
    if after_x.starts_with(['/', '#', '>', '<', '$', '\\']) {
        let mut forwarded = if after_x.starts_with(['>', '<']) && !is_valid_context_header(after_x)
        {
            format!("/{after_x}")
        } else {
            after_x.to_string()
        };
        if !tail.is_empty() {
            forwarded.push(' ');
            forwarded.push_str(tail);
        }
        return Some(forwarded);
    }
    rewrite_known_command_token(cmd, tail).or_else(|| rewrite_known_command_token(after_x, tail))
}

/// Extracts an optional leading `#en` / `#zh` / `#lang:...` header token from a card query,
/// returning `(resolved_locale, cleaned_query)`.
pub fn parse_card_query_locale(raw_query: &str, default_loc: Locale) -> (Locale, String) {
    let trimmed = raw_query.trim();
    if let Some(loc) = rb_core::dsl::peek_raw_header_locale(trimmed) {
        let rest = match trimmed.find(char::is_whitespace) {
            Some(idx) => trimmed.get(idx..).unwrap_or("").trim(),
            None => "",
        };
        return (loc, rest.to_string());
    }
    (default_loc, trimmed.to_string())
}

/// Parses `/7s[#<loc>] <query>` or `/card[#<loc>] <query>` into `(is_chs, locale, cleaned_query)`.
pub fn parse_card_slash_command(cmd: &str, tail: &str) -> Option<(bool, Locale, String)> {
    let (base, mods) = match cmd.find('#') {
        Some(idx) => (cmd.get(..idx).unwrap_or(""), cmd.get(idx..).unwrap_or("")),
        None => (cmd, ""),
    };
    let (is_chs, mut default_loc) = if base.eq_ignore_ascii_case("7s") {
        (true, Locale::Zh)
    } else if base.eq_ignore_ascii_case("card") {
        (false, Locale::En)
    } else {
        return None;
    };
    if !mods.is_empty()
        && let Some(loc) = rb_core::dsl::peek_raw_header_locale(mods)
    {
        default_loc = loc;
    }
    let (locale, query) = parse_card_query_locale(tail, default_loc);
    Some((is_chs, locale, query))
}

const MAX_TYPING_DURATION: Duration = Duration::from_mins(15);

rb_core::locale_text!(SAFE_ERR_TEXT => {
    internal: {
        zh: "❌ 服务内部错误，请稍后重试",
        en: "❌ Internal server error; please try again later",
    },
});

/// Renders a user-facing error message while redacting internal/diagnostic details to chat surfaces.
pub(crate) fn safe_user_error(err: &rb_core::DomainError, loc: Option<Locale>) -> Cow<'_, str> {
    if err.kind() == rb_core::ErrorKind::Internal {
        tracing::error!(error = %err, "internal error suppressed from chat reply");
        let l = loc.unwrap_or_else(|| err.locale());
        return Cow::Borrowed(SAFE_ERR_TEXT.get(l).internal);
    }
    if err.has_diagnostic() {
        tracing::warn!(error = %err, "diagnostic error redacted for chat reply");
    }
    match loc {
        Some(l) => err.render(l),
        None => err.user_message(),
    }
}

/// Cancels the background typing indicator task when dropped.
pub(crate) struct TypingHeartbeat {
    cancel: CancellationToken,
}

impl TypingHeartbeat {
    /// Spawns a background task invoking `tick` on `period` with delayed missed-tick handling,
    /// panic containment, span propagation, and a 15-minute ceiling so orphaned heartbeats self-terminate.
    pub(crate) fn spawn<F, Fut>(period: Duration, mut tick: F) -> Self
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        use tracing::Instrument as _;

        let cancel = CancellationToken::new();
        let child = cancel.clone();
        tokio::spawn(
            async move {
                let first_tick = tokio::time::Instant::now() + Duration::from_millis(400);
                let mut interval = tokio::time::interval_at(first_tick, period);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                let deadline = tokio::time::sleep(MAX_TYPING_DURATION);
                tokio::pin!(deadline);
                loop {
                    tokio::select! {
                        biased;
                        () = child.cancelled() => break,
                        () = &mut deadline => break,
                        _ = interval.tick() => {
                            if rb_infra::task::catch_unwind_logged("typing heartbeat tick", tick())
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
            }
            .in_current_span(),
        );
        Self { cancel }
    }
}

impl Drop for TypingHeartbeat {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Coordinates rate-limited streaming preview edits with duplicate suppression, saturation
/// short-circuiting, and failure backoff.
pub(crate) struct PreviewTracker {
    buf: String,
    buf_units: usize,
    started: Instant,
    last_edit: Option<Instant>,
    last_sent: String,
    consecutive_failures: u32,
    first_delay: Duration,
    first_chars: usize,
    edit_throttle: Duration,
    max_chars: usize,
    utf16: bool,
    dirty: bool,
    saturated_sent: bool,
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
            buf_units: 0,
            started: Instant::now(),
            last_edit: None,
            last_sent: String::new(),
            consecutive_failures: 0,
            first_delay,
            first_chars,
            edit_throttle,
            max_chars,
            utf16: false,
            dirty: false,
            saturated_sent: false,
        }
    }

    /// Configures this tracker to measure buffer budget in UTF-16 code units rather than Unicode scalars.
    pub(crate) const fn with_utf16(mut self, utf16: bool) -> Self {
        self.utf16 = utf16;
        self
    }

    /// Returns true once the preview buffer has hit `max_chars`.
    pub(crate) const fn is_saturated(&self) -> bool {
        self.buf_units >= self.max_chars
    }

    /// Returns the accumulated raw preview text buffer.
    pub(crate) fn raw_text(&self) -> &str {
        &self.buf
    }

    /// Appends a streamed text delta up to `max_chars` display units.
    pub(crate) fn push_delta(&mut self, delta: &str) {
        if delta.is_empty() || self.buf_units >= self.max_chars {
            return;
        }
        let rem = self.max_chars - self.buf_units;
        let slice = if self.utf16 {
            truncate_utf16(delta, rem)
        } else {
            truncate_chars(delta, rem)
        };
        if slice.is_empty() {
            // Next character alone exceeds remaining 1-unit UTF-16 slot -> mark buffer saturated.
            self.buf_units = self.max_chars;
            self.dirty = true;
            return;
        }
        self.buf.push_str(slice);
        self.buf_units += measure_units(slice, self.utf16);
        self.dirty = true;
    }

    /// Returns true when timing, buffer length, and failure backoff allow sending a preview update.
    pub(crate) fn ready_to_flush(&self) -> bool {
        if self.saturated_sent || !self.dirty || self.buf.trim().is_empty() {
            return false;
        }
        if let Some(last) = self.last_edit {
            return last.elapsed() >= self.effective_throttle();
        }
        self.started.elapsed() >= self.first_delay || self.buf_units >= self.first_chars
    }

    /// Returns how long until buffered dirty text becomes eligible to flush.
    pub(crate) fn next_flush_delay(&self) -> Option<Duration> {
        if self.saturated_sent || !self.dirty || self.buf.trim().is_empty() {
            return None;
        }
        if let Some(last) = self.last_edit {
            return Some(self.effective_throttle().saturating_sub(last.elapsed()));
        }
        if self.buf_units >= self.first_chars {
            return Some(Duration::ZERO);
        }
        Some(self.first_delay.saturating_sub(self.started.elapsed()))
    }

    /// Returns a preview candidate truncated to `max_chars` if it changed since the last send.
    pub(crate) fn next_preview_text<F>(&self, format_fn: F) -> Option<String>
    where
        F: FnOnce(&str, bool) -> String,
    {
        let formatted = format_fn(&self.buf, self.is_saturated());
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
        self.dirty = false;
        if self.buf_units >= self.max_chars {
            self.saturated_sent = true;
        }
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

/// Semantic button style mapped natively to Telegram Bot API 9.4 and Discord Button styles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UiButtonStyle {
    Default,
    Primary,
    Success,
    Danger,
}

/// Infers semantic button styling purely from a closed callback payload prefix.
pub(crate) fn infer_button_style(callback_data: &str) -> UiButtonStyle {
    if callback_data.starts_with("hri:") || callback_data.starts_with("hr:") {
        UiButtonStyle::Danger
    } else if callback_data.starts_with("t:d:") || callback_data.starts_with("tg:d:") {
        UiButtonStyle::Success
    } else if callback_data.starts_with("log:")
        || callback_data.starts_with("c:")
        || callback_data.starts_with("card:")
        || callback_data == "v:status"
        || (callback_data.starts_with("v:") && callback_data.ends_with(":status"))
    {
        UiButtonStyle::Primary
    } else {
        UiButtonStyle::Default
    }
}

/// Packs button items into fixed-width rows for platform inline keyboards/action rows.
pub(crate) fn pack_button_rows<T>(items: Vec<T>, max_per_row: usize) -> Vec<Vec<T>> {
    rb_core::ui::pack_button_rows(items, max_per_row)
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

/// Platform cap for inline callback payloads (`Telegram` caps UTF-8 bytes; `Discord` caps UTF chars).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallbackLimit {
    Bytes(usize),
    Chars(usize),
}

impl CallbackLimit {
    fn fits(self, s: &str) -> bool {
        match self {
            Self::Bytes(max) => s.len() <= max,
            Self::Chars(max) => s.chars().count() <= max,
        }
    }
}

/// Builds up to 3 rows of 2 card suggestion buttons respecting platform `callback_data`/`custom_id` caps.
pub(crate) fn build_card_suggestion_rows(
    names: &[String],
    is_chs: bool,
    limit: CallbackLimit,
) -> Vec<Vec<ActionButton>> {
    let prefix = if is_chs { "c:zh:" } else { "c:en:" };
    let items: Vec<ActionButton> = names
        .iter()
        .filter_map(|name| {
            let data = format!("{prefix}{name}");
            limit.fits(&data).then(|| ActionButton {
                label: name.clone(),
                data,
            })
        })
        .take(6)
        .collect();
    pack_button_rows(items, 2)
}

/// Spawns a future on `tasks` inside a `tracing` span with logged panic containment.
pub(crate) fn spawn_guarded<F>(
    tasks: &tokio_util::task::TaskTracker,
    span: tracing::Span,
    label: &'static str,
    fut: F,
) where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    use tracing::Instrument as _;
    tasks.spawn(
        async move {
            let _ = rb_infra::task::catch_unwind_logged(label, fut).await;
        }
        .instrument(span),
    );
}

/// Exponential jittered backoff shared by Telegram long polling and Discord Gateway reconnects.
pub(crate) struct Backoff {
    initial: Duration,
    max: Duration,
    current: Duration,
}

impl Backoff {
    pub(crate) const fn new(initial: Duration, max: Duration) -> Self {
        Self {
            initial,
            max,
            current: initial,
        }
    }

    pub(crate) const fn reset(&mut self) {
        self.current = self.initial;
    }

    pub(crate) fn next_jittered(&mut self) -> Duration {
        let wait = rb_core::media::jitter_duration(self.current / 2, self.current);
        self.current = (self.current.saturating_mul(2)).min(self.max);
        wait
    }
}

/// Shared surface sink driven by [`drive_turn_stream`].
pub(crate) trait PreviewSink {
    fn start_typing(&self) -> Option<TypingHeartbeat> {
        None
    }
    fn format_preview(&self, raw: &str, saturated: bool) -> String;
    async fn send_or_edit_preview(&mut self, preview: &str) -> bool;
    async fn deliver_detached(&mut self, memo_url: &str);
    async fn deliver_final(&mut self, reply: rb_core::Reply);
    async fn deliver_error(&mut self, msg: &str);
    async fn deliver_stopped(&mut self, _partial: &str, _saturated: bool) {}
    async fn cleanup_empty(&mut self);
}

async fn flush_preview_if_ready<S: PreviewSink>(tracker: &mut PreviewTracker, sink: &mut S) {
    if tracker.ready_to_flush()
        && let Some(preview) =
            tracker.next_preview_text(|raw, saturated| sink.format_preview(raw, saturated))
    {
        if sink.send_or_edit_preview(&preview).await {
            tracker.record_success(preview);
        } else {
            tracker.record_failure();
        }
    }
}

/// Drives a [`rb_engine::TurnStream`] uniformly across Telegram and Discord.
/// [`TypingHeartbeat`] delays its first tick so fast skill replies never emit typing events.
pub(crate) async fn drive_turn_stream<S: PreviewSink>(
    stream: rb_engine::TurnStream,
    tracker: PreviewTracker,
    sink: &mut S,
) {
    drive_turn_stream_cancellable(stream, tracker, sink, None).await;
}

/// Drives a [`rb_engine::TurnStream`] with optional user stop-generation cancellation.
pub(crate) async fn drive_turn_stream_cancellable<S: PreviewSink>(
    mut stream: rb_engine::TurnStream,
    mut tracker: PreviewTracker,
    sink: &mut S,
    stop_cancel: Option<tokio_util::sync::CancellationToken>,
) {
    use futures_util::StreamExt as _;
    use rb_core::TurnEvent;

    let mut typing = sink.start_typing();
    loop {
        let flush_delay = tracker.next_flush_delay();
        let flush_fut = async {
            match flush_delay {
                Some(d) => tokio::time::sleep(d).await,
                None => std::future::pending::<()>().await,
            }
        };
        let stop_fut = async {
            match stop_cancel.as_ref() {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            () = stop_fut => {
                drop(typing.take());
                drop(stream);
                sink.deliver_stopped(tracker.raw_text(), tracker.is_saturated()).await;
                return;
            }
            item = stream.next() => {
                let Some(item) = item else { break; };
                match item {
                    Ok(TurnEvent::Delta(chunk)) => {
                        tracker.push_delta(&chunk);
                        flush_preview_if_ready(&mut tracker, sink).await;
                    }
                    Ok(TurnEvent::ImageUploaded(_)) => {}
                    Ok(TurnEvent::Detached { memo_url }) => {
                        drop(typing.take());
                        sink.deliver_detached(&memo_url).await;
                        return;
                    }
                    Ok(TurnEvent::Done(reply)) => {
                        drop(typing.take());
                        sink.deliver_final(*reply).await;
                        return;
                    }
                    Err(err) => {
                        drop(typing.take());
                        let msg = safe_user_error(&err, None);
                        sink.deliver_error(msg.as_ref()).await;
                        return;
                    }
                }
            }
            () = flush_fut => {
                flush_preview_if_ready(&mut tracker, sink).await;
            }
        }
    }
    drop(typing.take());
    sink.cleanup_empty().await;
}

/// Shared result of rendering a `/7s` or `/card` lookup.
pub(crate) enum CardOutcome {
    Image(bytes::Bytes),
    Suggestions {
        prompt: String,
        rows: Vec<Vec<ActionButton>>,
    },
}

/// Renders a TCG card image or builds localized suggestion buttons respecting `limit`.
pub(crate) async fn render_card_or_suggestions(
    engine: &rb_engine::Engine,
    qq: &str,
    is_chs: bool,
    query: &str,
    loc: Locale,
    limit: CallbackLimit,
    choose_tpl: &str,
) -> rb_core::Result<CardOutcome> {
    engine.check_rate_limit(qq, loc)?;
    if query.trim().is_empty() {
        let cmd = if is_chs { "/7s" } else { "/card" };
        return Err(rb_core::DomainError::bad_input(rb_core::ui::usage(
            loc,
            &format!("{cmd} <card>"),
            &format!("{cmd} Klee"),
            &[],
        )));
    }
    let output = engine
        .runtime()
        .cards
        .render_card(query, is_chs)
        .await
        .map_err(|e| e.with_locale(loc))?;
    engine.runtime().telemetry.record_skill("card_slash");
    Ok(match output {
        rb_infra::CardRenderOutput::Image(bytes) => CardOutcome::Image(bytes),
        rb_infra::CardRenderOutput::Suggestions(names) => {
            let rows = build_card_suggestion_rows(&names, is_chs, limit);
            let mut prompt = rb_core::i18n::render(choose_tpl, &[("query", query)]);
            if rows.is_empty() {
                prompt.push('\n');
                prompt.push_str(&names.join(", "));
            }
            CardOutcome::Suggestions { prompt, rows }
        }
    })
}

/// Executes a decoded [`rb_skills::CallbackAction`] uniformly for Telegram and Discord.
/// Returns `None` when the action is intentionally a no-op.
pub(crate) async fn execute_callback_action(
    engine: &rb_engine::Engine,
    action: rb_skills::CallbackAction,
    qq: String,
    user_name: String,
    group: String,
    surface: rb_core::Surface,
) -> Option<rb_core::Result<rb_core::Reply>> {
    let loc = engine.effective_locale(&qq, &group, "", surface).await;
    match action {
        rb_skills::CallbackAction::TodoComplete {
            group_mode,
            id,
            owner,
        } => {
            if let Err(err) = engine.check_rate_limit(&qq, loc) {
                return Some(Err(err));
            }
            Some(
                rb_skills::complete_todo_callback(
                    std::sync::Arc::clone(engine.runtime()),
                    qq,
                    group,
                    group_mode,
                    id,
                    owner,
                    surface,
                )
                .await,
            )
        }
        other => match other.into_verified_command(&qq, loc) {
            Ok(Some(cmd_text)) => Some(
                engine
                    .execute(rb_core::Request {
                        qq,
                        user_name,
                        group,
                        surface,
                        msg: cmd_text,
                        ..Default::default()
                    })
                    .await,
            ),
            Ok(None) => None,
            Err(err) => Some(Err(err)),
        },
    }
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
        let rows = build_card_suggestion_rows(&names, false, CallbackLimit::Bytes(64));
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].len(), 2);
        assert_eq!(rows[0][0].data, "c:en:Card_0");

        let cjk = vec!["甲".repeat(30)]; // 5 + 30*3 = 95 bytes (>64), 35 chars (<=100)
        assert_eq!(
            build_card_suggestion_rows(&cjk, false, CallbackLimit::Bytes(64)).len(),
            0
        );
        assert_eq!(
            build_card_suggestion_rows(&cjk, false, CallbackLimit::Chars(100)).len(),
            1
        );
    }

    #[test]
    fn preview_tracker_short_circuits_after_utf16_saturation() {
        let mut tracker =
            PreviewTracker::new(Duration::ZERO, 2, Duration::ZERO, 4).with_utf16(true);
        tracker.push_delta("🤖🤖");
        assert!(tracker.ready_to_flush());
        let Some(first) = tracker.next_preview_text(|raw, _sat| format!("{raw}▌")) else {
            panic!("expected initial preview text");
        };
        assert_eq!(first, "🤖🤖▌");
        tracker.record_success(first);

        tracker.push_delta("extra text that should not grow buffer");
        assert!(!tracker.ready_to_flush());
        assert_eq!(tracker.buf, "🤖🤖");
    }

    #[test]
    fn rewrite_known_command_and_card_locale_helpers_work() {
        assert_eq!(
            rewrite_known_command_token("help#en", ""),
            Some("#en help".to_string())
        );
        assert_eq!(
            rewrite_known_command_token("models#gemini", ""),
            Some("#gemini models".to_string())
        );
        assert_eq!(
            rewrite_known_command_token("m#now", "https://example.com"),
            Some("#now m https://example.com".to_string())
        );
        assert_eq!(
            rewrite_known_command_token("TODO<5>", "list"),
            Some("<5> todo list".to_string())
        );
        assert_eq!(rewrite_known_command_token("unknown#en", "x"), None);

        assert_eq!(
            parse_card_slash_command("7s", "#en 可莉"),
            Some((true, Locale::En, "可莉".to_string()))
        );
        assert_eq!(
            parse_card_slash_command("7s#en", "可莉"),
            Some((true, Locale::En, "可莉".to_string()))
        );
        assert_eq!(
            parse_card_slash_command("7S#en", "可莉"),
            Some((true, Locale::En, "可莉".to_string()))
        );
        assert_eq!(
            parse_card_slash_command("card#zh", "Klee"),
            Some((false, Locale::Zh, "Klee".to_string()))
        );
        assert_eq!(
            parse_card_slash_command("7s", "可莉"),
            Some((true, Locale::Zh, "可莉".to_string()))
        );
    }

    #[test]
    fn commonmark_fences_handle_arbitrary_info_strings_and_four_backticks() {
        assert_eq!(parse_fence_open("```c#"), Some((3, "c#")));
        assert_eq!(parse_fence_open("```rust,no_run"), Some((3, "rust,no_run")));
        assert_eq!(
            parse_fence_open(r#"```python title="a.py""#),
            Some((3, "python"))
        );
        assert_eq!(parse_fence_open("````markdown"), Some((4, "markdown")));
        assert_eq!(parse_fence_open("```inline `code`"), None);
        assert!(!is_fence_close("```", 4));
        assert!(is_fence_close("````  ", 4));

        let nested = "````markdown\n```rust\nlet x = 1;\n```\nstill inside outer fence\n````";
        let chunks = split_fenced_chunks(nested, 46);
        assert!(chunks.len() >= 2);
        assert!(chunks[0].ends_with("\n````"));
        assert!(chunks[1].starts_with("````markdown\n"));
        assert!(!chunks[0].ends_with("\n```"));

        let boundary_five = "hello!!\n`````rust\nx\n`````";
        let split_five = split_fenced_chunks(boundary_five, 22);
        assert_eq!(split_five, vec!["hello!!", "`````rust\nx\n`````"]);
        assert!(split_five.iter().all(|c| c.chars().count() <= 22));

        assert_eq!(
            rewrite_known_command_token("m#url:https://example.com", ""),
            Some("#url:https://example.com m".to_string())
        );
        assert_eq!(rewrite_known_command_token("g/flash#en", "hi"), None);

        let Some(bad_ctx) = rewrite_known_command_token("TODO<abc>", "list") else {
            panic!("expected rewritten TODO<abc>");
        };
        assert_eq!(bad_ctx, "/todo<abc> list");
        assert!(
            rb_core::dsl::parse(rb_core::Request {
                msg: bad_ctx,
                ..Default::default()
            })
            .is_err()
        );

        let Some(bad_gt) = rewrite_known_command_token("help>foo", "") else {
            panic!("expected rewritten help>foo");
        };
        assert_eq!(bad_gt, "/help>foo");
        assert!(
            rb_core::dsl::parse(rb_core::Request {
                msg: bad_gt,
                ..Default::default()
            })
            .is_err()
        );

        let Some(overflow_ctx) = rewrite_known_command_token("TODO<99999999999999999999>", "list")
        else {
            panic!("expected rewritten TODO<u64_overflow>");
        };
        assert_eq!(overflow_ctx, "/todo<99999999999999999999> list");
        assert!(
            rb_core::dsl::parse(rb_core::Request {
                msg: overflow_ctx,
                ..Default::default()
            })
            .is_err()
        );

        for (bad_cmd, expected) in [
            ("x<abc>", "/<abc>"),
            ("x>foo", "/>foo"),
            ("x>>", "/>>"),
            ("x<5>#en", "/<5>#en"),
        ] {
            let Some(lowered) = lower_x_slash_command(bad_cmd, "hi") else {
                panic!("expected lowered {bad_cmd}");
            };
            assert_eq!(lowered, format!("{expected} hi"));
            assert!(
                rb_core::dsl::parse(rb_core::Request {
                    msg: lowered,
                    ..Default::default()
                })
                .is_err(),
                "expected dsl::parse error for {bad_cmd}"
            );
        }

        assert_eq!(lower_x_slash_command("x>", "hi"), Some("> hi".to_string()));
        assert_eq!(
            lower_x_slash_command("x<5>", "hi"),
            Some("<5> hi".to_string())
        );
        for valid in ["> hi", "<5> hi"] {
            assert!(
                rb_core::dsl::parse(rb_core::Request {
                    msg: valid.to_string(),
                    ..Default::default()
                })
                .is_ok(),
                "expected valid dsl::parse for {valid}"
            );
        }

        let long_json = format!("```json\n{}\n```", "x".repeat(3500));
        let tg_json_chunks = split_fenced_chunks_utf16(&long_json, 3500);
        assert_eq!(tg_json_chunks.len(), 2);
        for chunk in &tg_json_chunks {
            assert_ne!(chunk, "```json\n```");
            assert!(chunk.starts_with("```json\n"));
            assert!(chunk.ends_with("\n```"));
            assert!(rb_core::media::utf16_len(chunk) <= 3500);
        }

        let dc_json = format!("```json\n{}\n```", "x".repeat(2000));
        let dc_json_chunks = split_fenced_chunks(&dc_json, 1900);
        assert_eq!(dc_json_chunks.len(), 2);
        for chunk in &dc_json_chunks {
            assert_ne!(chunk, "```json\n```");
            assert!(chunk.chars().count() <= 1900);
        }

        let intro_json = format!("Intro\n```json\n{}\n```", "x".repeat(3500));
        let intro_chunks = split_fenced_chunks_utf16(&intro_json, 3500);
        assert!(intro_chunks.len() >= 2);
        assert_eq!(intro_chunks[0], "Intro");
        assert!(intro_chunks[1].starts_with("```json\n"));
        assert_ne!(intro_chunks[1], "```json\n```");

        let isolated_close = format!(
            "```rust\n{}{}\n   ```",
            format!("{}\n", "a".repeat(99)).repeat(34),
            "a".repeat(87)
        );
        let iso_chunks = split_fenced_chunks_utf16(&isolated_close, 3500);
        assert_eq!(iso_chunks.len(), 1);
        assert!(rb_core::media::utf16_len(&iso_chunks[0]) <= 3500);

        let isolated_with_tail = format!("{isolated_close}\nNext paragraph");
        let tail_chunks = split_fenced_chunks_utf16(&isolated_with_tail, 3500);
        assert_eq!(tail_chunks.len(), 2);
        assert_eq!(tail_chunks[1], "Next paragraph");

        let four_backtick = format!("````json\n{}\n````", "x".repeat(3500));
        let four_chunks = split_fenced_chunks_utf16(&four_backtick, 3500);
        assert_eq!(four_chunks.len(), 2);
        for chunk in &four_chunks {
            assert_ne!(chunk, "````json\n````");
            assert!(chunk.starts_with("````json\n"));
            assert!(chunk.ends_with("\n````"));
            assert!(rb_core::media::utf16_len(chunk) <= 3500);
        }

        let leading_ws = format!("{}hello", " ".repeat(2000));
        let ws_chunks = split_fenced_chunks(&leading_ws, 1900);
        assert_eq!(ws_chunks.len(), 1);
        assert_ne!(ws_chunks[0].trim(), "");
        assert!(ws_chunks[0].contains("hello"));

        let mid_ws = format!("Intro\n{}Outro", " \n".repeat(2500));
        let mid_chunks = split_fenced_chunks(&mid_ws, 1900);
        assert_eq!(mid_chunks.len(), 2);
        for chunk in &mid_chunks {
            assert_ne!(chunk.trim(), "");
        }
        assert!(mid_chunks[0].starts_with("Intro"));
        assert!(mid_chunks[1].contains("Outro"));

        let fenced_ws = format!("```rust\nlet a = 1;\n{}let b = 2;\n```", " \n".repeat(1500));
        let fenced_chunks = split_fenced_chunks(&fenced_ws, 1900);
        assert_eq!(fenced_chunks.len(), 2);
        for chunk in &fenced_chunks {
            assert!(chunk.starts_with("```rust\n"));
            assert!(chunk.ends_with("```"));
        }
        assert!(fenced_chunks[0].contains("let a = 1;"));
        assert!(fenced_chunks[1].contains("let b = 2;"));
    }
}
