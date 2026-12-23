//! End-to-end CLI integration tests exercising the compiled `rachibot` binary.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use rb_store::LATEST_SCHEMA_VERSION;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{nanos}-{id}"));
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rachibot_cmd() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rachibot"));
    cmd.env_remove("BOT_TOKEN")
        .env_remove("DISCORD_BOT_TOKEN")
        .env_remove("API_TOKEN")
        .env_remove("ADMIN_USER_IDS")
        .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT");
    cmd
}

#[test]
fn cli_migrate_doctor_exec_and_future_schema_guard() {
    let dir = TempDirGuard::new("rb-cli-test");
    let db_path = dir.path().join("cli.db");
    let db_arg = db_path.to_str().expect("utf-8 temp db path");

    // 1. doctor --strict fails when DB does not exist yet.
    let missing = rachibot_cmd()
        .args(["doctor", "--strict", "--db-path", db_arg])
        .output()
        .expect("run doctor --strict on missing db");
    assert!(!missing.status.success());

    // 2. migrate initializes latest schema.
    let migrated = rachibot_cmd()
        .args(["migrate", "--db-path", db_arg])
        .output()
        .expect("run migrate");
    assert!(
        migrated.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&migrated.stderr)
    );
    let migrate_out = String::from_utf8_lossy(&migrated.stdout);
    assert!(migrate_out.contains(&format!("v{LATEST_SCHEMA_VERSION}")));

    // 3. doctor --json --strict --integrity succeeds and reports integrity_ok: true.
    let doc_ok = rachibot_cmd()
        .args([
            "doctor",
            "--json",
            "--strict",
            "--integrity",
            "--db-path",
            db_arg,
        ])
        .output()
        .expect("run doctor --json --strict --integrity");
    assert!(
        doc_ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&doc_ok.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&doc_ok.stdout).expect("parse doctor json");
    assert_eq!(report["healthy"], true);
    assert_eq!(report["integrity_ok"], true);
    assert_eq!(report["schema_version"], LATEST_SCHEMA_VERSION);

    // 4. exec -- /x ping works locally against migrated DB.
    let ping = rachibot_cmd()
        .args(["exec", "--db-path", db_arg, "--", "/x", "ping"])
        .output()
        .expect("run exec ping");
    assert!(
        ping.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ping.stderr)
    );
    let ping_out = String::from_utf8_lossy(&ping.stdout);
    assert_ne!(ping_out.trim(), "");

    // 5. doctor rejects databases whose PRAGMA user_version exceeds binary schema version.
    {
        let mut bytes = fs::read(&db_path).expect("read migrated db");
        assert!(bytes.len() >= 100, "sqlite header too short");
        let future_ver = LATEST_SCHEMA_VERSION + 5;
        bytes[60..64].copy_from_slice(&future_ver.to_be_bytes());
        fs::write(&db_path, bytes).expect("write future schema header");
    }
    let future = rachibot_cmd()
        .args(["doctor", "--json", "--db-path", db_arg])
        .output()
        .expect("run doctor on future schema");
    assert!(!future.status.success());
    let fut_report: serde_json::Value =
        serde_json::from_slice(&future.stdout).expect("parse future doctor json");
    assert_eq!(fut_report["healthy"], false);
    assert!(
        fut_report["error"]
            .as_str()
            .is_some_and(|s| s.contains("newer than binary"))
    );
}
