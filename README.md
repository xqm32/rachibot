# rachibot

Ultra-low-memory, streaming-first multi-provider AI & utility bot written in Rust (`edition = "2024"`).

Designed for single-container cloud deployment with embedded SQLite (WAL, 2 MiB cache cap, zero Redis sidecar), exposing a unified engine across:
- **QQ Bot / Fixed HTTP (`POST /`)** — `text/plain`, `application/json`, `X-Images`, and 90s Memos async fallback
- **`curl` / Streaming HTTP (`POST /` with `Accept: text/event-stream`)** — real-time Server-Sent Events (`delta`, `images`, `done`, `error`)
- **Telegram Bot (Webhook & Long Polling)** — progressive in-place message editing, Markdown→HTML formatting, inline keyboards, PDF/image attachments, and `/7s` / `/card` rendering

## Quickstart & Owner CLI

```bash
mise install

# Inspect SQLite readiness, schema version, and configured capabilities (never prints secrets)
cargo run -p rachibot -- doctor
cargo run -p rachibot -- doctor --json

# Execute a single local command or DSL prompt against SQLite
cargo run -p rachibot -- exec "ping"
cargo run -p rachibot -- exec "/x echo ok"

# Start the HTTP + webhook server
cargo run -p rachibot -- serve

# Start long-polling Telegram bot mode
BOT_TOKEN=123456:ABC... cargo run -p rachibot -- bot
```

## Container Deployment (Single Service + Volume)

1. Attach a persistent Volume mounted at `/data`.
2. Set `DB_PATH=/data/rachibot.db` (defaults to `./data/rachibot.db`).
3. Deploy from the [Dockerfile](Dockerfile) (`FROM scratch` minimal image containing static `musl` binaries `/rachibot` and `/rachibot-migrate` + CA bundle, default `serve` on `$PORT` `3000`, zero shell wrapper).

### Database & One-Shot Redis Migration

- **Automatic SQLite Schema Migrations**: Every `rachibot serve`, `rachibot bot`, `rachibot migrate`, `rachibot doctor`, and `rachibot-migrate` startup runs embedded `PRAGMA user_version` schema migrations before handling requests.
- **One-Shot Migration from Legacy Redis (`rb:v2:*`)**:
  1. **Automatic on startup** (recommended for volume-mounted containers): when `REDIS_URL` / `REDIS_PRIVATE_URL` / `VALKEY_URL` (or `AUTO_MIGRATE_REDIS=1`) is present and SQLite `meta.migrated_from_redis` is not yet set, `rachibot` automatically invokes `/rachibot-migrate --skip-if-migrated` after mounting `/data` and before starting listeners (set `SKIP_STARTUP_MIGRATE=1` to bypass). Subsequent restarts skip spawning the migrator in ~5µs while `rachibot` itself maintains zero `redis` crate dependencies.
  2. **Manual dry-run / import**:

```bash
# Run SQLite schema migrations only
/rachibot migrate --db-path /data/rachibot.db

# Verify DB + runtime capability matrix in container
/rachibot doctor --db-path /data/rachibot.db

# Preview Redis rb:v2:* keys & counts without writing
/rachibot-migrate --redis-url "$REDIS_URL" --db-path /data/rachibot.db --dry-run

# Perform atomic import into SQLite during maintenance window
/rachibot-migrate --redis-url "$REDIS_URL" --db-path /data/rachibot.db --skip-if-migrated
```

## DSL Syntax

Commands use a single whitespace-free header followed by the message:

```text
[/<route>][#<tag>[:<val>]...][> | <N>] <message>
```

- `/x/<alias>` — Resolve route alias (up to 42 hops, cycle-guarded) to a model target:
  - `gemini/<model>[$variant]` — Google AI Studio (`GoogleSearch`, `URLContext`, `CodeExecution`, native image models)
  - `agent/<model>[@provider][$variant]` — OpenRouter with server tools (`web_search`, `web_fetch`, `datetime`)
  - `jev/<model>` — OpenRouter Alpha Decisions (evaluates `#tag` YAML rules)
  - `<model>[@provider][$variant]` — OpenRouter chat completions
  - `opencode/<provider>/<model>[$variant]` — OpenCode v2 HTTP session (`piovium`)
- `#<tag>` / `#<key>:<val>` — Attach stored system prompts (`#concise`), single-turn locale (`#zh` / `#en`), or options (`#vs:<alias>`, `#judge:<alias>`, `#links`, `#cheerio`, `#ratio:`, `#size:`, `#bg:`, `#task:`, `#search`, `#memo`).
- `>` / `<N>` — Enable multi-turn conversation context (`0..=42`, default `7`).

## Workspace & Module Architecture

