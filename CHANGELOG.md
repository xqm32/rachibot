# Changelog

All notable changes to `rachibot` are documented in this file.

## [Unreleased]

## [3.0.1] - 2026-12-29

### Added
- **Zero-PII usage telemetry (`rb-infra`, `rb-engine`, `rb-skills`, `rb-edge`)**: Added in-memory buffered daily aggregate rollups (`plugin_kv` namespace `"telemetry"`, 35-day retention) covering surface, provider backend, skill name, and outcome counts, flushed on janitor ticks and graceful shutdown, with admin-gated `/x status #stats` (`#raw` JSON & Markdown).
- **Telegram native draft streaming & reactions (`rb-edge`)**: Added `sendMessageDraft` streaming in private chats with `can_stop`/`keep_on_stop` and automatic fallback to `sendMessage`/`editMessageText`, lenient integer/string `draft_id` handling for `stopped_message_generation`, early pre-permit cancellation, `setMessageReaction` (`👀`) feedback on `/7s`/`/card`, and ephemeral-or-fallback group `/start`.
- **Semantic button styles (`rb-edge`)**: Mapped closed callback prefixes consistently to Telegram Bot API 9.4 `style` (`"primary"`/`"success"`/`"danger"`) and Discord button style integers (`1`/`2`/`3`/`4`).
- **Discord user-installable commands, context menus & local autocomplete (`rb-skills`, `rb-engine`, `rb-edge`)**: Added `integration_types: [0, 1]` and `contexts: [0, 1, 2]` across global commands, `Ask Rachibot` and `Add to Todo` message context menus, and zero-external-HTTP autocomplete for `/help` and `/x` via `Engine::{list_aliases, list_prompts}`.
- **CI, container smoke & ops**: Added pre-push dist container smoke checks (`migrate`, `doctor --strict --integrity`, `serve`, `/healthz` + `/readyz`, `SIGTERM` exit `0`) in `image.yml`, `main`-push `container-smoke` in `ci.yml`, `mise run canary` (`CANARY_URL`), `TOKIO_WORKER_THREADS=2` default, `serve` `SIGTERM` E2E test, and hourly non-idle metrics logging.

### Changed & Fixed
- **Architecture (`rb-infra`, `rb-skills`, `rachibot`)**: Moved `logs.rs` from `core` to `gaming`, sunk TLS inspection handshake into `rb-infra::http::tls`, dropped `rustls`/`tokio-rustls` from `rb-skills`, and replaced the hand-rolled `architecture.rs` lexer with a `syn` AST visitor (`[dev-dependencies]`).
- **Reliability & correctness**: Switched `vote`/`logs` IDs to `rb_core::media::uuid_v4()`, bounded Tokio runtime shutdown (`500ms`), wired `ActiveMemoJobs` drain signals, enforced `#en`/`#zh` inline overrides, fixed Discord Gateway `IdentifyBudget` expiry/401/403 handling, fixed QQ `📝 http(s)://` rendering, and rate-limited `TodoComplete` callbacks.
### Systems-Engineering Hardening
- **Error-channel separation (`rb-core`, `rb-store`, `rb-edge`)**: Added `DomainError` diagnostic channel (`with_diagnostic`, `with_source`, `has_diagnostic`), safe-by-default `render()` redaction for `ErrorKind::Internal`, SQLite error diagnostic separation, and `links` URL redaction (userinfo/query/fragment) in logs.
- **Unified concurrency, panic, budget & secret primitives (`rb-infra`, `rb-engine`, `rb-edge`)**: Added `rb_infra::task::{catch_unwind_logged, spawn_blocking_traced}`, `ShutdownBudget` (driving HTTP drain, memo patch, and Discord gateway close timeouts), `SecretBytes<N>` with `Zeroizing` SigV4 key derivation, `otel::install_panic_hook_once()` + `shutdown_with_timeout`, `TurnOutcomeGuard`, structured `error = %err` logging normalization, `Db::shutdown_checked` (`PRAGMA optimize = 0x10012;`), and `Db::quick_check`.
- **Dependency & HTTP client boundaries**: Removed `reqwest` from `rb-skills` (delegating to `HttpClients` public helpers), trimmed `clap` default features (dropping 11 transitive crates from `Cargo.lock`), centralized `Client::builder` in `rb-infra::http`, and banned `reqwest::Client::new` via `clippy.toml`.
- **Edge, CLI & test coverage**: Added `/healthz` liveness route, sanitized `x-request-id` middleware, `doctor --integrity` and future-schema rejection, `crates/rachibot/tests/cli.rs`, concurrent `MockHttpServer` with `wait_for_requests`, and targeted unit/protocol tests across Memos, S3, `links`, `help`, `versus`, SSE, Telegram, and Discord Gateway (`4014` fallback).
- **Lints & architectural enforcement**: Enabled `missing_debug_implementations`, `allow_attributes_without_reason`, and `disallowed_{methods,types,fields,macros} = "deny"`, removed 71 redundant `#[allow(clippy::unwrap_used)]` attributes with reasons on remaining allows, rewrote `crates/rachibot/tests/architecture.rs` with a Rust-aware lexical scanner and dynamic `#[cfg(test)] mod` discovery, and added `.gitattributes` (`eol=lf`).
- **CI, container & DX**: Pinned `Dockerfile` `cargo-chef` base digest, tightened `.dockerignore`, pruned unused `deny.toml` license exception, updated `.github/workflows/{ci,image}.yml` (PR-only cancel, timeouts, default-features clippy, `--profile ci` docs, `v1-release` cache, `provenance: mode=max`), added `mise` `.env` auto-loading + `dist` task, and synced docs with code invariants.

