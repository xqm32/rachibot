//! Shared GFM pipe-table parser and CJK/East-Asian display-width calculator.

use std::fmt::Write as _;

/// Parsed GitHub Flavored Markdown pipe table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipeTable {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

/// Terminal/chat column width of a single Unicode scalar (combining = 0, wide/CJK/emoji = 2, else 1).
#[must_use]
pub const fn char_display_width(c: char) -> usize {
    let cp = c as u32;
    if matches!(
        cp,
        0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F | 0x200B..=0x200F | 0xE0100..=0xE01EF
    ) {
        return 0;
    }
    if matches!(
        cp,
        0x1100..=0x115F | 0x231A..=0x231B | 0x23E9..=0x23F3 | 0x25FD..=0x25FE
            | 0x2614..=0x2615 | 0x2648..=0x2653 | 0x267F | 0x2693 | 0x26A1
            | 0x26AA..=0x26AB | 0x26BD..=0x26BE | 0x26C4..=0x26C5 | 0x26CE | 0x26D4
            | 0x26EA | 0x26F2..=0x26F3 | 0x26F5 | 0x26FA | 0x26FD | 0x2705 | 0x270A..=0x270B
            | 0x2728 | 0x274C | 0x274E | 0x2753..=0x2755 | 0x2757 | 0x2795..=0x2797 | 0x27B0
            | 0x27BF | 0x2B1B..=0x2B1C | 0x2B50 | 0x2B55 | 0x2E80..=0x303E
            | 0x3041..=0x33BF | 0x3400..=0x4DBF | 0x4E00..=0xA4CF | 0xA960..=0xA97C
            | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE10..=0xFE19 | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60 | 0xFFE0..=0xFFE6 | 0x1F000..=0x1FAFF | 0x20000..=0x3FFFD
    ) {
        return 2;
    }
    1
}

/// Computes the visual display width of `s` across ASCII, CJK, combining marks, and emoji.
#[must_use]
pub fn display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

fn split_table_cells(line: &str) -> Option<Vec<String>> {
    let trimmed = line.trim();
    if !trimmed.contains('|') {
        return None;
    }
    let after_open = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = if let Some(before_close) = after_open.strip_suffix('|') {
        let backslashes = before_close
            .bytes()
            .rev()
            .take_while(|&b| b == b'\\')
            .count();
        if backslashes % 2 == 1 {
            after_open
        } else {
            before_close
        }
    } else {
        after_open
    };
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                if next != '|' {
                    cur.push('\\');
                }
                cur.push(next);
            } else {
                cur.push('\\');
            }
        } else if c == '|' {
            cells.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    cells.push(cur.trim().to_string());
    (!cells.is_empty()).then_some(cells)
}

fn is_separator_row(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells.iter().all(|cell| {
            let after_open = cell.strip_prefix(':').unwrap_or(cell);
            let core = after_open.strip_suffix(':').unwrap_or(after_open);
            !core.is_empty() && core.bytes().all(|b| b == b'-')
        })
}

/// Attempts to parse a GFM pipe table starting at `lines[0]`, returning `(table, lines_consumed)`.
pub fn parse_pipe_table(lines: &[&str]) -> Option<(PipeTable, usize)> {
    if lines.len() < 2 {
        return None;
    }
    let headers = split_table_cells(lines[0])?;
    let sep = split_table_cells(lines[1])?;
    if headers.len() != sep.len() || !is_separator_row(&sep) {
        return None;
    }
    let cols = headers.len();
    let mut rows = Vec::new();
    let mut consumed = 2usize;
    while let Some(line) = lines.get(consumed) {
        let t = line.trim();
        if t.is_empty() || !t.contains('|') {
            break;
        }
        let Some(mut cells) = split_table_cells(t) else {
            break;
        };
        cells.resize(cols, String::new());
        rows.push(cells);
        consumed += 1;
    }
    Some((PipeTable { headers, rows }, consumed))
}

