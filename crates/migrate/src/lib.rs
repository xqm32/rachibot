//! Pure Redis `rb:v2:*` -> SQLite migration planner and executor.

mod import;
mod parse;

pub use import::{MigrationReport, build_snapshot, run_migration};
pub use parse::{MigrationRecord, ParsedV2Key, parse_v2_key};

use rb_core::Result;
use rb_store::Db;

/// SQLite `meta` key recording that a live Redis -> SQLite migration completed.
pub const MIGRATED_META_KEY: &str = "migrated_from_redis";

/// Returns `true` if `db` already carries [`MIGRATED_META_KEY`].
pub fn is_already_migrated(db: &Db) -> Result<bool> {
    Ok(db.meta().get(MIGRATED_META_KEY)?.is_some())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use rb_core::{Locale, MAX_HISTORY_TEXT_BYTES, Message, Part, Role};
    use rb_store::EntryKind;

    use super::*;
    use crate::parse::parse_legacy_usage;

    #[test]
    fn parse_all_v2_keys() {
        assert_eq!(parse_v2_key("rb:v2:meta"), ParsedV2Key::Meta);
        assert_eq!(
            parse_v2_key("rb:v2:alias:default"),
            ParsedV2Key::Entry {
                kind: EntryKind::Alias,
                name: "default".to_string()
            }
        );
        assert_eq!(
            parse_v2_key("rb:v2:audit:prompt:concise"),
            ParsedV2Key::Audit {
                kind: EntryKind::Prompt,
                name: "concise".to_string()
            }
        );
        assert_eq!(
            parse_v2_key("rb:v2:pref:123:global"),
            ParsedV2Key::Pref {
                qq: "123".to_string(),
                scope: "global".to_string()
            }
        );
        assert_eq!(
            parse_v2_key("rb:v2:ctx:123:g:456"),
            ParsedV2Key::Context {
                qq: "123".to_string(),
                grp: "g:456".to_string()
            }
        );
        assert_eq!(
            parse_v2_key("rb:v2:vote:grp1"),
            ParsedV2Key::Vote {
                scope: "grp1".to_string()
            }
        );
        assert_eq!(
            parse_v2_key("rb:v2:quote:grp1"),
            ParsedV2Key::Quote {
                scope: "grp1".to_string()
            }
        );
        assert_eq!(
            parse_v2_key("rb:v2:logs:grp1"),
            ParsedV2Key::LogsCache {
                scope: "grp1".to_string()
            }
        );
        assert_eq!(
            parse_v2_key("legacy:foo"),
            ParsedV2Key::Unknown("legacy:foo".to_string())
        );
    }

    #[test]
    fn full_snapshot_import_and_caps() {
        let mut quote_fields = HashMap::new();
        quote_fields.insert("_seq".to_string(), "105".to_string());
        for i in 1..=105 {
            quote_fields.insert(i.to_string(), format!(r#"{{"id":{i}}}"#));
        }

        let big_msg = serde_json::to_string(&vec![Message {
            role: Role::User,
            parts: [
                Part::Text(Arc::from("x".repeat(12_000))),
                Part::File {
                    url: "https://a.com/x.png".to_string(),
                    media_type: "image/png".to_string(),
                },
            ]
            .into_iter()
            .collect(),
        }])
        .unwrap();

        let records = vec![
            MigrationRecord::Meta(HashMap::from([("version".to_string(), "2".to_string())])),
            MigrationRecord::Entry {
                kind: EntryKind::Alias,
                name: "g".to_string(),
                value: "gemini/gemini-2.5-flash".to_string(),
            },
            MigrationRecord::Audit {
                kind: EntryKind::Alias,
                name: "g".to_string(),
                items: (0..50).map(|i| format!(r#"{{"v":{i}}}"#)).collect(),
            },
            MigrationRecord::Pref {
                qq: "u1".to_string(),
                scope: "global".to_string(),
                fields: HashMap::from([
                    ("lang".to_string(), "en".to_string()),
                    ("context".to_string(), "true".to_string()),
                    ("length".to_string(), "12".to_string()),
                ]),
            },
            MigrationRecord::Context {
                qq: "u1".to_string(),
                grp: "g1".to_string(),
                items: vec![big_msg; 45],
                ttl_secs: Some(3600),
            },
            MigrationRecord::Usage {
                qq: "u1".to_string(),
                grp: "g1".to_string(),
                fields: HashMap::from([
                    ("last".to_string(), r#"{"total_tokens":42}"#.to_string()),
                    ("total_calls".to_string(), "3".to_string()),
                    ("total_in".to_string(), "20".to_string()),
                    ("total_out".to_string(), "22".to_string()),
                ]),
                ttl_secs: Some(7200),
            },
            MigrationRecord::Todo {
                scope: "u1".to_string(),
                board_json: r#"{"nextId":1,"items":[]}"#.to_string(),
            },
            MigrationRecord::Vote {
                scope: "g1".to_string(),
                fields: HashMap::from([
                    ("_meta".to_string(), r#"{"topic":"Lunch"}"#.to_string()),
                    ("v:u1".to_string(), "0".to_string()),
                ]),
                ttl_secs: Some(1800),
            },
            MigrationRecord::Quote {
                scope: "g1".to_string(),
                fields: quote_fields,
            },
            MigrationRecord::Watch {
                qq: "u1".to_string(),
                symbols_json: r#"["NVDA"]"#.to_string(),
            },
            MigrationRecord::LogsCache {
                scope: "g1".to_string(),
                value: "cached".to_string(),
                ttl_secs: Some(600),
            },
            MigrationRecord::Unknown("rb:v2:something_weird".to_string()),
        ];

        // Dry-run touches no DB
        let dry = run_migration(None, records.clone(), true, false, 1000).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.migrated_keys, 11);
        assert_eq!(dry.unmatched, vec!["rb:v2:something_weird"]);

        // Live import
        let db = Db::open_in_memory().unwrap();
        let live = run_migration(Some(&db), records, false, false, 1000).unwrap();
        let stats = live.import_stats.as_ref().unwrap();
        assert_eq!(stats.revisions, 42);
        assert_eq!(stats.session_turns, 42);
        assert_eq!(stats.plugin_kv, 106); // 1 todo + 2 vote + 101 quote (_seq + 100) + 1 watch + 1 logs

        let sess = rb_core::SessionKey {
            qq: "u1",
            group: "g1",
        };
        let ctx = db.sessions().load_context(sess, 42, 1500).unwrap();
        assert_eq!(ctx.len(), 42);
        match &ctx[0].parts[0] {
            Part::Text(t) => assert_eq!(t.len(), MAX_HISTORY_TEXT_BYTES),
            other => panic!("unexpected part {other:?}"),
        }
        assert_eq!(
            db.entries().revisions(EntryKind::Alias, "g").unwrap().len(),
            42
        );
        assert_eq!(
            db.raw_namespace("quote")
                .list_scope("g1", 1200)
                .unwrap()
                .len(),
            101
        );
        assert_eq!(
            db.prefs()
                .effective(rb_core::SessionKey {
                    qq: "u1",
                    group: ""
                })
                .unwrap()
                .lang,
            Some(Locale::En)
        );
        assert_eq!(
            db.raw_namespace("todo")
                .get("u1", "board", 1200)
                .unwrap()
                .as_deref(),
            Some(r#"{"nextId":1,"items":[]}"#)
        );
        assert_eq!(
            db.raw_namespace("watch")
                .get("u1", "symbols", 1200)
                .unwrap()
                .as_deref(),
            Some(r#"["NVDA"]"#)
        );
        assert_eq!(
            db.raw_namespace("logs")
                .get("g1", "latest", 1200)
                .unwrap()
                .as_deref(),
            Some("cached")
        );
        assert!(is_already_migrated(&db).unwrap());
        assert_eq!(
            db.meta().get(MIGRATED_META_KEY).unwrap().as_deref(),
            Some("1000")
        );
    }

    #[test]
    fn skip_if_migrated_idempotency() {
        let db = Db::open_in_memory().unwrap();
        assert!(!is_already_migrated(&db).unwrap());
        run_migration(Some(&db), Vec::new(), false, false, 4242).unwrap();
        assert!(is_already_migrated(&db).unwrap());
        assert_eq!(
            db.meta().get(MIGRATED_META_KEY).unwrap().as_deref(),
            Some("4242")
        );

        let mut fields = HashMap::new();
        fields.insert(
            "last".to_string(),
            r#"{"model":"gpt-4o","prompt_tokens":120,"completion_tokens":45}"#.to_string(),
        );
        let legacy = parse_legacy_usage(&fields, 5000);
        assert_eq!(legacy.last_model, "gpt-4o");
        assert_eq!(legacy.last_in, 120);
        assert_eq!(legacy.last_out, 45);
        assert_eq!(legacy.last_total, 165);
    }
}
