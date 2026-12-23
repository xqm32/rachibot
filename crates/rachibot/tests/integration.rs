//! End-to-end integration tests for `OpenCode` route isolation, context re-enablement,
//! callback boundaries, and admin authorization.

#![allow(
    clippy::unwrap_used,
    reason = "integration test helpers use unwrap for concise assertions"
)]

use rb_core::i18n::Locale;
use rb_core::{Message, Part, Reply, Request, Role, SessionKey};
use rb_engine::Engine;
use rb_infra::config::{Config, Secret};
use rb_infra::test_support::{MockHttpServer, MockResponse};
use rb_skills::{CallbackAction, decode_callback_action};
use rb_store::{Db, EntryKind};
use smallvec::smallvec;

#[tokio::test]
async fn opencode_fast_path_bypasses_skills_prompt_enrichment_and_session_history() {
    let server = MockHttpServer::spawn_handler(|idx, req| {
        let sid = format!("oc_{}", idx / 4);
        match idx % 4 {
            0 => {
                assert!(req.request_line.starts_with("POST /api/session "));
                MockResponse::json(format!(r#"{{"id":"{sid}"}}"#))
            }
            1 => {
                assert!(req.path().contains("/prompt"));
                MockResponse::json("{}")
            }
            2 => {
                assert!(req.path().contains("/wait"));
                MockResponse::json("{}")
            }
            _ => {
                assert!(req.path().contains("/message"));
                MockResponse::json(r#"{"data":[{"content":[{"type":"text","text":"oc_reply"}]}]}"#)
            }
        }
    })
    .await
    .unwrap();

    let mut cfg = Config::default();
    cfg.providers.opencode_url = server.url().to_string();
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
    assert_eq!(help_oc, Reply::markdown("oc_reply"));

    // 3) `/oc #concise todo add x $NVDA` bypasses Todo skill, `#concise`, and `$NVDA` enrichment
    let todo_oc = engine
        .execute(Request {
            qq: "u_oc".to_string(),
            msg: "/oc #concise todo add x $NVDA".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(todo_oc, Reply::markdown("oc_reply"));

    let bodies: Vec<String> = server
        .requests()
        .into_iter()
        .filter(|r| r.path().contains("/prompt"))
        .map(|r| r.body)
        .collect();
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
    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ds_ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let server = MockHttpServer::spawn_sequence(vec![MockResponse::sse(sse)])
        .await
        .unwrap();

    let mut cfg = Config::default();
    cfg.providers.deepseek_base_url = server.url().to_string();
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
    assert_eq!(r1, Reply::markdown("ds_ok"));

    let r2 = engine
        .execute(Request {
            qq: "u_ctx".to_string(),
            msg: "/deepseek/deepseek-chat#context turn_with_context".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(r2, Reply::markdown("ds_ok"));

    let bodies: Vec<String> = server.requests().into_iter().map(|r| r.body).collect();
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
    assert_eq!(decode_callback_action("t:d:1"), None);

    let personal_ls = CallbackAction::TodoList {
        group_mode: false,
        owner: Some("u1".to_string()),
    };
    assert_eq!(
        personal_ls
            .clone()
            .into_verified_command("u1", Locale::En)
            .unwrap(),
        Some("todo".to_string())
    );
    assert_eq!(
        personal_ls
            .into_verified_command("u2", Locale::En)
            .unwrap_err()
            .kind(),
        rb_core::ErrorKind::Forbidden
    );

    let rollback_action = decode_callback_action("hr:1:prompt_a").unwrap();
    let rollback_cmd = rollback_action
        .into_verified_command("user1", Locale::En)
        .unwrap()
        .unwrap();
    assert_eq!(rollback_cmd, "history prompt_a rollback 1");

    let mut cfg = Config::default();
    cfg.server.admin_user_ids = vec!["admin1".to_string()];
    let engine = Engine::from_config(cfg, Db::open_in_memory().unwrap()).unwrap();

    let non_admin_rb_err = engine
        .execute(Request {
            qq: "user1".to_string(),
            msg: rollback_cmd,
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(non_admin_rb_err.kind(), rb_core::ErrorKind::Forbidden);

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
