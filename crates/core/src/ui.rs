//! Proportional-font-safe, multi-surface (QQ, Telegram, Discord) presentation primitives.

use std::fmt::Write as _;

use crate::i18n::{Locale, LocaleTable};

struct UiText {
    usage_prefix: &'static str,
    example_prefix: &'static str,
    use_cjk_units: bool,
}

static TEXT: LocaleTable<UiText> = LocaleTable {
    zh: &UiText {
        usage_prefix: "💡 用法：",
        example_prefix: "\n示例：",
        use_cjk_units: true,
    },
    en: &UiText {
        usage_prefix: "💡 Usage: ",
        example_prefix: "\nExample: ",
        use_cjk_units: false,
    },
};

/// Light box-drawing rule that renders cleanly across QQ, Telegram, and Discord.
pub const DIVIDER: &str = "────────";

/// Renders an equal-cell proportional-font progress bar clamped to `[0, 1]`.
pub fn bar(ratio: f64, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let clamped = if ratio.is_nan() || ratio < 0.0 {
        0.0
    } else if ratio > 1.0 {
        1.0
    } else {
        ratio
    };
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let filled = ((clamped * width as f64).round() as usize).min(width);
    let mut out = String::with_capacity(width * 3);
    for _ in 0..filled {
        out.push('▰');
    }
    for _ in filled..width {
        out.push('▱');
    }
    out
}

/// Formats counts using locale-natural units (`万`/`亿` vs `k`/`m`).
pub fn compact_count(loc: Locale, n: i64) -> String {
    #[allow(clippy::cast_precision_loss)]
    if TEXT.get(loc).use_cjk_units {
        if n >= 100_000_000 {
            return format!("{:.1}亿", n as f64 / 100_000_000.0);
        }
        if n >= 10_000 {
            return format!("{:.1}万", n as f64 / 10_000.0);
        }
        return n.to_string();
    }
    compact_metric(n)
}

/// Formats developer metrics (GitHub stars/forks) uniformly as `k`/`m`.
pub fn compact_metric(n: i64) -> String {
    #[allow(clippy::cast_precision_loss)]
    if n >= 1_000_000 {
        format!("{:.1}m", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Renders an authoritative plain-text command usage guide localized to `loc`.
pub fn usage(loc: Locale, syntax: &str, example: &str, notes: &[&str]) -> String {
    let txt = TEXT.get(loc);
    let mut out = String::with_capacity(syntax.len() + example.len() + 32);
    out.push_str(txt.usage_prefix);
    out.push_str(syntax);
    for note in notes {
        if !note.is_empty() {
            out.push('\n');
            out.push_str(note);
        }
    }
    if !example.is_empty() {
        let _ = write!(out, "{}{}", txt.example_prefix, example);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_primitives() {
        assert_eq!(bar(0.5, 4), "▰▰▱▱");
        assert_eq!(compact_count(Locale::Zh, 15_000), "1.5万");
        assert_eq!(compact_count(Locale::En, 15_000), "15.0k");
        assert_eq!(
            usage(Locale::Zh, "/x ping", "/x ping", &[]),
            "💡 用法：/x ping\n示例：/x ping"
        );
        assert_eq!(
            usage(Locale::En, "/x ping", "/x ping", &[]),
            "💡 Usage: /x ping\nExample: /x ping"
        );
    }
}
