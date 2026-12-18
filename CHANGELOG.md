# Changelog

All notable changes to `rachibot` are documented in this file.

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
