#![allow(
    clippy::unwrap_used,
    reason = "deterministic fuzz test helpers use unwrap for concise assertions"
)]

use rb_core::dsl::parse;
use rb_core::i18n::Locale;
use rb_core::media::utf16_len;
use rb_core::{ActionButton, Request};
use rb_store::Db;

use crate::common::{
    CallbackLimit, build_card_suggestion_rows, lower_x_slash_command, rewrite_known_command_token,
    split_fenced_chunks, split_fenced_chunks_utf16,
};
use crate::discord::api::build_components;
use crate::discord::parse::{parse_interaction, parse_message};
use crate::discord::stream::split_discord_chunks;
use crate::discord::types::{DcCommandOption, DcInteraction, DcInteractionData, DcMessage, DcUser};
use crate::render::telegram::{
    markdown_to_telegram_html, split_telegram_chunks, telegram_html_to_plain,
};
use crate::telegram::parse::{message_has_at_mention, parse_update};
use crate::telegram::types::{TgChat, TgMessage, TgUser, Update};
use rb_engine::Engine;
use rb_infra::config::Config;
use rb_skills::{decode_callback_action, dispatch_message, lookup_trigger_for_message};
fn test_runtime() -> std::sync::Arc<rb_infra::Runtime> {
    rb_infra::test_support::test_runtime().unwrap()
}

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
    let lower = msg.to_ascii_lowercase();
    if lower.contains("http://") || lower.contains("https://") || lower.contains('$') {
        return false;
    }
    if let Some((skill, _, _)) = lookup_trigger_for_message(msg)
        && skill.io_kind() == rb_skills::IoKind::Network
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
            && let Some((skill, _, _)) = lookup_trigger_for_message(&inv.msg)
            && skill.io_kind() == rb_skills::IoKind::Network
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
            stopped_message_generation: None,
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
                    name: "input".to_string(),
                    value: Some(serde_json::Value::String(s.clone())),
                    focused: false,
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
                    let _ = dispatch_message(
                        &rt,
                        &inv,
                        &rb_store::UserPref::default(),
                        &inv.msg,
                        Locale::En,
                        1_700_000_000,
                    )
                    .await;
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
