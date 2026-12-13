//! Unified `rachibot` application crate: configuration, runtime adapters, static skills,
//! streaming AI orchestration engine, and HTTP/SSE, Telegram, and Discord edge delivery.
//!
//! ## Internal Layering (Strictly Acyclic DAG, enforced by `architecture_tests`)
//!
//! ```text
//! config  <──  infra  <──  skills  <──  engine  <──  edge  (+ main.rs CLI)
//! ```
//!
//! - [`config`]: Typed domain settings (`Config`, `Secret`, `CapabilitySummary`).
//! - [`infra`]: Pooled SSRF-safe HTTP, SQLite runtime container (`Runtime`), clients, AI providers.
//! - [`skills`]: Static `SkillId` dispatch, `SkillContext`, and decentralized domain skills.
//! - [`engine`]: Request preparation, race/eval/plan orchestration, rate/dedup guards, metrics.
//! - [`edge`]: Axum HTTP/SSE endpoints, webhook handlers, Telegram polling/rendering, and Discord Gateway/REST.

pub mod config;
pub mod edge;
pub mod engine;
pub mod infra;
pub mod skills;
#[cfg(test)]
pub mod testing;

pub use rb_store as store;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod architecture_tests {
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
        let mut in_cfg_test = false;
        let mut saw_open_brace = false;
        let mut brace_depth = 0i32;

        for line in src.lines() {
            let trimmed = line.trim_start();
            if in_cfg_test {
                for b in line.bytes() {
                    match b {
                        b'{' => {
                            saw_open_brace = true;
                            brace_depth += 1;
                        }
                        b'}' => brace_depth -= 1,
                        _ => {}
                    }
                }
                if saw_open_brace && brace_depth <= 0 {
                    in_cfg_test = false;
                    saw_open_brace = false;
                    brace_depth = 0;
                }
                continue;
            }

            if trimmed.starts_with("#[cfg(test)]") {
                in_cfg_test = true;
                for b in line.bytes() {
                    match b {
                        b'{' => {
                            saw_open_brace = true;
                            brace_depth += 1;
                        }
                        b'}' => brace_depth -= 1,
                        _ => {}
                    }
                }
                if line.contains(';') && !saw_open_brace {
                    in_cfg_test = false;
                } else if saw_open_brace && brace_depth <= 0 {
                    in_cfg_test = false;
                    saw_open_brace = false;
                    brace_depth = 0;
                }
                continue;
            }

            if !trimmed.starts_with("//") {
                out.push(line);
            }
        }
        out
    }

    fn contains_token(line: &str, token: &str) -> bool {
        line.match_indices(token).any(|(pos, _)| {
            let end = pos + token.len();
            let prev_ok = pos == 0
                || !line[..pos]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            let next_ok = end == line.len()
                || !line[end..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            prev_ok && next_ok
        })
    }

    #[test]
    fn internal_layer_boundaries_are_strictly_acyclic() {
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let layers: &[(&str, &[&str], &[&str])] = &[
            (
                "config.rs",
                &[
                    "crate::infra",
                    "crate::skills",
                    "crate::engine",
                    "crate::edge",
                ],
                &["axum::", "clap::", "tower_http::", "mimalloc::"],
            ),
            (
                "infra",
                &["crate::skills", "crate::engine", "crate::edge"],
                &["axum::", "clap::", "tower_http::", "mimalloc::"],
            ),
            (
                "skills",
                &["crate::config", "crate::engine", "crate::edge"],
                &["axum::", "clap::", "tower_http::", "mimalloc::"],
            ),
            (
                "engine",
                &["crate::edge"],
                &["axum::", "clap::", "tower_http::", "mimalloc::"],
            ),
        ];

        for &(entry, forbidden_internal, forbidden_external) in layers {
            let mut files = Vec::new();
            collect_rs_files(&src_dir.join(entry), &mut files);
            assert!(!files.is_empty(), "expected layer files under {entry}");
            for file in files {
                let text = fs::read_to_string(&file).unwrap();
                let rel = file.strip_prefix(&src_dir).unwrap_or(&file);
                for line in prod_lines(&text) {
                    for &pat in forbidden_internal {
                        assert!(
                            !line.contains(pat),
                            "layer violation in {}: forbidden internal ref `{pat}` on `{}`",
                            rel.display(),
                            line.trim()
                        );
                    }
                    for &ext in forbidden_external {
                        assert!(
                            !contains_token(line, ext),
                            "layer violation in {}: forbidden delivery crate `{ext}` on `{}`",
                            rel.display(),
                            line.trim()
                        );
                    }
                }
            }
        }
    }
}
