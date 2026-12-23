//! Workspace architecture invariants that Cargo's crate DAG cannot express alone.

#![allow(
    clippy::unwrap_used,
    reason = "integration architecture test suite uses unwrap for concise assertions"
)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn collect_rs_files(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_file() {
        if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            out.push(path.to_path_buf());
        }
        return;
    }
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            collect_rs_files(&entry.path(), out);
        }
    }
}

/// Scans a normal string literal starting at `bytes[i] == b'"'`, returning index after closing `"`.
fn scan_normal_string(bytes: &[u8], mut i: usize) -> usize {
    i += 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i = (i + 2).min(bytes.len()),
            b'"' => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// Scans a raw string literal starting at the `r` (or after `b`/`c`), returning `Some(end)` if valid.
fn scan_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'r') {
        return None;
    }
    let mut i = start + 1;
    let mut hashes = 0usize;
    while bytes.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut matched = 0usize;
            while matched < hashes && bytes.get(i + 1 + matched) == Some(&b'#') {
                matched += 1;
            }
            if matched == hashes {
                return Some(i + 1 + hashes);
            }
        }
        i += 1;
    }
    Some(bytes.len())
}

/// Returns `true` if byte `b` can be part of a Rust identifier.
const fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Scans a string/raw-string literal starting at `i` (handling `b`, `c`, `r`, `br`, `cr` prefixes).
fn try_scan_string_at(bytes: &[u8], i: usize) -> Option<usize> {
    let prev_ident = i > 0 && is_ident_byte(bytes[i - 1]);
    let b = bytes[i];
    if b == b'"' {
        return Some(scan_normal_string(bytes, i));
    }
    if prev_ident {
        return None;
    }
    if b == b'r' {
        return scan_raw_string(bytes, i);
    }
    if matches!(b, b'b' | b'c') {
        if bytes.get(i + 1) == Some(&b'"') {
            return Some(scan_normal_string(bytes, i + 1));
        }
        if bytes.get(i + 1) == Some(&b'r') {
            return scan_raw_string(bytes, i + 1);
        }
    }
    None
}

/// Scans a char or byte literal starting at `i`, returning `None` for lifetimes (`'a`, `'static`).
fn try_scan_char_at(src: &str, bytes: &[u8], i: usize) -> Option<usize> {
    let quote_idx = if bytes[i] == b'\'' {
        i
    } else if bytes[i] == b'b'
        && bytes.get(i + 1) == Some(&b'\'')
        && (i == 0 || !is_ident_byte(bytes[i - 1]))
    {
        i + 1
    } else {
        return None;
    };

    let after = quote_idx + 1;
    let rest = src.get(after..)?;
    if rest.starts_with('\\') {
        let mut j = after + 1;
        while j < bytes.len() {
            match bytes[j] {
                b'\\' => j = (j + 2).min(bytes.len()),
                b'\'' => return Some(j + 1),
                b'\n' => return None,
                _ => j += 1,
            }
        }
        return None;
    }
    let ch = rest.chars().next()?;
    let end = after + ch.len_utf8();
    (bytes.get(end) == Some(&b'\'')).then_some(end + 1)
}

/// Scans a nested `/* ... */` block comment starting at `i`.
fn scan_block_comment(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 2;
    let mut depth = 1usize;
    while i < bytes.len() && depth > 0 {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            depth += 1;
            i += 2;
        } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
            depth -= 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    i
}

