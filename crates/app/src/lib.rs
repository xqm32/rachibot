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
                || !line
                    .get(..pos)
                    .and_then(|s| s.chars().next_back())
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            let next_ok = end == line.len()
                || !line
                    .get(end..)
                    .and_then(|s| s.chars().next())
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

        let extension_isolation: &[(&str, &[&str])] = &[
            (
                "engine",
                &[
                    "skills::collab",
                    "skills::core",
                    "skills::dev",
                    "skills::gaming",
                    "skills::geek",
                    "skills::market",
                ],
            ),
            (
                "edge",
                &[
                    "skills::collab",
                    "skills::core",
                    "skills::dev",
                    "skills::gaming",
                    "skills::geek",
                    "skills::market",
                ],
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

        for &(entry, forbidden_submods) in extension_isolation {
            let mut files = Vec::new();
            collect_rs_files(&src_dir.join(entry), &mut files);
            assert!(!files.is_empty(), "expected files under {entry}");
            for file in files {
                let text = fs::read_to_string(&file).unwrap();
                let rel = file.strip_prefix(&src_dir).unwrap_or(&file);
                for line in prod_lines(&text) {
                    for &submod in forbidden_submods {
                        assert!(
                            !line.contains(submod),
                            "extension encapsulation violation in {}: forbidden `{submod}` on `{}`",
                            rel.display(),
                            line.trim()
                        );
                    }
                }
            }
        }

        let mut skills_files = Vec::new();
        collect_rs_files(&src_dir.join("skills"), &mut skills_files);
        for file in &skills_files {
            let text = fs::read_to_string(file).unwrap();
            let rel = file
                .strip_prefix(&src_dir)
                .unwrap_or(file)
                .to_string_lossy()
                .replace('\\', "/");
            if rel != "skills/context.rs" {
                for line in prod_lines(&text) {
                    assert!(
                        !line.contains("http.trusted"),
                        "trusted client boundary violation in {rel}: `{}`",
                        line.trim()
                    );
                }
            }
        }

        let forbidden_cmd = concat!('"', "cmd:");
        let forbidden_followup_cmd = concat!('"', "fcmd:");
        let mut edge_files = Vec::new();
        collect_rs_files(&src_dir.join("edge"), &mut edge_files);
        for file in skills_files.iter().chain(edge_files.iter()) {
            let text = fs::read_to_string(file).unwrap();
            let rel = file.strip_prefix(&src_dir).unwrap_or(file);
            for line in prod_lines(&text) {
                assert!(
                    !line.contains(forbidden_cmd) && !line.contains(forbidden_followup_cmd),
                    "untyped callback command string violation in {}: `{}`",
                    rel.display(),
                    line.trim()
                );
            }
        }
    }

    #[test]
    fn zero_string_slice_allows_and_centralized_env_across_workspace() {
        let app_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let workspace_crates = app_dir.parent().unwrap();
        let scan_roots = [
            workspace_crates.join("core").join("src"),
            workspace_crates.join("store").join("src"),
            app_dir.join("src"),
        ];
        let forbidden_allow = concat!("allow(clippy::", "string_slice)");

        for root in &scan_roots {
            let mut files = Vec::new();
            collect_rs_files(root, &mut files);
            assert!(
                !files.is_empty(),
                "expected .rs files under {}",
                root.display()
            );
            for file in files {
                let text = fs::read_to_string(&file).unwrap();
                let rel = file
                    .strip_prefix(workspace_crates)
                    .unwrap_or(&file)
                    .to_string_lossy()
                    .replace('\\', "/");

                for (idx, line) in text.lines().enumerate() {
                    let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
                    assert!(
                        !compact.contains(forbidden_allow),
                        "forbidden `{forbidden_allow}` at {rel}:{}",
                        idx + 1
                    );
                }

                let env_allowed =
                    matches!(rel.as_str(), "app/src/config.rs" | "app/src/infra/otel.rs");
                if !env_allowed {
                    for line in prod_lines(&text) {
                        assert!(
                            !line.contains("env::var") && !contains_token(line, "var_os"),
                            "uncentralized env lookup in {rel}: `{}`",
                            line.trim()
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod regression_and_fuzz_tests {
    use std::sync::{Arc, Mutex};

    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;
    use rb_core::media::utf16_len;
    use rb_core::{ActionButton, Message, Part, Reply, Request, Role, SessionKey};
    use rb_store::{Db, EntryKind};
    use smallvec::smallvec;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use crate::config::{Config, Secret};
    use crate::edge::common::{
        CallbackLimit, build_card_suggestion_rows, lower_x_slash_command,
        rewrite_known_command_token, split_fenced_chunks, split_fenced_chunks_utf16,
    };
    use crate::edge::discord::api::build_components;
    use crate::edge::discord::parse::{parse_interaction, parse_message};
    use crate::edge::discord::stream::split_discord_chunks;
    use crate::edge::discord::types::{
        DcCommandOption, DcInteraction, DcInteractionData, DcMessage, DcUser,
    };
    use crate::edge::telegram::html::{
        markdown_to_telegram_html, split_telegram_chunks, telegram_html_to_plain,
    };
    use crate::edge::telegram::parse::{message_has_at_mention, parse_update};
    use crate::edge::telegram::types::{TgChat, TgMessage, TgUser, Update};
    use crate::engine::Engine;
    use crate::skills::{decode_callback_action, dispatch_message, lookup_trigger_for_message};
    use crate::testing::test_runtime;

    struct SplitMix64(u64);

    impl SplitMix64 {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn usize(&mut self, bound: usize) -> usize {
            if bound <= 1 {
                0
            } else {
                usize::try_from(self.next_u64() % u64::try_from(bound).unwrap_or(1)).unwrap_or(0)
            }
        }

        fn gen_text(&mut self, max_frags: usize) -> String {
            const FRAGS: &[&str] = &[
                "hello",
                " ",
                "\n",
                "\t",
                "/",
                "#",
                ">",
                "<",
                "$",
                "\\",
                "@",
                ":",
                "`",
                "``",
                "```rust\n",
                "**",
                "*",
                "~~",
                "[",
                "]",
                "(",
                ")",
                "你好",
                "可莉",
                "上海",
                "🤖",
                "🦀",
                "𐍈",
                "x",
                "en",
                "zh",
                "together",
                "my_bot",
                "calc",
                "echo",
                "todo",
                "help",
                "models",
                "1+2*3",
                "0xff&1",
            ];
            let count = 1 + self.usize(max_frags);
            let mut out = String::new();
            for _ in 0..count {
                out.push_str(FRAGS[self.usize(FRAGS.len())]);
            }
            out
        }
    }

    fn is_offline_fuzz_msg(msg: &str) -> bool {
        const NET_WORDS: &[&str] = &[
            "wiki",
            "维基",
            "arxiv",
            "paper",
            "论文",
            "bv",
            "bili",
            "b站",
            "news",
            "热榜",
            "xkcd",
            "links",
            "weather",
            "天气",
            "watch",
            "w",
            "ip",
            "dns",
            "whois",
            "ssl",
            "http",
            "models",
            "credits",
            "balance",
            "ly",
            "yy",
            "💰💰",
            "logs",
            "log",
            "memo",
            "m",
            "fx",
            "epic",
            "steam",
            "tcg",
            "7s",
            "card",
            "hoyo",
            "esports",
            "piovision",
            "pv",
        ];
        let lower = msg.to_ascii_lowercase();
        if lower.contains("http://") || lower.contains("https://") || lower.contains('$') {
            return false;
        }
        if let Some((_, word, _)) = lookup_trigger_for_message(msg)
            && NET_WORDS.iter().any(|w| w.eq_ignore_ascii_case(word))
        {
            return false;
        }
        if let Ok(inv) = parse(Request {
            qq: "f".to_string(),
            msg: msg.to_string(),
            ..Default::default()
        }) {
            if inv.tags.has("links")
                || inv.tags.has("search")
                || inv.tags.has_builtin(rb_core::dsl::BuiltinTag::Vs)
            {
                return false;
            }
            if !inv.msg.is_empty()
                && let Some((_, word, _)) = lookup_trigger_for_message(&inv.msg)
                && NET_WORDS.iter().any(|w| w.eq_ignore_ascii_case(word))
            {
                return false;
            }
        }
        true
    }

    #[tokio::test]
    async fn deterministic_adversarial_fuzz_500_plus() {
        let mut rng = SplitMix64(0xDEAD_BEEF_CAFE_BABE);
        let engine = Engine::from_config(Config::default(), Db::open_in_memory().unwrap()).unwrap();
        let rt = test_runtime();

        for i in 0..550usize {
            let s = rng.gen_text(18);
            let tail = rng.gen_text(8);

            // Pure DSL + command lowering
            let _ = lower_x_slash_command(&s, &tail);
            let _ = rewrite_known_command_token(&s, &tail);
            let _ = parse(Request {
                qq: "fuzz_u".to_string(),
                group: if i % 2 == 0 {
                    "g_fuzz".to_string()
                } else {
                    String::new()
                },
                msg: s.clone(),
                ref_text: tail.clone(),
                ..Default::default()
            });

            // Markdown / HTML / chunkers
            let html = markdown_to_telegram_html(&s);
            let _ = telegram_html_to_plain(&html);
            let tg_cap = 32 + rng.usize(256);
            for chunk in split_telegram_chunks(&s, tg_cap) {
                assert!(utf16_len(&chunk) <= tg_cap || s.is_empty());
            }
            let dc_cap = 32 + rng.usize(256);
            for chunk in split_discord_chunks(&s, dc_cap) {
                assert!(chunk.chars().count() <= dc_cap);
            }
            let _ = split_fenced_chunks(&s, 80);
            let _ = split_fenced_chunks_utf16(&s, 80);

            // Telegram & Discord parsers
            let tg_upd = Update {
                update_id: i64::try_from(i).unwrap_or(0),
                message: Some(TgMessage {
                    message_id: 1,
                    chat: TgChat {
                        id: -100,
                        kind: if i % 2 == 0 {
                            "supergroup".to_string()
                        } else {
                            "private".to_string()
                        },
                        ..Default::default()
                    },
                    from: Some(TgUser {
                        id: 42,
                        first_name: "Fuzz".to_string(),
                        ..Default::default()
                    }),
                    text: s.clone(),
                    ..Default::default()
                }),
                callback_query: None,
            };
            let _ = parse_update(&tg_upd, "my_bot", i % 3 == 0);
            if let Some(ref m) = tg_upd.message {
                let _ = message_has_at_mention(m);
            }

            let dc_msg = DcMessage {
                id: "m1".to_string(),
                channel_id: "ch1".to_string(),
                guild_id: (i % 2 == 0).then(|| "g1".to_string()),
                author: DcUser {
                    id: "u1".to_string(),
                    username: "alice".to_string(),
                    ..Default::default()
                },
                content: s.clone(),
                ..Default::default()
            };
            let _ = parse_message(&dc_msg, "bot9");
            let dc_inter = DcInteraction {
                id: "i1".to_string(),
                kind: 2,
                application_id: "app1".to_string(),
                token: "tok".to_string(),
                channel_id: Some("ch1".to_string()),
                guild_id: Some("g1".to_string()),
                user: Some(DcUser {
                    id: "u1".to_string(),
                    username: "alice".to_string(),
                    ..Default::default()
                }),
                data: Some(DcInteractionData {
                    name: "x".to_string(),
                    options: vec![DcCommandOption {
                        name: "msg".to_string(),
                        value: Some(serde_json::Value::String(s.clone())),
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            };
            let _ = parse_interaction(&dc_inter);

            // Button rows & component invariant checks
            let names: Vec<String> = (0..7).map(|k| format!("{s}_{k}")).collect();
            let tg_rows = build_card_suggestion_rows(&names, i % 2 == 0, CallbackLimit::Bytes(64));
            let dc_rows = build_card_suggestion_rows(&names, i % 2 == 0, CallbackLimit::Chars(100));
            for row in &tg_rows {
                for b in row {
                    assert!(b.data.len() <= 64);
                }
            }
            for row in &dc_rows {
                for b in row {
                    assert!(b.data.chars().count() <= 100);
                }
            }
            let comp_in: Vec<Vec<ActionButton>> = (0..6)
                .map(|r| {
                    (0..6)
                        .map(|c| ActionButton {
                            label: if c == 0 {
                                format!("L_{r}_{c}_{s}")
                            } else {
                                s.clone()
                            },
                            data: if c % 2 == 0 {
                                "dup".to_string()
                            } else {
                                format!("id_{r}_{c}_{s}")
                            },
                        })
                        .collect()
                })
                .collect();
            let built = build_components(&comp_in);
            assert!(built.len() <= 5);
            let mut seen_cids = std::collections::HashSet::new();
            for row in &built {
                let arr = row["components"].as_array().unwrap();
                assert!(arr.len() <= 5);
                for btn in arr {
                    let cid = btn["custom_id"].as_str().unwrap();
                    let lbl = btn["label"].as_str().unwrap();
                    assert!(cid.chars().count() <= 100);
                    assert!(lbl.chars().count() <= 80);
                    assert!(seen_cids.insert(cid.to_string()));
                }
            }

            // Offline skills & engine execution
            let _ = decode_callback_action(&s);
            let _ = lookup_trigger_for_message(&s);
            let offline_probes = [
                format!("echo {s}"),
                format!("calc {s}"),
                format!("cron {s}"),
                format!("tags {s}"),
            ];
            for probe in offline_probes {
                if is_offline_fuzz_msg(&probe) {
                    if let Ok(inv) = parse(Request {
                        qq: "fuzz_u".to_string(),
                        msg: probe.clone(),
                        ..Default::default()
                    }) {
                        let _ =
                            dispatch_message(&rt, &inv, &inv.msg, Locale::En, 1_700_000_000).await;
                    }
                    let _ = engine
                        .execute(Request {
                            qq: "fuzz_u".to_string(),
                            msg: probe,
                            ..Default::default()
                        })
                        .await;
                }
            }
            if is_offline_fuzz_msg(&s) {
                let _ = engine
                    .execute(Request {
                        qq: "fuzz_u".to_string(),
                        msg: s,
                        ref_text: tail,
                        ..Default::default()
                    })
                    .await;
            }
        }
    }

    async fn read_http_req_safe(sock: &mut tokio::net::TcpStream) -> String {
        let mut buf = vec![0u8; 8192];
        let mut total = 0usize;
        while total < buf.len() {
            let n = sock.read(&mut buf[total..]).await.unwrap();
            if n == 0 {
                break;
            }
            total += n;
            let raw = String::from_utf8_lossy(&buf[..total]);
            if let Some((headers, _body)) = raw.split_once("\r\n\r\n") {
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (name, val) = line.split_once(':')?;
                        name.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| val.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if total >= headers.len() + 4 + content_len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf[..total]).into_owned()
    }

    async fn write_http_resp(sock: &mut tokio::net::TcpStream, ct: &str, body: &str) {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
    }

    #[tokio::test]
    async fn opencode_fast_path_bypasses_skills_prompt_enrichment_and_session_history() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_clone = Arc::clone(&captured_prompts);

        let server = tokio::spawn(async move {
            for idx in 0..2 {
                let sid = format!("oc_{idx}");
                // 1) POST /api/session
                let (mut s1, _) = listener.accept().await.unwrap();
                let req1 = read_http_req_safe(&mut s1).await;
                assert!(req1.starts_with("POST /api/session "));
                write_http_resp(&mut s1, "application/json", &format!(r#"{{"id":"{sid}"}}"#)).await;

                // 2) POST /api/session/{id}/prompt
                let (mut s2, _) = listener.accept().await.unwrap();
                let req2 = read_http_req_safe(&mut s2).await;
                assert!(req2.contains("/prompt "));
                if let Some((_, body)) = req2.split_once("\r\n\r\n") {
                    captured_clone.lock().unwrap().push(body.to_string());
                }
                write_http_resp(&mut s2, "application/json", "{}").await;

                // 3) POST /api/experimental/session/{id}/wait
                let (mut s3, _) = listener.accept().await.unwrap();
                let req3 = read_http_req_safe(&mut s3).await;
                assert!(req3.contains("/wait "));
                write_http_resp(&mut s3, "application/json", "{}").await;

                // 4) GET /api/session/{id}/message
                let (mut s4, _) = listener.accept().await.unwrap();
                let req4 = read_http_req_safe(&mut s4).await;
                assert!(req4.contains("/message"));
                write_http_resp(
                    &mut s4,
                    "application/json",
                    r#"{"data":[{"content":[{"type":"text","text":"oc_reply"}]}]}"#,
                )
                .await;
            }
        });

        let mut cfg = Config::default();
        cfg.providers.opencode_url = format!("http://{addr}");
        let engine = Engine::from_config(cfg, Db::open_in_memory().unwrap()).unwrap();
        let db = engine.db().sync_db();
        db.entries()
            .set(
                EntryKind::Alias,
                "oc",
                "opencode/anthropic/claude-sonnet-4",
                "u_oc",
                1,
            )
            .unwrap();
        db.entries()
            .set(EntryKind::Prompt, "concise", "SECRET_SYS_PROMPT", "u_oc", 1)
            .unwrap();
        db.entries()
            .set(
                EntryKind::Prompt,
                "default",
                "SECRET_DEFAULT_PROMPT",
                "u_oc",
                1,
            )
            .unwrap();
        db.prefs()
            .update("u_oc", "", |p| {
                p.context_enabled = Some(true);
                p.context_len = Some(7);
            })
            .unwrap();
        db.sessions()
            .append_turn(
                SessionKey {
                    qq: "u_oc",
                    group: "",
                },
                &[Message {
                    role: Role::User,
                    parts: smallvec![Part::text("PRIOR_HISTORY_TOKEN")],
                }],
                i64::MAX / 2,
                100,
            )
            .unwrap();

        // 1) Empty `/oc` inspects alias chain cleanly without remote calls
        let empty_oc = engine
            .execute(Request {
                qq: "u_oc".to_string(),
                msg: "/oc".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            empty_oc,
            Reply::text("/oc -> /opencode/anthropic/claude-sonnet-4")
        );

        // 2) `/oc help` bypasses Stage-1 Help skill & history & default prompt
        let help_oc = engine
            .execute(Request {
                qq: "u_oc".to_string(),
                msg: "/oc help".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(help_oc, Reply::text("oc_reply"));

        // 3) `/oc #concise todo add x $NVDA` bypasses Todo skill, `#concise`, and `$NVDA` enrichment
        let todo_oc = engine
            .execute(Request {
                qq: "u_oc".to_string(),
                msg: "/oc #concise todo add x $NVDA".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(todo_oc, Reply::text("oc_reply"));

        server.await.unwrap();

        let bodies = captured_prompts.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert!(bodies[0].contains("help"));
        assert!(!bodies[0].contains("SECRET_SYS_PROMPT"));
        assert!(!bodies[0].contains("SECRET_DEFAULT_PROMPT"));
        assert!(!bodies[0].contains("PRIOR_HISTORY_TOKEN"));
        assert!(bodies[1].contains("todo add x $NVDA"));
        assert!(!bodies[1].contains("SECRET_SYS_PROMPT"));
        assert!(!bodies[1].contains("<market-quotes>"));
        assert!(!bodies[1].contains("PRIOR_HISTORY_TOKEN"));

        // Verify Todo plugin KV untouched and OpenCode wrote zero turns to `session_turns`
        assert_eq!(
            db.namespace::<serde_json::Value>("todo")
                .list_scope("user:u_oc", 100)
                .unwrap()
                .len(),
            0
        );
        let ctx_after = db
            .sessions()
            .load_context(
                SessionKey {
                    qq: "u_oc",
                    group: "",
                },
                10,
                100,
            )
            .unwrap();
        assert_eq!(ctx_after.len(), 1);
    }

    #[tokio::test]
    async fn context_tag_reenables_session_history_when_default_disabled() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_clone = Arc::clone(&captured_bodies);

        let server = tokio::spawn(async move {
            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ds_ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let req = read_http_req_safe(&mut sock).await;
                if let Some((_, body)) = req.split_once("\r\n\r\n") {
                    captured_clone.lock().unwrap().push(body.to_string());
                }
                write_http_resp(&mut sock, "text/event-stream", sse).await;
            }
        });

        let mut cfg = Config::default();
        cfg.providers.deepseek_base_url = format!("http://{addr}");
        cfg.providers.deepseek_api_key = Secret::new("sk-test");
        let engine = Engine::from_config(cfg, Db::open_in_memory().unwrap()).unwrap();
        let db = engine.db().sync_db();
        db.prefs()
            .update("u_ctx", "", |p| {
                p.context_enabled = Some(false);
                p.context_len = Some(7);
            })
            .unwrap();
        db.sessions()
            .append_turn(
                SessionKey {
                    qq: "u_ctx",
                    group: "",
                },
                &[Message {
                    role: Role::User,
                    parts: smallvec![Part::text("PRIOR_SECRET_CONTEXT")],
                }],
                i64::MAX / 2,
                100,
            )
            .unwrap();

        let r1 = engine
            .execute(Request {
                qq: "u_ctx".to_string(),
                msg: "/deepseek/deepseek-chat turn_without_context".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(r1, Reply::text("ds_ok"));

        let r2 = engine
            .execute(Request {
                qq: "u_ctx".to_string(),
                msg: "/deepseek/deepseek-chat#context turn_with_context".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(r2, Reply::text("ds_ok"));

        server.await.unwrap();

        let bodies = captured_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert!(
            !bodies[0].contains("PRIOR_SECRET_CONTEXT"),
            "history unexpectedly leaked when context was disabled: {}",
            bodies[0]
        );
        assert!(
            bodies[1].contains("PRIOR_SECRET_CONTEXT"),
            "#context failed to re-enable session history: {}",
            bodies[1]
        );
    }

    #[tokio::test]
    async fn closed_callbacks_and_admin_user_ids_enforce_boundaries() {
        assert_eq!(decode_callback_action("cmd:set a b"), None);
        assert_eq!(decode_callback_action("fcmd:log 1"), None);

        let rt = test_runtime();
        let forged = crate::skills::CallbackAction::HistoryRollback {
            target: "prompt_a".to_string(),
            version: 1,
            mac: "00000000000".to_string(),
        };
        let err = forged
            .into_verified_command(&rt, "u1", "", Locale::En)
            .unwrap_err();
        assert_eq!(err.kind(), rb_core::ErrorKind::Forbidden);

        let mut cfg = Config::default();
        cfg.server.admin_user_ids = vec!["admin1".to_string()];
        let engine = Engine::from_config(cfg, Db::open_in_memory().unwrap()).unwrap();

        let non_admin_err = engine
            .execute(Request {
                qq: "user1".to_string(),
                msg: "set evil gemini/gemini-2.5-flash".to_string(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(non_admin_err.kind(), rb_core::ErrorKind::Forbidden);

        let admin_ok = engine
            .execute(Request {
                qq: "admin1".to_string(),
                msg: "set g gemini/gemini-2.5-flash".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(matches!(admin_ok, Reply::Text { .. }));

        let trusted_cli_ok = engine
            .execute(Request {
                qq: "user1".to_string(),
                trusted_cli: true,
                msg: "set cli_alias gemini/gemini-2.5-flash".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(matches!(trusted_cli_ok, Reply::Text { .. }));
    }
}