```text
crates/
├── core/      (rb-core)         Zero-I/O domain core: ADTs, decentralized `LocaleTable<T>` & stateless `LocaleSelect` i18n (`i18n.rs`), deferred `DomainError`, LL(1) DSL, HTML5, calendar time, lean `ui` primitives (`usage`, `compact_count`, `bar`, `DIVIDER`), `TurnEvent`
├── store/     (rb-store)        SQLite-native repository (`STRICT` + `WITHOUT ROWID`, split WAL reader/writer, transactional `PRAGMA user_version` migrations, `quick_cache` S3-FIFO hot caches, typed `entries`/`prefs`/`sessions`/`plugin_kv`)
├── app/       (rachibot)        Unified application & CLI (`lib.rs` enforces acyclic `config <- infra <- skills <- engine <- edge` DAG) + MiMalloc
│   ├── config.rs                Domain-grouped Config structs with redacted Secret & CapabilitySummary
│   ├── infra/                   Locale-free pooled HTTP + SSRF/DNS guard + shared rustls config, clients (S3, Memos, Aliyun, Cards), AI providers (`openrouter/`, `gemini/`, `opencode.rs`, shared `transport.rs`)
│   ├── skills/                  Modular `context.rs` / `registry.rs` (`define_skills!`) / `dispatch.rs` across `core/`, `collab/` (`todo/ai/`), `market/` (`quotes/`), `geek/`, `dev/`, `gaming/` (`hoyo/`)
│   ├── engine/                  Modular prepare, spawn_blocking persistence, eval, plan, race, guards + atomic Metrics + boundary Locale stamping
│   ├── edge/                    Axum HTTP/SSE (redacted webhook tracing) + Memos/Telegram webhooks + Telegram long polling & callbacks
│   └── testing.rs               In-memory TestApp & shared TLS/HTTP test fixture (#[cfg(test)])
└── migrate/   (rachibot-migrate)Isolated one-shot Redis rb:v2:* -> SQLite CLI (`parse.rs`, `import.rs`, `lib.rs`; zero HTTP/AI dependencies)
```

### Extending i18n Languages

Every crate and module owns its own co-located user-facing copy using `LocaleTable<T>` (in `crates/core/src/i18n.rs`) and deferred `LocaleSelect` (`fn(Locale) -> &'static str`) on `DomainError`:
1. **Add the `Locale` variant**: Update `crates/core/src/i18n.rs` (`Locale` enum, `Locale::ALL`, `Locale::as_str`, `Locale::native_name`, `Locale::parse`), add the new field to `LocaleTable<T>` and `LocaleTable::get`.
2. **Compiler-guided translation**: The Rust compiler immediately flags every co-located `LocaleTable<T>` and `LocaleSelect` across `rb-core`, `rb-store`, `rachibot` (`infra/`, `engine/`, `edge/`, `skills/`), and `rachibot-migrate` that needs the new language.

## Environment Variables

| Variable | Description | Default |
|---|---|---|
| `PORT` | HTTP server listen port | `3000` |
| `DB_PATH` | SQLite database file path | `./data/rachibot.db` |
| `LOG_LEVEL` | Tracing log filter (`debug`, `info`, `warn`, `error`) | `info` |
| `LOG_FORMAT` | Log format (`auto` = compact on TTY / JSON when piped, or force `pretty`/`json`) | `auto` |
| `TOKIO_WORKER_THREADS` | `0` = single-threaded `current_thread` runtime; `>0` = multi-thread workers | `0` |
| `OPENROUTER_API_KEY` | OpenRouter API key | — |
| `GOOGLE_GENERATIVE_AI_API_KEY` | Google AI Studio key (fallback `GEMINI_API_KEY` / `GOOGLE_API_KEY`) | — |
| `GOOGLE_GENAI_API_VERSION` | Gemini API version | `v1beta` |
| `OPENCODE_URL` / `OPENCODE_SERVER_PASSWORD` | OpenCode v2 server base URL & Basic auth password | — |
| `API_TOKEN` / `RACHIBOT_API_TOKEN` | Optional Bearer token protecting `POST /` | — |
| `TELEGRAM_WEBHOOK_SECRET` | Optional `X-Telegram-Bot-Api-Secret-Token` check | — |
| `MEMOS_WEBHOOK_SECRET` | Optional Bearer / `X-Memos-Secret` check for `POST /memos` | — |
| `RATE_LIMIT_PER_MIN` | Per-user GCRA requests/min (`0` = disabled) | `0` |
| `BOT_TOKEN` | Telegram Bot token | — |
| `FUZZY_MATCH_URL` / `CER` | Card fuzzy-match API & beta version switch | — |
| `MEMOS_URL` / `MEMOS_TOKEN` | Memos instance URL & Bearer token | — |
| `GITHUB_TOKEN` | GitHub PAT token | — |
| `LOL_API_TOKEN` | Optional LOL esports match API token | — |
| `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY`, `S3_BUCKET`, `S3_ENDPOINT`, `S3_REGION` | Main S3 bucket for generated images (`S3_REGION` defaults to `auto`) | — |
| `LOGS_S3_ACCESS_KEY_ID`, `LOGS_S3_SECRET_ACCESS_KEY`, `LOGS_S3_BUCKET`, `LOGS_S3_ENDPOINT`, `LOGS_S3_REGION` | Logs S3 bucket (`LOGS_S3_REGION` defaults to `auto`) | — |
| `ALIBABA_CLOUD_ACCESS_KEY_ID`, `ALIBABA_CLOUD_ACCESS_KEY_SECRET`, `ALIBABA_CLOUD_SECURITY_TOKEN` | Alibaba Cloud BSS credentials (`ly` / `yy` / `💰💰`) | — |

## Development & Verification

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo deny check
cargo build --workspace --release
```