/// Scans an attribute `[ ... ]` starting at `bytes[bracket_start] == b'['`.
fn scan_balanced_brackets(src: &str, bytes: &[u8], bracket_start: usize) -> usize {
    let mut i = bracket_start + 1;
    let mut depth = 1usize;
    while i < bytes.len() && depth > 0 {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i = scan_block_comment(bytes, i);
            continue;
        }
        if let Some(end) = try_scan_string_at(bytes, i) {
            i = end;
            continue;
        }
        if let Some(end) = try_scan_char_at(src, bytes, i) {
            i = end;
            continue;
        }
        match bytes[i] {
            b'[' => depth += 1,
            b']' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    i
}

/// Strips comments while preserving newlines so line numbers stay aligned.
fn strip_comments_slice(src: &str, start: usize, end: usize) -> String {
    let slice = src.get(start..end).unwrap_or("");
    let bytes = slice.as_bytes();
    let mut out = String::with_capacity(slice.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let stop = scan_block_comment(bytes, i);
            if let Some(chunk) = slice.get(i..stop) {
                for ch in chunk.chars() {
                    if ch == '\n' {
                        out.push('\n');
                    }
                }
            }
            out.push(' ');
            i = stop;
            continue;
        }
        if let Some(stop) = try_scan_string_at(bytes, i) {
            out.push_str(slice.get(i..stop).unwrap_or(""));
            i = stop;
            continue;
        }
        if let Some(stop) = try_scan_char_at(slice, bytes, i) {
            out.push_str(slice.get(i..stop).unwrap_or(""));
            i = stop;
            continue;
        }
        let ch = slice.get(i..).and_then(|s| s.chars().next()).unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn compact_ascii(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn is_cfg_test_attr(attr_body: &str) -> bool {
    let cleaned = strip_comments_slice(attr_body, 0, attr_body.len());
    compact_ascii(&cleaned) == "cfg(test)"
}

fn read_ident(bytes: &[u8], start: usize) -> (&[u8], usize) {
    let mut i = start;
    while i < bytes.len() && is_ident_byte(bytes[i]) {
        i += 1;
    }
    (&bytes[start..i], i)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SkipMode {
    None,
    /// Saw `#[cfg(test)]`; skipping stacked attributes and awaiting the annotated item body.
    AwaitingItem,
    /// Skipping a semicolon-terminated item (`use`, `const`, `static`, `type`, `mod foo;`).
    UntilSemicolon {
        brace: usize,
        paren: usize,
        bracket: usize,
    },
    /// Skipping a brace-delimited item (`mod`, `fn`, `impl`, `struct`, `enum`, `trait`, `union`, `macro_rules`).
    ItemBody {
        entered_brace: bool,
        brace: usize,
        paren: usize,
        bracket: usize,
    },
}

/// Returns `(1_based_line, code_without_comments)` for all production lines in `src`,
/// skipping comments, `#![cfg(test)]` files, and `#[cfg(test)]` items accurately.
fn prod_lines(src: &str) -> Vec<(usize, String)> {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut skip = SkipMode::None;
    let mut i = 0usize;

    let push_newlines = |dst: &mut String, text: &str| {
        for ch in text.chars() {
            if ch == '\n' {
                dst.push('\n');
            }
        }
    };

    while i < bytes.len() {
        // Line comment
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let stop = scan_block_comment(bytes, i);
            push_newlines(&mut out, src.get(i..stop).unwrap_or(""));
            if skip == SkipMode::None {
                out.push(' ');
            }
            i = stop;
            continue;
        }
        // Inner/outer attributes: `#![...]` or `#[...]`
        if bytes[i] == b'#' {
            let mut j = i + 1;
            let is_inner = bytes.get(j) == Some(&b'!');
            if is_inner {
                j += 1;
            }
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) == Some(&b'[') {
                let stop = scan_balanced_brackets(src, bytes, j);
                let body_end = stop.saturating_sub(1);
                let attr_body = src.get(j + 1..body_end).unwrap_or("");
                if is_cfg_test_attr(attr_body) {
                    if is_inner {
                        return Vec::new();
                    }
                    push_newlines(&mut out, src.get(i..stop).unwrap_or(""));
                    skip = SkipMode::AwaitingItem;
                    i = stop;
                    continue;
                }
                if skip != SkipMode::None {
                    push_newlines(&mut out, src.get(i..stop).unwrap_or(""));
                    i = stop;
                    continue;
                }
                let cleaned = strip_comments_slice(src, i, stop);
                out.push_str(&cleaned);
                i = stop;
                continue;
            }
        }
        // Strings and raw strings
        if let Some(stop) = try_scan_string_at(bytes, i) {
            let lit = src.get(i..stop).unwrap_or("");
            if skip == SkipMode::None {
                out.push_str(lit);
            } else {
                push_newlines(&mut out, lit);
            }
            i = stop;
            continue;
        }
        // Char / byte literals (lifetimes fall through cleanly)
        if let Some(stop) = try_scan_char_at(src, bytes, i) {
            let lit = src.get(i..stop).unwrap_or("");
            if skip == SkipMode::None {
                out.push_str(lit);
            } else {
                push_newlines(&mut out, lit);
            }
            i = stop;
            continue;
        }

        let b = bytes[i];
        if b == b'\n' {
            out.push('\n');
            i += 1;
            continue;
        }

        match skip {
            SkipMode::None => {
                let ch = src.get(i..).and_then(|s| s.chars().next()).unwrap_or(' ');
                out.push(ch);
                i += ch.len_utf8();
            }
            SkipMode::AwaitingItem => {
                if b.is_ascii_whitespace() {
                    i += 1;
                    continue;
                }
                if b.is_ascii_alphabetic() || b == b'_' {
                    let (kw, stop) = read_ident(bytes, i);
                    // Skip visibility/qualifiers before the item keyword.
                    if matches!(kw, b"pub" | b"async" | b"unsafe" | b"extern" | b"default") {
                        i = stop;
                        continue;
                    }
                    if kw == b"const" {
                        // `const fn` / `const unsafe fn` stays brace-delimited; `const X` ends at `;`.
                        let mut k = stop;
                        while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                            k += 1;
                        }
                        if bytes
                            .get(k)
                            .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
                        {
                            let (next_kw, _) = read_ident(bytes, k);
                            if matches!(next_kw, b"fn" | b"unsafe") {
                                i = stop;
                                continue;
                            }
                        }
                        skip = SkipMode::UntilSemicolon {
                            brace: 0,
                            paren: 0,
                            bracket: 0,
                        };
                        i = stop;
                        continue;
                    }
                    skip = if matches!(kw, b"use" | b"static" | b"type") {
                        SkipMode::UntilSemicolon {
                            brace: 0,
                            paren: 0,
                            bracket: 0,
                        }
                    } else {
                        SkipMode::ItemBody {
                            entered_brace: false,
                            brace: 0,
                            paren: 0,
                            bracket: 0,
                        }
                    };
                    i = stop;
                    continue;
                }
                // `pub(crate)` parentheses before item keyword
                if b == b'(' {
                    i += 1;
                    let mut p = 1usize;
                    while i < bytes.len() && p > 0 {
                        match bytes[i] {
                            b'(' => p += 1,
                            b')' => p -= 1,
                            b'\n' => out.push('\n'),
                            _ => {}
                        }
                        i += 1;
                    }
                    continue;
                }
                skip = SkipMode::ItemBody {
                    entered_brace: false,
                    brace: 0,
                    paren: 0,
                    bracket: 0,
                };
            }
            SkipMode::UntilSemicolon {
                mut brace,
                mut paren,
                mut bracket,
            } => {
                match b {
                    b'{' => brace += 1,
                    b'}' => brace = brace.saturating_sub(1),
                    b'(' => paren += 1,
                    b')' => paren = paren.saturating_sub(1),
                    b'[' => bracket += 1,
                    b']' => bracket = bracket.saturating_sub(1),
                    b';' if brace == 0 && paren == 0 && bracket == 0 => {
                        skip = SkipMode::None;
                        i += 1;
                        continue;
                    }
                    _ => {}
                }
                skip = SkipMode::UntilSemicolon {
                    brace,
                    paren,
                    bracket,
                };
                i += 1;
            }
            SkipMode::ItemBody {
                mut entered_brace,
                mut brace,
                mut paren,
                mut bracket,
            } => {
                match b {
                    b'{' => {
                        brace += 1;
                        entered_brace = true;
                    }
                    b'}' => {
                        brace = brace.saturating_sub(1);
                        if entered_brace && brace == 0 {
                            skip = SkipMode::None;
                            i += 1;
                            continue;
                        }
                    }
                    b'(' => paren += 1,
                    b')' => paren = paren.saturating_sub(1),
                    b'[' => bracket += 1,
                    b']' => bracket = bracket.saturating_sub(1),
                    b';' if !entered_brace && brace == 0 && paren == 0 && bracket == 0 => {
                        skip = SkipMode::None;
                        i += 1;
                        continue;
                    }
                    _ => {}
                }
                skip = SkipMode::ItemBody {
                    entered_brace,
                    brace,
                    paren,
                    bracket,
                };
                i += 1;
            }
        }
    }

    out.lines()
        .enumerate()
        .filter_map(|(idx, line)| {
            let trimmed = line.trim();
            (!trimmed.is_empty()).then(|| (idx + 1, line.to_string()))
        })
        .collect()
}

/// Extracts all `#[...]` and `#![...]` attribute contents outside comments and strings.
fn extract_attributes(src: &str) -> Vec<(usize, String)> {
    let bytes = src.as_bytes();
    let mut attrs = Vec::new();
    let mut line = 1usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let stop = scan_block_comment(bytes, i);
            line += src
                .get(i..stop)
                .unwrap_or("")
                .bytes()
                .filter(|b| *b == b'\n')
                .count();
            i = stop;
            continue;
        }
        if let Some(stop) = try_scan_string_at(bytes, i) {
            line += src
                .get(i..stop)
                .unwrap_or("")
                .bytes()
                .filter(|b| *b == b'\n')
                .count();
            i = stop;
            continue;
        }
        if let Some(stop) = try_scan_char_at(src, bytes, i) {
            i = stop;
            continue;
        }
        if bytes[i] == b'#' {
            let attr_line = line;
            let mut j = i + 1;
            if bytes.get(j) == Some(&b'!') {
                j += 1;
            }
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                if bytes[j] == b'\n' {
                    line += 1;
                }
                j += 1;
            }
            if bytes.get(j) == Some(&b'[') {
                let stop = scan_balanced_brackets(src, bytes, j);
                let raw = src.get(j + 1..stop.saturating_sub(1)).unwrap_or("");
                attrs.push((attr_line, strip_comments_slice(raw, 0, raw.len())));
                line += src
                    .get(j..stop)
                    .unwrap_or("")
                    .bytes()
                    .filter(|b| *b == b'\n')
                    .count();
                i = stop;
                continue;
            }
        }
        i += 1;
    }
    attrs
}

