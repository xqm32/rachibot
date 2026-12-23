# Contributing

Thank you for contributing to `rachibot`.

## Workspace Architecture

Dependencies follow a strictly acyclic 7-crate DAG enforced by Cargo:

```text
rb-core ──> rb-store ──> rb-infra ──> rb-skills ──> rb-engine ──> rb-edge ──> rachibot
```

| Crate | Path | Responsibility |
| --- | --- | --- |
| `rb-core` | `crates/core` | Zero-I/O ADTs, `APP_VERSION`/`APP_USER_AGENT`, safe-by-default `DomainError` redaction, LL(1) DSL, `locale_text!`, `json_struct!`, HTML5 extractor, DST calendar time |
| `rb-store` | `crates/store` | SQLite WAL repository (`STRICT` + `WITHOUT ROWID`), frozen `user_version` migrations, `EntriesCache`, `shutdown_checked`/`quick_check` |
| `rb-infra` | `crates/infra` | `Config` (`ShutdownBudget`, `SecretBytes`), `task` (`catch_unwind_logged`, `spawn_blocking_traced`), `AsyncDb`, SSRF-guarded `HttpClients`, OTel & panic hook, clients, AI providers, `test-support` |
| `rb-skills` | `crates/skills` | Vertical-slice skills (zero `reqwest` dep) behind `define_skills!` and closed `CallbackAction` |
| `rb-engine` | `crates/engine` | Streaming-first pipeline (`run_stream`), `OpenCode` route isolation, GCRA/dedup guards, Memos detach race |
| `rb-edge` | `crates/edge` | Axum/Hyper HTTP/SSE (`/healthz`, `/readyz`, `x-request-id`), Telegram, Discord, and multi-surface `render/` formatters |
| `rachibot` | `crates/rachibot` | CLI binary (`serve`, `bot`, `exec`, `migrate`, `doctor [--strict] [--integrity]`), MiMalloc, CLI/integration/architecture tests |

## Adding a Skill

1. Implement a handler in the matching vertical slice under `crates/skills/src/<category>/` returning `Result<SkillOutcome>` (`SkillOutcome::Pass` falls through).
2. Add one declarative entry to `define_skills!` in `crates/skills/src/registry.rs`, specifying `flags [...]` and `explicit_only: true` when the skill should not match conversational prose. No changes are required in `rb-engine`, `rb-edge`, or `rachibot`.

## Mechanical Invariants

- No `unsafe` (`unsafe_code = "forbid"`), `missing_debug_implementations = "warn"`, `allow_attributes_without_reason = "warn"`, `disallowed_{methods,types,fields,macros} = "deny"`, no `.unwrap()`/`.expect()` in production (`deny`, tests permitted via `clippy.toml`), no raw `&str[a..b]` slicing (`clippy::string_slice = "deny"`, suppressions banned).
- `std::env::{var, var_os, vars, vars_os}` in production is restricted strictly to `crates/infra/src/config.rs`, and every queried `UPPER_SNAKE_CASE` env var must appear in `.env.example`.
- `crates/skills/src/` must never depend on `reqwest` or reference `http.trusted`.
- Raw `.catch_unwind()` is restricted to `crates/infra/src/task.rs`; `Client::builder` / `ClientBuilder::new` are restricted to `crates/infra/src/http/mod.rs`; `reqwest::Client::new` is banned via `clippy.toml`.
- `crates/skills/src/` and `crates/edge/src/` must never emit arbitrary `"cmd:` / `"fcmd:` callback payloads.
- Always keep `Cargo.lock` immutable during builds/checks (`--locked`).
- Preserve frozen SQLite v1/v2 migrations (`SCHEMA_V1_FNV1A_64`). New schema changes require a new forward-only migration version.
- Preserve Memos HTTP/SSE/PATCH/URL contracts verbatim (downstream clients depend on them).

## Local Verification

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo clippy --workspace --lib --bins --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo test --doc --workspace --all-features --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features --locked
```

Or run `mise run ci` (when `cargo-deny` and `cargo-shear` are installed).
