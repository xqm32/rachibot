# AGENTS.md

Agent working guide for `rachibot` (Rust `edition = "2024"`, 7-crate workspace under `crates/`).

## Architecture: 7-Crate Acyclic DAG + Declarative Extension Host

Layering is enforced at compile time by Cargo, with remaining cross-cutting invariants tested in [`crates/rachibot/tests/architecture.rs`](crates/rachibot/tests/architecture.rs):

```text
rb-core ──> rb-store ──> rb-infra ──> rb-skills ──> rb-engine ──> rb-edge ──> rachibot
```

- **Workspace Crates**
  - [`crates/core`](crates/core/src/lib.rs) (`rb-core`): zero-I/O ADTs (`Request`, `Reply`, `TextFormat`, `TurnEvent`, `Target`, boxed `Part::File`/`InlineFile`, `SmallVec<[Part; 1]>`), LL(1) DSL parser, `locale_text!` / `LocaleTable<T>` i18n, `json_struct!`, HTML5 extractor, DST timezone calendar math, UTF-8 safe `str_ext` & `media::percent_decode`.
  - [`crates/store`](crates/store/src/lib.rs) (`rb-store`): embedded SQLite (`STRICT` + `WITHOUT ROWID`, dual WAL reader/writer handles, frozen `PRAGMA user_version` schema migrations pinned by `SCHEMA_V1_FNV1A_64`, coherent 30s `EntriesCache` returning `CacheLookup<T>`, `plugin_kv`). `read_conn` drops before `PRAGMA wal_checkpoint(TRUNCATE)`.
  - [`crates/infra`](crates/infra/src/lib.rs) (`rb-infra`): centralized `Config` (`config.rs`, `ADMIN_USER_IDS`, `BIND_ADDR`, shutdown/drain budgets, redacted `Secret`, `CapabilitySummary`), `AsyncDb` (`db.rs`), SSRF/DNS-guarded `HttpClients` (`public`/`trusted`/`github_api`), OTel traces (`otel.rs`), S3/Memos/Aliyun/Card clients, unified streaming AI providers (`providers/`), and `test-support` (`MockHttpServer`, `shared_http`).
  - [`crates/skills`](crates/skills/src/lib.rs) (`rb-skills`): vertical skill slices (`collab`, `core`, `dev`, `gaming`, `geek`, `market`) are private inside `lib.rs`. External callers (`rb-engine`, `rb-edge`) use the top-level hooks:
    1. `intercept_turn` — Stage-1 commands, pattern matches, and `#prompt` / Stage-2 tag enrichment
    2. `enrich_inline_context` — inline `$TICKER` market context injection
    3. `inspect_bare_context` — bare-invocation help hint for `#help` / bare contexts
    4. `complete_todo_callback` — button callback state mutation (`AsyncDb`), plus closed `CallbackAction::into_verified_command`
    - Admin mutations (`set`/`del`/rollback, `balance`/`logs`/`log`, cross-user `vote #force`) honor `ADMIN_USER_IDS` when configured and trusted local CLI invocations.
    - `links` intentionally does not fetch internal-network or Memos URLs.
  - [`crates/engine`](crates/engine/src/lib.rs) (`rb-engine`): streaming-first pipeline (`run_stream` / `execute`), `TurnStream`, typed `ExecutionPlan::{OpenCode, Standard}`, `RandomState`/`u64` rate/dedup `Guards` with RAII leases & GCRA/LRU bounds, single-flight Memos detach race (`race.rs`) with early `tx.closed()` abort, cancellation-safe evaluation (`eval.rs`).
  - [`crates/edge`](crates/edge/src/lib.rs) (`rb-edge`): Axum + Hyper HTTP/SSE with dual-stack `socket2` listener, `MAX_CONCURRENT_CONNS` backpressure & bounded graceful drain (`http/`), QQ plain-text vs `Accept: text/markdown` negotiation, Telegram (`telegram/`), Discord (`discord/` with `allowed_mentions` safety, image embeds, `SEND_TIMEOUT`, TCP keepalive), shared helpers (`common.rs`: `PreviewSink`, `drive_turn_stream`, `spawn_guarded`, `Backoff`, `render_card_or_suggestions`, `execute_callback_action`), and multi-surface formatters (`render/{mod,table,qq,discord,telegram}.rs`).
  - [`crates/rachibot`](crates/rachibot/src/main.rs) (`rachibot`): CLI entrypoint (`serve`, `bot`, `exec`, `migrate`, `doctor`), MiMalloc, integration & architecture tests.