/// Checks whether an attribute body contains `allow(...)` or `expect(...)` naming `lint`.
fn attr_suppresses_lint(attr_body: &str, lint: &str) -> bool {
    let bytes = attr_body.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(stop) = try_scan_string_at(bytes, i) {
            i = stop;
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let (ident, mut j) = read_ident(bytes, i);
            if matches!(ident, b"allow" | b"expect") {
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if bytes.get(j) == Some(&b'(') {
                    let start = j + 1;
                    let mut depth = 1usize;
                    j += 1;
                    while j < bytes.len() && depth > 0 {
                        if let Some(stop) = try_scan_string_at(bytes, j) {
                            j = stop;
                            continue;
                        }
                        match bytes[j] {
                            b'(' => depth += 1,
                            b')' => depth -= 1,
                            _ => {}
                        }
                        j += 1;
                    }
                    let inner = attr_body.get(start..j.saturating_sub(1)).unwrap_or("");
                    if inner_names_lint(inner, lint) {
                        return true;
                    }
                }
            }
            i = j;
            continue;
        }
        i += 1;
    }
    false
}

/// Returns `true` if `inner` (contents of `allow(...)`/`expect(...)`) names `lint` outside strings.
fn inner_names_lint(inner: &str, lint: &str) -> bool {
    let mut cleaned = String::with_capacity(inner.len());
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(stop) = try_scan_string_at(bytes, i) {
            i = stop;
            continue;
        }
        let ch = inner.get(i..).and_then(|s| s.chars().next()).unwrap_or(' ');
        cleaned.push(ch);
        i += ch.len_utf8();
    }
    for part in cleaned.split(',') {
        let token = compact_ascii(part);
        if token == lint {
            return true;
        }
    }
    false
}

