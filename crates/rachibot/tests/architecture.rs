//! Compact workspace architecture invariants that Cargo's crate DAG cannot express alone.

#![allow(clippy::unwrap_used)]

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

fn prod_lines(src: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut awaiting_test_item = false;
    let mut in_test_block = false;
    let mut brace_depth = 0i32;

    for line in src.lines() {
        let trimmed = line.trim_start();
        if in_test_block {
            for b in line.bytes() {
                match b {
                    b'{' => brace_depth += 1,
                    b'}' => brace_depth -= 1,
                    _ => {}
                }
            }
            if brace_depth <= 0 {
                in_test_block = false;
                brace_depth = 0;
            }
            continue;
        }
        if awaiting_test_item {
            if trimmed.is_empty() || trimmed.starts_with("#[") || trimmed.starts_with("//") {
                continue;
            }
            if trimmed.contains('{') {
                for b in trimmed.bytes() {
                    match b {
                        b'{' => brace_depth += 1,
                        b'}' => brace_depth -= 1,
                        _ => {}
                    }
                }
                if brace_depth > 0 {
                    in_test_block = true;
                }
            }
            awaiting_test_item = false;
            continue;
        }
        if trimmed.starts_with("#[cfg(test)]") {
            let rest = trimmed.trim_start_matches("#[cfg(test)]").trim();
            if rest.is_empty() {
                awaiting_test_item = true;
            } else if rest.contains('{') {
                for b in rest.bytes() {
                    match b {
                        b'{' => brace_depth += 1,
                        b'}' => brace_depth -= 1,
                        _ => {}
                    }
                }
                if brace_depth > 0 {
                    in_test_block = true;
                }
            }
            continue;
        }
        if !trimmed.starts_with("//") {
            out.push(line);
        }
    }
    out
}

#[test]
fn workspace_non_dag_invariants_hold() {
    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let forbidden_slice_allow = concat!("allow(clippy::", "string_slice)");
    let forbidden_env_allow = concat!("allow(clippy::", "disallowed_methods)");
    let forbidden_cmd = concat!('"', "cmd:");
    let forbidden_followup_cmd = concat!('"', "fcmd:");

    for entry in fs::read_dir(crates_dir).unwrap().flatten() {
        let src_dir = entry.path().join("src");
        if !src_dir.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        collect_rs_files(&src_dir, &mut files);
        for file in files {
            let text = fs::read_to_string(&file).unwrap();
            let rel = file
                .strip_prefix(crates_dir)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");

            for (idx, line) in text.lines().enumerate() {
                let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
                assert!(
                    !compact.contains(forbidden_slice_allow),
                    "forbidden `{forbidden_slice_allow}` at {rel}:{}",
                    idx + 1
                );
                if rel != "infra/src/config.rs" {
                    assert!(
                        !compact.contains(forbidden_env_allow),
                        "forbidden `{forbidden_env_allow}` outside infra/src/config.rs at {rel}:{}",
                        idx + 1
                    );
                }
            }

            if rel.starts_with("skills/src/") {
                for line in prod_lines(&text) {
                    assert!(
                        !line.contains("http.trusted"),
                        "trusted HTTP client boundary violation in {rel}: `{}`",
                        line.trim()
                    );
                }
            }

            if rel.starts_with("skills/src/") || rel.starts_with("edge/src/") {
                for line in prod_lines(&text) {
                    assert!(
                        !line.contains(forbidden_cmd) && !line.contains(forbidden_followup_cmd),
                        "untyped callback command string violation in {rel}: `{}`",
                        line.trim()
                    );
                }
            }
        }
    }
}
