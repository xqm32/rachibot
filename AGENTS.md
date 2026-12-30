# AGENTS.md

Working guide for `rachibot` (Rust `edition = "2024"`, 7-crate workspace).

## Architecture: 7-Crate Acyclic DAG

Cargo enforces layering; cross-cutting invariants live in [`architecture.rs`](crates/rachibot/tests/architecture.rs):

```text
rb-core ──> rb-store ──> rb-infra ──> rb-skills ──> rb-engine ──> rb-edge ──> rachibot
```

- [`crates/core`](crates/core/src/lib.rs) (`rb-core`): zero-I/O ADTs, `APP_VERSION`/`APP_USER_AGENT`, safe `DomainError` (`Internal` + `with_diagnostic`), LL(1) DSL, `locale_text!`/`LocaleTable<T>`, `json_struct!`, UTC/Shanghai time, UTF-8 `str_ext` & `percent_decode`.
- [`crates/store`](crates/store/src/lib.rs) (`rb-store`): SQLite `STRICT` + `WITHOUT ROWID`, dual WAL handles, frozen `PRAGMA user_version` migrations (`SCHEMA_V1_FNV1A_64`), `plugin_kv`, `shutdown_checked`/`quick_check`.
- [`crates/infra`](crates/infra/src/lib.rs) (`rb-infra`): `Config` (`ADMIN_USER_IDS`, `BIND_ADDR`, `ShutdownBudget`, `Secret`), `logging.rs` (`install_panic_hook_once`), zero-PII `telemetry`, `task` (`catch_unwind_logged`, `spawn_blocking_traced`), `AsyncDb`, SSRF-guarded `HttpClients` & `http::tls`, S3/Memos/Aliyun/Card clients, AI providers, `test-support`.
- [`crates/skills`](crates/skills/src/lib.rs) (`rb-skills`): private slices (`collab`, `core`, `dev` incl. `tz`/`tls`, `gaming`, `geek`, `market`), `html.rs` (`html5gum`), zero `reqwest`/`rustls` dep. Hooks: `intercept_turn`, `enrich_inline_context`, `inspect_bare_context`, `complete_todo_callback`, `CallbackAction`.
  - Admin gates (`set`/`del`/rollback, `credits`/`balance`, `logs`/`log`, `status #stats`, `piovision force`, cross-user `vote #force`, unrecorded `/xm` Bearer) honor `ADMIN_USER_IDS` (`dc_<user_id>` on Discord) and local CLI; pair with `API_TOKEN` for HTTP `POST /`.
  - `links` blocks internal-network and Memos URLs and redacts logged URLs.
- [`crates/engine`](crates/engine/src/lib.rs) (`rb-engine`): `run_stream`/`execute`, `TurnStream` + `TurnOutcomeGuard`, `ExecutionPlan::{OpenCode, Standard}`, rate/dedup `Guards`, single-flight Memos `race.rs`, cancellation-safe `eval.rs`.
- [`crates/edge`](crates/edge/src/lib.rs) (`rb-edge`): 4-item public API (`lower_slash_command`, `spawn_shutdown_listener`, `serve`, `run_bot`); Axum+Hyper HTTP/SSE (`/healthz`, `/readyz`, graceful drain), QQ plain-text/`Accept: text/markdown`, Telegram (`sendMessageDraft`, `stopped_message_generation`, forward HTML), Discord (Gateway v10, user-installable commands, `allowed_mentions`).
- [`crates/rachibot`](crates/rachibot/src/main.rs) (`rachibot`): CLI (`serve`, `bot`, `exec`, `migrate`, `doctor [--strict] [--integrity]`), MiMalloc, bounded telemetry flush, CLI/integration/`syn` tests.

## Immutable Contracts

- **`OpenCode` Route Isolation**: `ExecutionPlan::OpenCode` short-circuits before skills (`help`, `todo`, `links`, `$TICKER`), `#prompt`, and `session_turns` reads/writes; preserves `/oc`, `$prefix` stripping, `#memo` / 90s Memos detach, and 1h timeout (14m on Discord without Memos).
- **Memos Wire Contract**: `POST /api/memos` (`{"state":"NORMAL","content":"...","visibility":"PUBLIC"}`), `PATCH /api/{clean}?updateMask=content`, `GET /api/{clean}`, public URL `"{base_url}/{clean}"`, `MEMO_PENDING`, 90s SSE detach `{"type":"detached","text":"<memo_url>"}`, `#memo` `"📝 {memo_url}\n\n"` preserving `TextFormat`, `/xm` raw `TextFormat::Plain`, and `POST /memos` → `404` MUST NOT change.

## Adding a Skill

1. Add a handler under `crates/skills/src/<category>/` returning `Result<SkillOutcome>` (`Pass` falls through).
2. Register one entry in `define_skills!` ([`registry.rs`](crates/skills/src/registry.rs)). Skills are explicit-only by default; declare `flags [...]`, optional `max_args: N`, and opt-in `conversational: true` only for prose matching. No changes needed outside `rb-skills`.

## Mechanical Invariants

1. **No Raw `&str[a..b]`**: `clippy::string_slice = "deny"`; suppressions forbidden by `architecture.rs`. Use `.get(..)`, `.split_at_checked(..)`, `.split_once(..)`, or `rb_core::str_ext`.
2. **Encapsulation**: `crates/skills/src/` never uses `http.trusted` or `reqwest`; `skills`/`edge` never emit arbitrary `"cmd:`/`"fcmd:` callbacks.
3. **Env Access**: `std::env::{var, var_os, vars, vars_os}` restricted to `infra/src/config.rs` (`disallowed_methods = "deny"`); `.env.example` parity checked by `architecture.rs`.
4. **Blocking, Panics & HTTP**: SQLite via `AsyncDb`; panics via `rb_infra::task::catch_unwind_logged`; `Client::builder`/`ClientBuilder::new` only in `infra/src/http/mod.rs` (`reqwest::Client::new` banned); no hardcoded `"rachibot/1."`/`"rachibot/3."` UA.
5. **Lints**: `unsafe_code = "forbid"`, `missing_debug_implementations = "warn"`, `allow_attributes_without_reason = "warn"`, `disallowed_methods = "deny"`, `unwrap_used = "deny"`, `expect_used = "deny"` (tests allowed via `clippy.toml`).
6. **`Cargo.lock`**: always pass `--locked`. Update dependencies explicitly.
7. **Tests**: reuse `rb_infra::test_support::{MockHttpServer, MockResponse, shared_http, runtime_with_config}`.

## Collaboration Protocol ([`docs/METHODOLOGY.md`](docs/METHODOLOGY.md))

1. Triage gate (Core Fit, Upstream Leverage, DAG Blast Radius, 80/20 alternative) before coding.
2. Wave 1 specialists → Wave 2 source-checking red team (`CONFIRMED-SEVERE`/`CONFIRMED-MINOR`/`DEBUNKED`) with deletion quota; no back-to-back code-only audits without runtime soak.
3. Small single-concern commits (~1–15 files).
4. Seam-parity tests (ephemeral TCP, `SIGTERM`, container smoke) for Hyper/Tokio/WAL/timeouts/signals/`Dockerfile`.
5. Public repo hygiene: zero secrets, private domains/IPs, internal URLs, or user IDs.

## Build Profiles & Verification

- `[profile.release]`: `opt-level = "s"`, `lto = false`, `codegen-units = 16`, `strip = true`.
- `[profile.dist]`: inherits `release` with `lto = "fat"`, `codegen-units = 1` (`--profile dist`).

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo clippy --workspace --lib --bins --locked -- -D warnings
cargo test --workspace --all-features --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features --locked
```