/// Discovers out-of-line `#[cfg(test)] mod <name>;` declarations in `src` and returns module names.
fn discover_cfg_test_mod_names(src: &str) -> Vec<String> {
    let bytes = src.as_bytes();
    let mut mods = Vec::new();
    let mut awaiting = false;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i = scan_block_comment(bytes, i);
            continue;
        }
        if let Some(stop) = try_scan_string_at(bytes, i) {
            i = stop;
            continue;
        }
        if let Some(stop) = try_scan_char_at(src, bytes, i) {
            i = stop;
            continue;
        }
        if bytes[i] == b'#' {
            let mut j = i + 1;
            let is_inner = bytes.get(j) == Some(&b'!');
            if is_inner {
                j += 1;
            }
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) == Some(&b'[') {
                let stop = scan_balanced_brackets(src, bytes, j);
                if !is_inner {
                    let body = src.get(j + 1..stop.saturating_sub(1)).unwrap_or("");
                    if is_cfg_test_attr(body) {
                        awaiting = true;
                    }
                }
                i = stop;
                continue;
            }
        }
        if !awaiting {
            i += 1;
            continue;
        }
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i] == b'(' {
            i += 1;
            let mut p = 1usize;
            while i < bytes.len() && p > 0 {
                match bytes[i] {
                    b'(' => p += 1,
                    b')' => p -= 1,
                    _ => {}
                }
                i += 1;
            }
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let (kw, mut j) = read_ident(bytes, i);
            if kw == b"pub" {
                i = j;
                continue;
            }
            if kw == b"mod" {
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                let (name, mut k) = read_ident(bytes, j);
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if !name.is_empty()
                    && bytes.get(k) == Some(&b';')
                    && let Ok(mod_name) = std::str::from_utf8(name)
                {
                    mods.push(mod_name.to_string());
                }
                i = k + 1;
            } else {
                i = j;
            }
            awaiting = false;
            continue;
        }
        awaiting = false;
        i += 1;
    }
    mods
}

