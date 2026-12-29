# Contributing

Thank you for contributing to `rachibot`.

## Workspace Architecture & Mechanical Invariants

Dependencies follow a strictly acyclic 7-crate DAG enforced by Cargo:

```text
rb-core ──> rb-store ──> rb-infra ──> rb-skills ──> rb-engine ──> rb-edge ──> rachibot
```

See [AGENTS.md](AGENTS.md) for per-crate responsibilities, immutable wire contracts (Memos, `OpenCode`, QQ `POST /`), and mechanical lint/security guardrails, and [docs/METHODOLOGY.md](docs/METHODOLOGY.md) for triage and review norms. Non-DAG invariants are enforced via `syn` AST visitors in [`crates/rachibot/tests/architecture.rs`](crates/rachibot/tests/architecture.rs).

## Adding a Skill

1. Implement a handler in the matching vertical slice under `crates/skills/src/<category>/` returning `Result<SkillOutcome>` (`SkillOutcome::Pass` falls through).
2. Add one declarative entry to `define_skills!` in `crates/skills/src/registry.rs`, specifying `flags [...]` and `explicit_only: true` when the skill should not match conversational prose. No changes are required in `rb-engine`, `rb-edge`, or `rachibot`.

## Local Verification

Run `mise run ci` (when `cargo-deny` and `cargo-shear` are installed), or invoke the `--locked` checks directly:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo clippy --workspace --lib --bins --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo test --doc --workspace --all-features --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features --locked
```

Keep `Cargo.lock` immutable during checks (`--locked`), and preserve frozen SQLite migrations (`SCHEMA_V1_FNV1A_64`).
