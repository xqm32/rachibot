# AGENTS.md

Agent working guide for `rachibot` (Rust `edition = "2024"`, 7-crate workspace under `crates/`).

## Architecture: 7-Crate Acyclic DAG + Declarative Extension Host

Layering is enforced at compile time by Cargo, with remaining cross-cutting invariants tested in [`crates/rachibot/tests/architecture.rs`](crates/rachibot/tests/architecture.rs):

```text
rb-core ──> rb-store ──> rb-infra ──> rb-skills ──> rb-engine ──> rb-edge ──> rachibot
```

- **Workspace Crates**
  - [`crates/core`](crates/core/src/lib.rs) (`rb-core`): zero-I/O ADTs (`Request`, `Reply`, `TextFormat`, `TurnEvent`, `Target`, boxed `Part::File`/`InlineFile`, `SmallVec<[Part; 1]>`), `APP_VERSION`, `APP_USER_AGENT`, `panic_payload_message`, safe-by-default `DomainError` redaction (`ErrorKind::Internal` + separate diagnostic channel via `with_diagnostic`/`with_source`/`has_diagnostic`), LL(1) DSL parser, `locale_text!` / `LocaleTable<T>` i18n, `json_struct!`, HTML5 extractor, DST timezone calendar math, UTF-8 safe `str_ext` & `media::percent_decode`.
  - [`crates/store`](crates/store/src/lib.rs) (`rb-store`): embedded SQLite (`STRICT` + `WITHOUT ROWID`, dual WAL reader/writer handles, frozen `PRAGMA user_version` schema migrations pinned by `SCHEMA_V1_FNV1A_64`, coherent 30s `EntriesCache` returning `CacheLookup<T>`, `plugin_kv`). `read_conn` drops before `PRAGMA optimize = 0x10012;` + `PRAGMA wal_checkpoint(TRUNCATE)` (`Db::shutdown_checked`, `Db::quick_check`).
  - [`crates/infra`](crates/infra/src/lib.rs) (`rb-infra`): centralized `Config` (`config.rs`, `ADMIN_USER_IDS`, `BIND_ADDR`, `ShutdownBudget`, redacted `Secret`/`SecretBytes`, hazard warnings, `CapabilitySummary`), `telemetry` (`UsageTelemetry` daily zero-PII rollups serialized with `io_lock`), `task` (`catch_unwind_logged`, `spawn_blocking_traced`), `AsyncDb` (`db.rs`), SSRF/DNS-guarded `HttpClients` (`public`/`trusted`/`github_api`, `public_fetch_page`, `get_github_json`) & `http::tls` (`inspect_public_tls`), OTel traces (`otel.rs`: `install_panic_hook_once`, `shutdown_with_timeout`), S3/Memos/Aliyun/Card clients, unified streaming AI providers (`providers/`), and `test-support` (`MockHttpServer`, `MockResponse`, `shared_http`, `runtime_with_config`).
  - [`crates/skills`](crates/skills/src/lib.rs) (`rb-skills`): zero direct `reqwest`/`rustls` dependency (uses `rb_infra::HttpClients` public helpers & `http::tls`); vertical skill slices (`collab`, `core`, `dev`, `gaming`, `geek`, `market`) are private inside `lib.rs` (including `gaming::logs` and `dev::tls`). External callers (`rb-engine`, `rb-edge`) use the top-level hooks:
    1. `intercept_turn` — Stage-1 commands, pattern matches, and `#prompt` / Stage-2 tag enrichment
    2. `enrich_inline_context` — inline `$TICKER` market context injection
    3. `inspect_bare_context` — bare-invocation help hint for `#help` / bare contexts
    4. `complete_todo_callback` — button callback state mutation (`AsyncDb`), plus closed `CallbackAction::into_verified_command`
    - Admin-gated operations (`set`/`del`/rollback, `credits`/`balance`, `logs`/`log`, `status #stats`, `piovision force`, cross-user `vote #force`, and Bearer auth on unrecorded `/xm` polling) honor `ADMIN_USER_IDS` when configured (Discord uses `dc_<user_id>`) and trusted local CLI invocations; pair with `API_TOKEN` when exposing HTTP `POST /`.
    - `links` intentionally does not fetch internal-network or Memos URLs and redacts URLs in logs.
  - [`crates/engine`](crates/engine/src/lib.rs) (`rb-engine`): streaming-first pipeline (`run_stream` / `execute`), `TurnStream` with RAII `TurnOutcomeGuard`, typed `ExecutionPlan::{OpenCode, Standard}`, `RandomState`/`u64` rate/dedup `Guards` with RAII leases & GCRA/LRU bounds, `list_aliases`/`list_prompts` helpers, single-flight Memos detach race (`race.rs`) with early `tx.closed()` abort and config-derived shutdown patch budget, cancellation-safe evaluation (`eval.rs`).
  - [`crates/edge`](crates/edge/src/lib.rs) (`rb-edge`): Axum + Hyper HTTP/SSE with dual-stack `socket2` listener, `/healthz` (liveness) & `/readyz` (readiness), sanitized `x-request-id`, `MAX_CONCURRENT_CONNS` backpressure & bounded graceful drain (`http/`), QQ plain-text vs `Accept: text/markdown` negotiation, Telegram (`telegram/`: native `sendMessageDraft` with fallback & `stopped_message_generation` cancel, `👀` reactions, ephemeral-or-fallback `/start`), Discord (`discord/`: `allowed_mentions` safety, user-installable commands with 400 fallback, context menus, local autocomplete, image embeds, `SEND_TIMEOUT`, TCP keepalive, config-derived close timeout), shared helpers (`common.rs`: `PreviewSink`, `drive_turn_stream`, `spawn_guarded`, `safe_user_error`, `Backoff`, `render_card_or_suggestions`, `execute_callback_action`, semantic button styles), and multi-surface formatters (`render/{mod,table,qq,discord,telegram}.rs`).
  - [`crates/rachibot`](crates/rachibot/src/main.rs) (`rachibot`): CLI entrypoint (`serve`, `bot`, `exec`, `migrate`, `doctor [--strict] [--integrity]`), MiMalloc, bounded post-drain telemetry flush, CLI/integration/`syn` AST architecture tests (plus `.github/scripts/container-smoke.sh` and `mise run canary`).

