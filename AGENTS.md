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
  - [`crates/app/src/config.rs`](crates/app/src/config.rs): centralized environment parsing (`Config`, redacted `Secret`, `CapabilitySummary`).
  - [`crates/app/src/infra`](crates/app/src/infra/mod.rs): SSRF/DNS-guarded `HttpClients`, S3/Memos/Aliyun/Card clients, unified streaming AI providers (`transport.rs`, `gemini/`, `deepseek/`, `openrouter/`, `opencode.rs`).
  - [`crates/app/src/engine`](crates/app/src/engine/mod.rs): single streaming-first pipeline (`run_stream` / `execute`), typed `ExecutionPlan::{OpenCode, Standard}`, rate/dedup `Guards`, single-flight Memos detach race (`race.rs`), cancellation-safe evaluation (`eval.rs`).
  - [`crates/app/src/edge`](crates/app/src/edge/mod.rs): Axum HTTP/SSE (`http/`), Telegram (`telegram/`), Discord (`discord/`), shared command lowering & chunking (`common.rs`), and `catch_unwind` task/middleware panic containment.

- **Declarative Extension Host (`crate::skills`)**
  - Vertical skill submodules (`collab`, `core`, `dev`, `gaming`, `geek`, `market`) are private inside [`crates/app/src/skills/mod.rs`](crates/app/src/skills/mod.rs).
  - External callers (`engine/`, `edge/`) interact with extensions ONLY through [`crates/app/src/skills/mod.rs`](crates/app/src/skills/mod.rs):
    1. `intercept_turn` — Stage-1 commands, pattern matches, and `#prompt` / Stage-2 tag enrichment
    2. `enrich_inline_context` — inline `$TICKER` market context injection
    3. `inspect_bare_context` — bare-invocation help hint for `#help` / bare contexts
    4. `complete_todo_callback` — button callback state mutation (`spawn_blocking`)

- **`OpenCode` Route Isolation**
  - Explicit `ExecutionPlan::OpenCode` turns short-circuit BEFORE extension hooks: Stage-1/Stage-2 skills (`help`, `todo`, `links`, `$TICKER`), `#prompt` system instructions, and `session_turns` history loads/writes are bypassed.
  - Preserves empty alias inspection (`/oc`), configured `$prefix` stripping on `ref_text`, `#memo` / 90s Memos detach, and the 1-hour hard timeout (14 minutes on Discord interactions without Memos).

## Adding a Skill

1. Create a handler in the matching vertical slice submodule under `crates/app/src/skills/<category>/` returning `Result<SkillOutcome>` (`Pass` falls through).
2. Add one declarative entry to `define_skills!` in [`crates/app/src/skills/registry.rs`](crates/app/src/skills/registry.rs). No changes needed in `engine/`, `edge/`, or `main.rs`.

## Mechanical Invariants & Guardrails

1. **No Raw `&str[a..b]` Slicing**: `clippy::string_slice = "deny"` is enforced workspace-wide, and `#[allow(clippy::string_slice)]` is forbidden by `architecture_tests`. Use `.get(..)`, `.split_at_checked(..)`, `.split_once(..)`, or `rb_core::str_ext`.
2. **Acyclic Layering & Extension Encapsulation**: `engine/` and `edge/` must never import `skills::{collab, core, dev, gaming, geek, market}` or delivery crates in lower layers (`architecture_tests` fails on violations).
3. **Centralized Environment Access**: `std::env::var` / `var_os` in production code is restricted to `config.rs` and `infra/otel.rs`.
4. **Blocking & Async Safety**: run blocking SQLite work and CPU post-processors inside `tokio::task::spawn_blocking`; edge tasks and HTTP handlers must be wrapped in `AssertUnwindSafe(...).catch_unwind()`.
5. **`Cargo.lock` Immutability**: always run Cargo with `--locked`. Never add dependencies without updating the lockfile explicitly.

## Verification Commands

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo test --doc --workspace --all-features --locked
```