## [3.0.0] - 2026-12-18

### Architecture & Maintainability
- Split the monolithic application crate into a strictly acyclic 7-crate workspace (`rb-core -> rb-store -> rb-infra -> rb-skills -> rb-engine -> rb-edge -> rachibot`).
- Consolidated shared macros/helpers (`locale_text!`, `json_struct!`, `percent_decode`, `CacheLookup<T>`, `PreviewSink`/`drive_turn_stream`, `spawn_guarded`, `Backoff`, `render_card_or_suggestions`, `execute_callback_action`, `build_message_body`, and `rb_infra::test_support::MockHttpServer`).
- Removed unused dependencies (`webpki-roots` from `rb-skills`, `serde_json` dev-dep from `rb-engine`, `smallvec` dev-dep from `rb-edge`, and `sha2` from `rb-engine`).
- Removed over-engineered callback HMAC signing in favor of the closed `CallbackAction` enum plus server-side `ADMIN_USER_IDS` gating.
- Added `rustfmt.toml`, `.env.example`, `SECURITY.md`, `CONTRIBUTING.md`, and `CHANGELOG.md`; tightened CI/mise doc checks with `--all-features` and reordered `Dockerfile` `.cargo` copy after `cargo chef cook`.

### Performance & Reliability
- Boxed large `Part::File`/`InlineFile`, `TurnEvent::Done`, and `image_opts` variants and switched message parts to `SmallVec<[Part; 1]>`.
- Added coherent 30s `EntriesCache` (`CacheLookup<T>`) with generation-guarded population and fixed graceful shutdown ordering so `read_conn` drops before `PRAGMA wal_checkpoint(TRUNCATE)`.
- Replaced engine guard hashing with `RandomState`/`u64`, RAII leases, and GCRA/LRU bounds; added early `tx.closed()` abort in the Memos detach race.
- Hardened HTTP edge with `MAX_CONCURRENT_CONNS` backpressure, bounded multipart field/text limits, separate `drain_cancel`, and `/healthz` fast-path.
- Hardened Telegram (`link_preview_options`, 429 retry on photo uploads, UTF-16 caption caps, `show_alert` on callback errors, `warmup()`) and Discord (`allowed_mentions: {"parse": []}` on all outbound payloads, 429 retry on multipart uploads, sanitized JSON errors, `embeds` clearing on PATCH, `SEND_TIMEOUT = 10s`, TCP keepalive, `commands_registered` rollback on failure, zero-SQLite busy responses).

### Output Formatting & Breaking Changes
- **Multi-surface renderers (`crates/edge/src/render/`)**: Added dedicated QQ plain-text formatter (default for `POST /` non-SSE; pass `Accept: text/markdown` for raw Markdown), upgraded Telegram Markdown-to-HTML renderer (tables, expandable blockquotes, spoilers, H1 underline, 16 KiB HTML byte cap), and Discord Markdown formatter (tables, heading clamp, multi-URL embed suppression, image embeds for 1–4 valid URLs, preview fence closing).
- **Breaking**: Removed internal-network / Memos fetching from the `links` skill.
- **Compatibility**: Memos input/output contracts (`POST /api/memos`, `PATCH /api/{clean}?updateMask=content`, `GET /api/{clean}`, `MEMO_PENDING`, 90s SSE detach `{"type":"detached","text":"<memo_url>"}`, `#memo` `"📝 {memo_url}\n\n"`, `/xm` plain text, and `POST /memos` returning `404`) remain unchanged.