- **`OpenCode` Route Isolation**
  - Explicit `ExecutionPlan::OpenCode` turns short-circuit BEFORE extension hooks: Stage-1/Stage-2 skills (`help`, `todo`, `links`, `$TICKER`), `#prompt` system instructions, and `session_turns` history loads/writes are bypassed.
  - Preserves empty alias inspection (`/oc`), configured `$prefix` stripping on `ref_text`, `#memo` / 90s Memos detach, and the 1-hour hard timeout (14 minutes on Discord interactions without Memos).

- **Memos Wire Contract (Immutable)**
  - `POST /api/memos` (`{"state":"NORMAL","content":"...","visibility":"PUBLIC"}`), `PATCH /api/{clean}?updateMask=content`, `GET /api/{clean}`, public URL `"{base_url}/{clean}"`, `MEMO_PENDING`, 90s SSE detach `{"type":"detached","text":"<memo_url>"}`, `#memo` `"📝 {memo_url}\n\n"` preserving `TextFormat`, `/xm` raw `TextFormat::Plain`, and `POST /memos` returning `404` MUST NOT change.

## Adding a Skill

1. Create a handler in the matching vertical slice submodule under `crates/skills/src/<category>/` returning `Result<SkillOutcome>` (`Pass` falls through).
2. Add one declarative entry to `define_skills!` in [`crates/skills/src/registry.rs`](crates/skills/src/registry.rs), declaring supported `flags [...]` and `explicit_only: true` when the skill should not match conversational prose. No changes needed in `rb-engine`, `rb-edge`, or `rachibot`.

## Mechanical Invariants & Guardrails