- **`OpenCode` Route Isolation**
  - Explicit `ExecutionPlan::OpenCode` turns short-circuit BEFORE extension hooks: Stage-1/Stage-2 skills (`help`, `todo`, `links`, `$TICKER`), `#prompt` system instructions, and `session_turns` history loads/writes are bypassed.
  - Preserves empty alias inspection (`/oc`), configured `$prefix` stripping on `ref_text`, `#memo` / 90s Memos detach, and the 1-hour hard timeout (14 minutes on Discord interactions without Memos).

- **Memos Wire Contract (Immutable)**
  - `POST /api/memos` (`{"state":"NORMAL","content":"...","visibility":"PUBLIC"}`), `PATCH /api/{clean}?updateMask=content`, `GET /api/{clean}`, public URL `"{base_url}/{clean}"`, `MEMO_PENDING`, 90s SSE detach `{"type":"detached","text":"<memo_url>"}`, `#memo` `"📝 {memo_url}\n\n"` preserving `TextFormat`, `/xm` raw `TextFormat::Plain`, and `POST /memos` returning `404` MUST NOT change.

## Adding a Skill

1. Create a handler in the matching vertical slice submodule under `crates/skills/src/<category>/` returning `Result<SkillOutcome>` (`Pass` falls through).
2. Add one declarative entry to `define_skills!` in [`crates/skills/src/registry.rs`](crates/skills/src/registry.rs). No changes needed in `rb-engine`, `rb-edge`, or `rachibot`.

## Mechanical Invariants & Guardrails

1. **No Raw `&str[a..b]` Slicing**: `clippy::string_slice = "deny"` is enforced workspace-wide, and `#[allow(clippy::string_slice)]` is forbidden by `architecture.rs`. Use `.get(..)`, `.split_at_checked(..)`, `.split_once(..)`, or `rb_core::str_ext`.
2. **Acyclic Layering & Extension Encapsulation**: `crates/skills/src/` must never use `http.trusted`; `crates/skills/src/` and `crates/edge/src/` must never emit arbitrary `"cmd:` / `"fcmd:` callbacks.
3. **Centralized Environment Access**: `std::env::var` / `var_os` in production code is restricted to `crates/infra/src/config.rs` and `crates/infra/src/otel.rs`.
4. **Blocking & Async Safety**: run blocking SQLite work (via `AsyncDb`) cleanly off async executor threads; edge tasks and HTTP handlers must use `spawn_guarded` / `AssertUnwindSafe(...).catch_unwind()`.
5. **`Cargo.lock` Immutability**: always run Cargo with `--locked`. Never add dependencies without updating the lockfile explicitly.
6. **Tests**: reuse `rb_infra::test_support::{MockHttpServer, MockResponse, shared_http}` rather than ad-hoc `TcpListener` loops or fresh `HttpClients::new()` calls.

## Build Profiles & Verification Commands

- `[profile.release]`: `opt-level = "s"`, `lto = false`, `codegen-units = 16`, `strip = true` (fast Docker/Railway builds).
- `[profile.dist]`: inherits `release` with `lto = "fat"`, `codegen-units = 1` (`cargo build --profile dist --locked --bin rachibot` for smallest release binary).

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo test --doc --workspace --all-features --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features --locked
```
