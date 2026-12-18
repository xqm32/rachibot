# Contributing

Thank you for contributing to `rachibot`.

## Workspace Architecture

Dependencies follow a strictly acyclic 7-crate DAG enforced by Cargo:

```text
rb-core ──> rb-store ──> rb-infra ──> rb-skills ──> rb-engine ──> rb-edge ──> rachibot
```

| Crate | Path | Responsibility |
| --- | --- | --- |
| `rb-core` | `crates/core` | Zero-I/O ADTs, LL(1) DSL parser, `locale_text!`, `json_struct!`, HTML5 extractor, DST calendar time |
| `rb-store` | `crates/store` | SQLite WAL repository (`STRICT` + `WITHOUT ROWID`), frozen `user_version` migrations, `EntriesCache` |
| `rb-infra` | `crates/infra` | `Config`, `AsyncDb`, SSRF-guarded `HttpClients`, S3/Memos/Aliyun/Card clients, AI providers, `test-support` |
| `rb-skills` | `crates/skills` | Vertical-slice skills behind `define_skills!` and closed `CallbackAction` |
| `rb-engine` | `crates/engine` | Streaming-first pipeline (`run_stream`), `OpenCode` route isolation, GCRA/dedup guards, Memos detach race |
| `rb-edge` | `crates/edge` | Axum/Hyper HTTP/SSE, Telegram, Discord, and multi-surface `render/` formatters |
| `rachibot` | `crates/rachibot` | CLI binary (`serve`, `bot`, `exec`, `migrate`, `doctor`), MiMalloc, integration & architecture tests |

## Adding a Skill

1. Implement a handler in the matching vertical slice under `crates/skills/src/<category>/` returning `Result<SkillOutcome>` (`SkillOutcome::Pass` falls through).
2. Add one declarative entry to `define_skills!` in `crates/skills/src/registry.rs`. No changes are required in `rb-engine`, `rb-edge`, or `rachibot`.

## Mechanical Invariants

- No `unsafe` (`unsafe_code = "forbid"`), no `.unwrap()`/`.expect()` in production (`deny`), no raw `&str[a..b]` slicing (`clippy::string_slice = "deny"`).
- `std::env::var` / `var_os` in production is restricted to `crates/infra/src/config.rs` and `crates/infra/src/otel.rs`.
- `crates/skills/src/` must never reference `http.trusted`.
- `crates/skills/src/` and `crates/edge/src/` must never emit arbitrary `"cmd:` / `"fcmd:` callback payloads.
- Always keep `Cargo.lock` immutable during builds/checks (`--locked`).
- Preserve frozen SQLite v1/v2 migrations (`SCHEMA_V1_FNV1A_64`). New schema changes require a new forward-only migration version.
- Preserve Memos HTTP/SSE/PATCH/URL contracts verbatim (downstream clients depend on them).

## Local Verification

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo test --doc --workspace --all-features --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features --locked
```

Or run `mise run ci` (when `cargo-deny` and `cargo-shear` are installed).