1. **No Raw `&str[a..b]` Slicing**: `clippy::string_slice = "deny"` is enforced workspace-wide, and `allow`/`expect` suppressions of `clippy::string_slice` are forbidden by `architecture.rs`. Use `.get(..)`, `.split_at_checked(..)`, `.split_once(..)`, or `rb_core::str_ext`.
2. **Acyclic Layering & Extension Encapsulation**: `crates/skills/src/` must never use `http.trusted` or depend on `reqwest`; `crates/skills/src/` and `crates/edge/src/` must never emit arbitrary `"cmd:` / `"fcmd:` callbacks.
3. **Centralized Environment Access & `.env.example` Parity**: `std::env::{var, var_os, vars, vars_os}` in production code is restricted strictly to `crates/infra/src/config.rs` via `clippy.toml` (`disallowed_methods = "deny"`), and `architecture.rs` forbids suppressing `clippy::disallowed_methods` outside `config.rs` and verifies every queried `UPPER_SNAKE_CASE` env var is documented in `.env.example`.
4. **Blocking, Panic & HTTP Client Safety**: run blocking SQLite work via `AsyncDb` (`spawn_blocking_traced`); route panic containment through `rb_infra::task::catch_unwind_logged` (no raw `.catch_unwind()` outside `crates/infra/src/task.rs`); centralize `Client::builder` / `ClientBuilder::new` in `crates/infra/src/http/mod.rs` and ban `reqwest::Client::new` via `clippy.toml`; never hardcode `"rachibot/1."` / `"rachibot/3."` User-Agent strings.
5. **Lint Discipline**: `unsafe_code = "forbid"`, `missing_debug_implementations = "warn"`, `allow_attributes_without_reason = "warn"`, `disallowed_{methods,types,fields,macros} = "deny"`, `unwrap_used = "deny"`, `expect_used = "deny"` (tests permitted via `clippy.toml`).
6. **`Cargo.lock` Immutability**: always run Cargo with `--locked`. Never add dependencies without updating the lockfile explicitly.
7. **Tests**: reuse `rb_infra::test_support::{MockHttpServer, MockResponse, shared_http, runtime_with_config}` rather than ad-hoc `TcpListener` loops or fresh `HttpClients::new()` calls.

## Agent-Led Development & Collaboration Protocol

See [`docs/METHODOLOGY.md`](docs/METHODOLOGY.md) for the full playbook distilled from past refactors and red-team reviews. Summary of rules:

1. **Requirement Triage Gate**: Before coding a new request, check Core Fit (Tier 1/2/3 matrix), Upstream Leverage, Blast Radius across the 7-crate DAG, and whether a simpler 80/20 design exists; push back with trade-offs when a change harms elegance.
2. **Multi-Agent + Red-Team Loop (with Deletion Quota)**: Use Wave 1 specialists → Wave 2 adversarial source-checking challengers (`CONFIRMED-SEVERE` / `CONFIRMED-MINOR` / `DEBUNKED`), explicitly identify deletions/simplifications, and avoid back-to-back code-only audit sweeps without runtime soak.
3. **Small Reversible Commits**: Keep commits single-concern (~1–15 files) rather than bundling unrelated 40–120 file sweeps.
4. **Seam-Parity Testing**: Verify real boundaries (ephemeral TCP, compiled `rachibot serve` + `SIGTERM`, container smoke) whenever touching Hyper, Tokio runtime settings, SQLite WAL shutdown, `http.public` timeouts, signals, or `Dockerfile`.
5. **Public Issue Hygiene**: `xqm32/rachibot` is public — never put secrets, private domains/IPs, internal URLs, user IDs, or personal operational data in Issues, PRs, commits, or docs.

## Build Profiles & Verification Commands

- `[profile.release]`: `opt-level = "s"`, `lto = false`, `codegen-units = 16`, `strip = true` (fast Docker/Railway builds).
- `[profile.dist]`: inherits `release` with `lto = "fat"`, `codegen-units = 1` (`cargo build --profile dist --locked --bin rachibot` for smallest release binary).

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo clippy --workspace --lib --bins --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo test --doc --workspace --all-features --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features --locked
```
