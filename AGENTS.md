# AGENTS.md

Agent working guide for `rachibot` (Rust `edition = "2024"`, workspace under `crates/`).

## Architecture: Core Microkernel + Declarative Extension Slices

Dependencies follow a strictly acyclic DAG enforced at test time by [`architecture_tests`](crates/app/src/lib.rs):

```text
rb-core ──> rb-store ──> infra ──> skills (extensions) ──> engine ──> edge (+ main CLI)
                                 └──────────────────────────^
                                 (ONLY via the 4 top-level crate::skills hooks)
```

- **Core Microkernel**
  - [`crates/core`](crates/core/src/lib.rs) (`rb-core`): zero-I/O ADTs (`Request`, `Reply`, `TurnEvent`, `Target`), LL(1) DSL parser, localized `LocaleTable<T>` errors, HTML5 extractor, DST timezone calendar math, UTF-8 safe `str_ext`.
  - [`crates/store`](crates/store/src/lib.rs) (`rb-store`): embedded SQLite (`STRICT` + `WITHOUT ROWID`, dual WAL reader/writer pools, transactional `PRAGMA user_version` schema migrations, `plugin_kv`).
  - [`crates/app/src/config.rs`](crates/app/src/config.rs): centralized environment parsing (`Config`, `ADMIN_USER_IDS`, `BIND_ADDR`, shutdown/drain budgets, redacted `Secret`, `CapabilitySummary`).
  - [`crates/app/src/infra`](crates/app/src/infra/mod.rs): `AsyncDb` (`infra/db.rs`) concurrency-gated `spawn_blocking` SQLite bridge, SSRF/DNS-guarded `HttpClients` (`public`/`trusted`/`github_api`), persistent callback HMAC signing, S3/Memos/Aliyun/Card clients, unified streaming AI providers (`transport.rs`, `gemini/`, `deepseek/`, `openrouter/`, `opencode.rs`).
  - [`crates/app/src/engine`](crates/app/src/engine/mod.rs): single streaming-first pipeline (`run_stream` / `execute`), typed `ExecutionPlan::{OpenCode, Standard}`, SHA-256 rate/dedup `Guards`, single-flight Memos detach race (`race.rs`) tracked by `ActiveMemoJobs`, cancellation-safe evaluation (`eval.rs`).
  - [`crates/app/src/edge`](crates/app/src/edge/mod.rs): Axum + Hyper HTTP/SSE with dual-stack `socket2` listener & bounded graceful drain (`http/`), Telegram (`telegram/`), Discord (`discord/`), shared command lowering & chunking (`common.rs`), and `catch_unwind` task/middleware panic containment.

- **Declarative Extension Host (`crate::skills`)**
  - Vertical skill submodules (`collab`, `core`, `dev`, `gaming`, `geek`, `market`) are private inside [`crates/app/src/skills/mod.rs`](crates/app/src/skills/mod.rs).
  - Admin mutations (`set`/`del`/rollback, `balance`/`logs`/`log`, cross-user `vote #force`) honor `ADMIN_USER_IDS` when configured and trusted local CLI invocations.
  - External callers (`engine/`, `edge/`) interact with extensions ONLY through [`crates/app/src/skills/mod.rs`](crates/app/src/skills/mod.rs):
    1. `intercept_turn` — Stage-1 commands, pattern matches, and `#prompt` / Stage-2 tag enrichment
    2. `enrich_inline_context` — inline `$TICKER` market context injection
    3. `inspect_bare_context` — bare-invocation help hint for `#help` / bare contexts
    4. `complete_todo_callback` — HMAC-verified button callback state mutation (`AsyncDb`), plus closed `CallbackAction::into_verified_command`

- **`OpenCode` Route Isolation**
  - Explicit `ExecutionPlan::OpenCode` turns short-circuit BEFORE extension hooks: Stage-1/Stage-2 skills (`help`, `todo`, `links`, `$TICKER`), `#prompt` system instructions, and `session_turns` history loads/writes are bypassed.
  - Preserves empty alias inspection (`/oc`), configured `$prefix` stripping on `ref_text`, `#memo` / 90s Memos detach, and the 1-hour hard timeout (14 minutes on Discord interactions without Memos).

## Adding a Skill

1. Create a handler in the matching vertical slice submodule under `crates/app/src/skills/<category>/` returning `Result<SkillOutcome>` (`Pass` falls through).
2. Add one declarative entry to `define_skills!` in [`crates/app/src/skills/registry.rs`](crates/app/src/skills/registry.rs). No changes needed in `engine/`, `edge/`, or `main.rs`.

## Mechanical Invariants & Guardrails

1. **No Raw `&str[a..b]` Slicing**: `clippy::string_slice = "deny"` is enforced workspace-wide, and `#[allow(clippy::string_slice)]` is forbidden by `architecture_tests`. Use `.get(..)`, `.split_at_checked(..)`, `.split_once(..)`, or `rb_core::str_ext`.
2. **Acyclic Layering & Extension Encapsulation**: `engine/` and `edge/` must never import `skills::{collab, core, dev, gaming, geek, market}` or delivery crates in lower layers; `skills/` (outside `skills/context.rs`) must never use `.http.trusted`; `skills/` and `edge/` must never emit arbitrary `"cmd:` / `"fcmd:` callbacks (`architecture_tests` fails on violations).
3. **Centralized Environment Access**: `std::env::var` / `var_os` in production code is restricted to `config.rs` and `infra/otel.rs`.
4. **Blocking & Async Safety**: run blocking SQLite work (via `AsyncDb`) and CPU post-processors cleanly off async executor threads; edge tasks and HTTP handlers must be wrapped in `AssertUnwindSafe(...).catch_unwind()`.
5. **`Cargo.lock` Immutability**: always run Cargo with `--locked`. Never add dependencies without updating the lockfile explicitly.

## Build Profiles & Verification Commands

- `[profile.release]`: `opt-level = "s"`, `lto = "thin"`, `codegen-units = 16`, `strip = true` (fast Docker/Railway builds).
- `[profile.dist]`: inherits `release` with `lto = "fat"`, `codegen-units = 1` (`cargo build --profile dist --locked -p rachibot` for smallest release binary).

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo test --doc --workspace --all-features --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
```