fn resolve_mod_dir(parent_file: &Path) -> PathBuf {
    let dir = parent_file.parent().unwrap_or_else(|| Path::new("."));
    if matches!(
        parent_file.file_name().and_then(|s| s.to_str()),
        Some("lib.rs" | "main.rs" | "mod.rs")
    ) {
        dir.to_path_buf()
    } else {
        let stem = parent_file.file_stem().unwrap_or_default();
        dir.join(stem)
    }
}

fn discover_test_only_files(files: &[PathBuf]) -> BTreeSet<PathBuf> {
    let mut skip = BTreeSet::new();
    for file in files {
        let Ok(text) = fs::read_to_string(file) else {
            continue;
        };
        let mod_dir = resolve_mod_dir(file);
        for mod_name in discover_cfg_test_mod_names(&text) {
            let direct = mod_dir.join(format!("{mod_name}.rs"));
            let nested = mod_dir.join(&mod_name).join("mod.rs");
            if direct.is_file() {
                skip.insert(direct);
            }
            if nested.is_file() {
                let mut sub = Vec::new();
                collect_rs_files(&mod_dir.join(&mod_name), &mut sub);
                skip.extend(sub);
            }
        }
    }
    skip
}

/// Extracts double-quoted normal string literal contents from comment-stripped code.
fn extract_string_literals(code: &str) -> Vec<&str> {
    let bytes = code.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let stop = scan_normal_string(bytes, i);
            if stop >= i + 2
                && let Some(lit) = code.get(i + 1..stop - 1)
            {
                out.push(lit);
            }
            i = stop;
            continue;
        }
        if let Some(stop) = try_scan_string_at(bytes, i) {
            i = stop;
            continue;
        }
        i += 1;
    }
    out
}

