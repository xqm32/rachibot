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

/// Zero-allocation proportional-font progress bar clamped to `[0, 1]`.
#[derive(Debug, Clone, Copy)]
pub struct Bar {
    filled: usize,
    width: usize,
}

impl Bar {
    /// Constructs a [`Bar`] with ratio clamped to `[0, 1]`.
    pub fn new(ratio: f64, width: usize) -> Self {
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
            clippy::cast_precision_loss,
            reason = "progress bar ratio is clamped to 0.0..=1.0 before scaling to bar width"
        )]
        let filled = ((clamped * width as f64).round() as usize).min(width);
        Self { filled, width }
    }
}

impl std::fmt::Display for Bar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for _ in 0..self.filled {
            f.write_str("▰")?;
        }
        for _ in self.filled..self.width {
            f.write_str("▱")?;
        }
        Ok(())
    }
}

/// Renders an equal-cell proportional-font progress bar clamped to `[0, 1]`.
pub fn bar(ratio: f64, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let b = Bar::new(ratio, width);
    let mut out = String::with_capacity(width * 3);
    let _ = write!(out, "{b}");
    out
}

/// Formats counts using locale-natural units (`万`/`亿` vs `k`/`m`), supporting negative values.
pub fn compact_count(loc: Locale, n: i64) -> String {
    let abs = n.unsigned_abs();
    let sign = if n < 0 { "-" } else { "" };
    #[allow(
        clippy::cast_precision_loss,
        reason = "display formatting rounds large counts to one decimal"
    )]
    if TEXT.get(loc).use_cjk_units {
        if abs >= 99_995_000 {
            return format!("{sign}{:.1}亿", abs as f64 / 100_000_000.0);
        }
        if abs >= 10_000 {
            return format!("{sign}{:.1}万", abs as f64 / 10_000.0);
        }
        return n.to_string();
    }
    compact_metric(n)
}

/// Formats developer metrics (GitHub stars/forks) uniformly as `k`/`m`, supporting negative values.
pub fn compact_metric(n: i64) -> String {
    let abs = n.unsigned_abs();
    let sign = if n < 0 { "-" } else { "" };
    #[allow(
        clippy::cast_precision_loss,
        reason = "display formatting rounds large counts to one decimal"
    )]
    if abs >= 999_950 {
        format!("{sign}{:.1}m", abs as f64 / 1_000_000.0)
    } else if abs >= 1_000 {
        format!("{sign}{:.1}k", abs as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Packs flat items into rows of at most `max_per_row` elements (clamped to `>= 1`).
pub fn pack_button_rows<T>(items: Vec<T>, max_per_row: usize) -> Vec<Vec<T>> {
    let per_row = max_per_row.max(1);
    let total = items.len();
    let mut rows = Vec::with_capacity(total.div_ceil(per_row));
    let mut row = Vec::with_capacity(per_row.min(total));
    let mut remaining = total;
    for item in items {
        row.push(item);
        remaining -= 1;
        if row.len() == per_row {
            rows.push(std::mem::replace(
                &mut row,
                Vec::with_capacity(per_row.min(remaining)),
            ));
        }
    }
    if !row.is_empty() {
        rows.push(row);
    }
    rows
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
        assert_eq!(format!("{}", Bar::new(0.25, 4)), "▰▱▱▱");
        assert_eq!(compact_count(Locale::Zh, 15_000), "1.5万");
        assert_eq!(compact_count(Locale::Zh, -15_000), "-1.5万");
        assert_eq!(compact_count(Locale::Zh, 99_995_000), "1.0亿");
        assert_eq!(compact_count(Locale::En, 15_000), "15.0k");
        assert_eq!(compact_metric(999_950), "1.0m");
        assert_eq!(compact_metric(-2_500), "-2.5k");
        assert_eq!(
            pack_button_rows(vec![1, 2, 3, 4, 5], 2),
            vec![vec![1, 2], vec![3, 4], vec![5]]
        );
        assert_eq!(pack_button_rows(vec![1, 2], usize::MAX), vec![vec![1, 2]]);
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