/// Renders `table` as space-padded fixed-width columns if its total width fits in `max_width`.
pub fn render_table_aligned(table: &PipeTable, max_width: usize) -> Option<String> {
    let cols = table.headers.len();
    let mut widths: Vec<usize> = table
        .headers
        .iter()
        .map(|h| display_width(h).max(1))
        .collect();
    for row in &table.rows {
        for (idx, cell) in row.iter().enumerate() {
            if let Some(w) = widths.get_mut(idx) {
                *w = (*w).max(display_width(cell));
            }
        }
    }
    let total_width = widths.iter().sum::<usize>() + cols.saturating_sub(1) * 3;
    if total_width > max_width {
        return None;
    }
    let mut out = String::new();
    write_padded_row(&mut out, &table.headers, &widths);
    out.push('\n');
    for (idx, &w) in widths.iter().enumerate() {
        if idx > 0 {
            out.push_str("─┼─");
        }
        for _ in 0..w {
            out.push('─');
        }
    }
    for row in &table.rows {
        out.push('\n');
        write_padded_row(&mut out, row, &widths);
    }
    Some(out)
}

fn write_padded_row(out: &mut String, cells: &[String], widths: &[usize]) {
    for (idx, cell) in cells.iter().enumerate() {
        if idx > 0 {
            out.push_str(" │ ");
        }
        out.push_str(cell);
        let pad = widths
            .get(idx)
            .copied()
            .unwrap_or(0)
            .saturating_sub(display_width(cell));
        for _ in 0..pad {
            out.push(' ');
        }
    }
}

/// Renders a wide `table` as vertical key-value cards (`• Header: Value`).
pub fn render_table_cards(table: &PipeTable) -> String {
    if table.rows.is_empty() {
        let non_empty: Vec<&str> = table
            .headers
            .iter()
            .map(|h| h.trim())
            .filter(|h| !h.is_empty())
            .collect();
        if non_empty.is_empty() {
            return String::new();
        }
        return format!("• {}", non_empty.join(" │ "));
    }
    let mut out = String::new();
    for (r_idx, row) in table.rows.iter().enumerate() {
        if r_idx > 0 {
            out.push_str("\n\n");
        }
        let mut first = true;
        for (c_idx, val) in row.iter().enumerate() {
            let v = val.trim();
            if v.is_empty() {
                continue;
            }
            if !first {
                out.push('\n');
            }
            first = false;
            let hdr = table.headers.get(c_idx).map_or("", String::as_str).trim();
            if hdr.is_empty() {
                let _ = write!(out, "• {v}");
            } else {
                let _ = write!(out, "• {hdr}: {v}");
            }
        }
    }
    out
}

/// Renders `table` aligned when narrow enough for `max_width`, otherwise falls back to vertical cards.
pub fn render_table_compact(table: &PipeTable, max_width: usize) -> String {
    render_table_aligned(table, max_width).unwrap_or_else(|| render_table_cards(table))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_widths_and_narrow_vs_wide_table_rendering() {
        assert_eq!(display_width("abc"), 3);
        assert_eq!(display_width("你好"), 4);
        assert_eq!(display_width("a中b"), 4);
        assert_eq!(display_width("e\u{0301}"), 1);

        let lines = [
            "| 名称 | 状态 |",
            "| --- | --- |",
            "| API | ok |",
            "| 服务 | 正常 |",
        ];
        let (tbl, used) = parse_pipe_table(&lines).unwrap();
        assert_eq!(used, 4);
        let aligned = render_table_aligned(&tbl, 40).unwrap();
        assert!(aligned.contains("名称 │ 状态"));
        assert!(aligned.contains("API  │ ok"));
        assert!(aligned.contains("─┼─"));

        assert!(render_table_aligned(&tbl, 5).is_none());
        let cards = render_table_cards(&tbl);
        assert!(cards.contains("• 名称: API\n• 状态: ok"));
        assert!(cards.contains("• 名称: 服务\n• 状态: 正常"));

        // Escaped trailing pipe is preserved as cell content rather than stripped as delimiter.
        let esc = split_table_cells(r"| a | b\|").unwrap();
        assert_eq!(esc, vec!["a", "b|"]);
        // Zero-row wide table still renders its headers.
        let hdr_only = PipeTable {
            headers: vec!["Col A".to_string(), "Col B".to_string()],
            rows: Vec::new(),
        };
        assert_eq!(render_table_cards(&hdr_only), "• Col A │ Col B");
    }
}