fn is_env_var_name(lit: &str) -> bool {
    let mut chars = lit.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    lit.len() >= 3
        && first.is_ascii_uppercase()
        && !lit.ends_with('_')
        && lit
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && !matches!(lit, "CARGO_PKG_VERSION" | "TRUE")
}

#[test]
fn workspace_non_dag_invariants_hold() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let crates_dir = manifest_dir.parent().unwrap();
    let repo_root = crates_dir.parent().unwrap();
    let forbidden_slice_lint = concat!("clippy::", "string_slice");
    let forbidden_env_lint = concat!("clippy::", "disallowed_methods");
    let forbidden_cmd = concat!('"', "cmd:");
    let forbidden_followup_cmd = concat!('"', "fcmd:");
    let forbidden_catch_unwind = concat!(".catch_", "unwind(");
    let forbidden_client_builder = concat!("Client::", "builder");
    let forbidden_client_builder_new = concat!("ClientBuilder::", "new");
    let forbidden_ua_1 = concat!('"', "rachibot/1.");
    let forbidden_ua_3 = concat!('"', "rachibot/3.");

    let mut all_files = Vec::new();
    for entry in fs::read_dir(crates_dir).unwrap().flatten() {
        let src_dir = entry.path().join("src");
        if src_dir.is_dir() {
            collect_rs_files(&src_dir, &mut all_files);
        }
    }
    let test_only_files = discover_test_only_files(&all_files);

    for file in &all_files {
        let text = fs::read_to_string(file).unwrap();
        let rel = file
            .strip_prefix(crates_dir)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");

        // Enforce lint suppression bans across ALL source code (production and tests).
        for (line, body) in extract_attributes(&text) {
            assert!(
                !attr_suppresses_lint(&body, forbidden_slice_lint),
                "forbidden suppression of `{forbidden_slice_lint}` at {rel}:{line}"
            );
            if rel != "infra/src/config.rs" {
                assert!(
                    !attr_suppresses_lint(&body, forbidden_env_lint),
                    "forbidden suppression of `{forbidden_env_lint}` outside infra/src/config.rs at {rel}:{line}"
                );
            }
        }

        if test_only_files.contains(file) {
            continue;
        }

        let prod = prod_lines(&text);
        if rel.starts_with("skills/src/") {
            for (line, code) in &prod {
                assert!(
                    !code.contains("http.trusted"),
                    "trusted HTTP client boundary violation at {rel}:{line}: `{}`",
                    code.trim()
                );
            }
        }
        if rel.starts_with("skills/src/") || rel.starts_with("edge/src/") {
            for (line, code) in &prod {
                assert!(
                    !code.contains(forbidden_cmd) && !code.contains(forbidden_followup_cmd),
                    "untyped callback command string violation at {rel}:{line}: `{}`",
                    code.trim()
                );
            }
        }
        if rel != "infra/src/task.rs" {
            for (line, code) in &prod {
                assert!(
                    !code.contains(forbidden_catch_unwind),
                    "raw catch_unwind outside infra/src/task.rs at {rel}:{line}: `{}`",
                    code.trim()
                );
            }
        }
        if rel != "infra/src/http/mod.rs" {
            for (line, code) in &prod {
                assert!(
                    !code.contains(forbidden_client_builder)
                        && !code.contains(forbidden_client_builder_new),
                    "reqwest client builder outside infra/src/http/mod.rs at {rel}:{line}: `{}`",
                    code.trim()
                );
            }
        }
        for (line, code) in &prod {
            assert!(
                !code.contains(forbidden_ua_1) && !code.contains(forbidden_ua_3),
                "hardcoded User-Agent version at {rel}:{line}: `{}`",
                code.trim()
            );
        }
    }

    // Verify every UPPER_SNAKE_CASE env var queried in config.rs is documented in .env.example.
    let config_src = fs::read_to_string(crates_dir.join("infra/src/config.rs")).unwrap();
    let env_example = fs::read_to_string(repo_root.join(".env.example")).unwrap();
    let mut vars = BTreeSet::new();
    for (_, code) in prod_lines(&config_src) {
        for lit in extract_string_literals(&code) {
            if is_env_var_name(lit) {
                vars.insert(lit.to_string());
            }
        }
    }
    for prefix in ["S3_", "LOGS_S3_"] {
        for suffix in [
            "ACCESS_KEY_ID",
            "SECRET_ACCESS_KEY",
            "BUCKET",
            "ENDPOINT",
            "REGION",
            "FORCE_PATH_STYLE",
        ] {
            vars.insert(format!("{prefix}{suffix}"));
        }
    }
    for var in vars {
        let needle = format!("{var}=");
        assert!(
            env_example.contains(&needle),
            "env var `{var}` queried in crates/infra/src/config.rs is missing `{needle}` in .env.example"
        );
    }
}

