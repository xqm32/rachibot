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
        .env_remove("RACHIBOT_API_TOKEN")
        .env_remove("ADMIN_USER_IDS")
        .env_remove("RATE_LIMIT_PER_MIN")
        .env_remove("RAILWAY_DEPLOYMENT_DRAINING_SECONDS")
        .env_remove("SHUTDOWN_TIMEOUT_SECS")
        .env_remove("DB_PATH")
        .env_remove("PORT")
        .env_remove("BIND_ADDR")
        .env_remove("TOKIO_WORKER_THREADS")
        .env_remove("OTEL_SDK_DISABLED")
        .env_remove("OTEL_TRACES_EXPORTER")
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
    assert!(
        ping_out.to_ascii_lowercase().contains("pong"),
        "expected pong in exec ping output, got: {ping_out}"
    );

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

#[cfg(unix)]
struct KillOnDrop(std::process::Child);

#[cfg(unix)]
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[cfg(unix)]
fn send_http_request(addr: &str, raw_req: &str) -> std::io::Result<String> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;

    let mut stream = TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(raw_req.as_bytes())?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(unix)]
#[test]
fn cli_serve_http_sse_and_sigterm_graceful_shutdown() {
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    let dir = TempDirGuard::new("rb-cli-serve-test");
    fs::create_dir_all(dir.path()).expect("create serve temp dir");
    let db_path = dir.path().join("serve.db");
    let db_arg = db_path.to_str().expect("utf-8 temp db path");
    let stderr_path = dir.path().join("serve.stderr");
    let stderr_file = fs::File::create(&stderr_path).expect("create serve stderr file");
    let read_stderr = || fs::read_to_string(&stderr_path).unwrap_or_default();

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    let addr = format!("127.0.0.1:{port}");

    let child = rachibot_cmd()
        .args(["serve", "--db-path", db_arg])
        .env("BIND_ADDR", &addr)
        .env("TOKIO_WORKER_THREADS", "2")
        .env("SHUTDOWN_TIMEOUT_SECS", "5")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::from(stderr_file))
        .spawn()
        .expect("spawn rachibot serve");
    let pid = child.id();
    let mut guard = KillOnDrop(child);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut ready = false;
    while Instant::now() < deadline {
        if let Ok(resp) = send_http_request(
            &addr,
            &format!("GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
        ) && resp.starts_with("HTTP/1.1 200")
        {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        ready,
        "rachibot serve did not become healthy at {addr}\nstderr:\n{}",
        read_stderr()
    );

    let readyz = send_http_request(
        &addr,
        &format!("GET /readyz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    )
    .expect("GET /readyz");
    assert!(
        readyz.starts_with("HTTP/1.1 200"),
        "unexpected /readyz: {readyz}\nstderr:\n{}",
        read_stderr()
    );

    let body = r#"{"msg":"ping","qq":"u1"}"#;
    let buffered = send_http_request(
        &addr,
        &format!(
            "POST / HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
    .expect("POST / buffered");
    assert!(
        buffered.starts_with("HTTP/1.1 200"),
        "unexpected POST /: {buffered}\nstderr:\n{}",
        read_stderr()
    );
    assert!(
        buffered.to_ascii_lowercase().contains("pong"),
        "expected pong in buffered reply: {buffered}\nstderr:\n{}",
        read_stderr()
    );

    let sse = send_http_request(
        &addr,
        &format!(
            "POST / HTTP/1.1\r\nHost: {addr}\r\nAccept: text/event-stream\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
    .expect("POST / SSE");
    assert!(
        sse.starts_with("HTTP/1.1 200"),
        "unexpected SSE: {sse}\nstderr:\n{}",
        read_stderr()
    );
    assert!(
        sse.to_ascii_lowercase().contains("text/event-stream"),
        "missing SSE content-type: {sse}\nstderr:\n{}",
        read_stderr()
    );
    assert!(
        sse.contains("event: done"),
        "missing event: done: {sse}\nstderr:\n{}",
        read_stderr()
    );

    let kill_status = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .expect("send SIGTERM");
    assert!(kill_status.success(), "kill -TERM failed: {kill_status}");

    let exit_deadline = Instant::now() + Duration::from_secs(6);
    let status = loop {
        if let Some(st) = guard.0.try_wait().expect("try_wait rachibot serve") {
            break st;
        }
        assert!(
            Instant::now() < exit_deadline,
            "rachibot serve did not exit within 6s after SIGTERM\nstderr:\n{}",
            read_stderr()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        status.success(),
        "unexpected exit status: {status}\nstderr:\n{}",
        read_stderr()
    );

    let wal_path = PathBuf::from(format!("{db_arg}-wal"));
    if wal_path.exists() {
        let wal_len = fs::metadata(&wal_path).expect("wal metadata").len();
        assert_eq!(wal_len, 0, "expected truncated WAL after graceful shutdown");
    }

    let doc_ok = rachibot_cmd()
        .args(["doctor", "--strict", "--integrity", "--db-path", db_arg])
        .output()
        .expect("run doctor after serve shutdown");
    assert!(
        doc_ok.status.success(),
        "doctor failed after SIGTERM: {}",
        String::from_utf8_lossy(&doc_ok.stderr)
    );

    // Post-SIGTERM telemetry flush persisted HTTP ping counts, and trusted CLI bypasses ADMIN_USER_IDS.
    let stats_out = rachibot_cmd()
        .args(["exec", "--db-path", db_arg, "--", "status #stats #raw"])
        .env("ADMIN_USER_IDS", "someone_else")
        .output()
        .expect("run exec status #stats #raw");
    assert!(
        stats_out.status.success(),
        "exec status #stats #raw failed: {}",
        String::from_utf8_lossy(&stats_out.stderr)
    );
    let rollup: serde_json::Value =
        serde_json::from_slice(&stats_out.stdout).expect("parse status stats json");
    assert_eq!(rollup["surfaces"]["http"], 2, "rollup: {rollup}");
    assert_eq!(rollup["skills"]["ping"], 2, "rollup: {rollup}");
    assert_eq!(rollup["outcomes"]["ok"], 2, "rollup: {rollup}");
}