#[test]
fn prod_lines_handles_strings_raw_strings_nested_comments_lifetimes_and_multiline_cfg_test() {
    let src = r##"
/// doc comment with "cmd:" should be ignored
pub fn real_fn<'a>(s: &'a str) -> char {
    /* outer /* nested { brace */ still comment */
    let _x = r#"{ not a block }"#;
    let _y = "escaped \" } quote";
    let _z = '{';
    let _w = b'{';
    _z
}

#[cfg(test)]
#[allow(dead_code, reason = "test helper")]
#[doc = "helper { with brace"]
fn test_helper(
    a: &'static str,
    b: char,
) -> bool {
    let _s = "http.trusted";
    let _c = b'}';
    !a.is_empty() && b == '{'
}

#[cfg(test)]
mod tests {
    const MARK: &str = "cmd:";
    fn inner() {
        let _r = r#"}"#;
        let _ = MARK;
    }
}

#[cfg(test)]
use foo::{a, b};

#[cfg(test)]
const TEST_CFG: S = S { a: 1 };

pub fn after_tests() -> &'static str {
    "ok"
}
"##;

    let lines = prod_lines(src);
    let joined: String = lines
        .iter()
        .map(|(_, l)| l.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("pub fn real_fn<'a>"));
    assert!(joined.contains("pub fn after_tests()"));
    assert!(!joined.contains("doc comment"));
    assert!(!joined.contains("nested"));
    assert!(!joined.contains("test_helper"));
    assert!(!joined.contains("http.trusted"));
    assert!(!joined.contains("MARK"));
    assert!(!joined.contains("foo::{a, b}"));
    assert!(!joined.contains("TEST_CFG"));
}

#[test]
fn discovers_cfg_test_modules_and_lint_suppressions() {
    let src = r"
#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod fuzz_tests;
mod real_mod;
";
    assert_eq!(
        discover_cfg_test_mod_names(src),
        vec!["testing".to_string(), "fuzz_tests".to_string()]
    );

    assert!(attr_suppresses_lint(
        "allow(\n    clippy::string_slice,\n    reason = \"nope\"\n)",
        "clippy::string_slice"
    ));
    assert!(attr_suppresses_lint(
        "cfg_attr(all(), expect(clippy::string_slice))",
        "clippy::string_slice"
    ));
    assert!(!attr_suppresses_lint(
        "allow(dead_code, reason = \"mentions clippy::string_slice safely\")",
        "clippy::string_slice"
    ));
    assert!(!attr_suppresses_lint(
        "doc = \"#[allow(clippy::string_slice)]\"",
        "clippy::string_slice"
    ));
}
