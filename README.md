# rachibot

Ultra-low-memory, streaming-first multi-provider AI & utility bot written in Rust (`edition = "2024"`).

Designed for single-container cloud deployment with embedded SQLite (WAL, 1.5 MiB total WAL cache cap, zero Redis sidecar), exposing a unified engine across:
- **QQ Bot / Fixed HTTP (`POST /`)** — `text/plain`, `application/json`, `X-Images`, and 90s Memos async fallback
- **`curl` / Streaming HTTP (`POST /` with `Accept: text/event-stream`)** — real-time Server-Sent Events (`delta`, `images`, `done`, `error`)
- **Telegram Bot (Webhook & Long Polling)** — progressive in-place message editing, Markdown→HTML formatting, inline keyboards, PDF/image attachments, and `/7s` / `/card` rendering
- **Discord Bot (Gateway v10 + REST)** — progressive message editing, Slash Commands, interactive buttons, replies/attachments, and 2,000-char fence-aware splitting

## Quickstart & Owner CLI

```bash
mise install

# Inspect read-only SQLite readiness, schema version, and configured capabilities (never creates or mutates DB, never prints secrets)
cargo run -p rachibot -- doctor
cargo run -p rachibot -- doctor --json

# Execute a single local command or DSL prompt against SQLite
cargo run -p rachibot -- exec "ping"
cargo run -p rachibot -- exec "/x echo ok"

# Start the HTTP + webhook server (also starts Discord Gateway when DISCORD_BOT_TOKEN is set)
cargo run -p rachibot -- serve

# Start standalone Telegram long-polling and/or Discord Gateway bot mode
BOT_TOKEN=123456:ABC... cargo run -p rachibot -- bot
```

## Container Deployment (Single Service + Volume)

1. Attach a persistent Volume mounted at `/data`.
2. Set `DB_PATH=/data/rachibot.db` (defaults to `./data/rachibot.db`).
3. Deploy from the [Dockerfile](Dockerfile) (`FROM scratch` minimal image containing the static `musl` binary `/rachibot` + CA bundle, default `serve` binding dual-stack `[::]:$PORT` (`3000`) for Railway IPv4/IPv6 compatibility, zero shell wrapper). Pass `--build-arg CARGO_PROFILE=dist` for full fat-LTO binary size minimization.

### Database & Schema Migrations

`rachibot serve`, `rachibot bot`, `rachibot migrate`, and `rachibot exec` automatically run forward-only embedded `PRAGMA user_version` schema migrations before handling requests; `rachibot doctor` inspects the database strictly read-only.

```bash
# Run SQLite schema migrations only
/rachibot migrate --db-path /data/rachibot.db

# Verify DB + runtime capability matrix in container (read-only)
/rachibot doctor --db-path /data/rachibot.db
```

## DSL Syntax

Commands use a single whitespace-free header followed by the message:

```text
[/<route>][#<tag>[:<val>]...][> | <N>] <message>
```

- `/x/<alias>` — Resolve route alias (up to 42 hops, cycle-guarded) to a model target:
  - `gemini/<model>[$variant]` — Google AI Studio (`GoogleSearch`, `URLContext`, `CodeExecution`, native image models)
  - `deepseek/<model>[$variant]` — Official DeepSeek API (thinking mode via `$none`/`$low`/`$high`/`$max`, automatic web search & URL reading on `deepseek-flash`, vision & `/files` document uploads; adding `@provider` routes via OpenRouter)
  - `openrouter/<model>[@provider][$variant]` — Explicit OpenRouter chat completions prefix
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
├── store/     (rb-store)        SQLite-native repository (`STRICT` + `WITHOUT ROWID`, dual WAL read/write connections, incremental `auto_vacuum`, transactional `PRAGMA user_version` migrations, typed `entries`/`prefs`/`sessions`/`plugin_kv`)
└── app/       (rachibot)        Unified application & CLI (`lib.rs` enforces acyclic `config <- infra <- skills <- engine <- edge` DAG) + MiMalloc
    ├── config.rs                Domain-grouped Config structs with redacted Secret & CapabilitySummary
    ├── infra/                   `AsyncDb` spawn_blocking SQLite bridge, locale-free pooled HTTP (`public`/`trusted`/`github_api`) + SSRF/DNS guard + shared rustls config, callback HMAC keys, optional OTLP/HTTP traces (`otel.rs`), clients (S3, Memos, Aliyun, Cards), AI providers (`openrouter/`, `deepseek/`, `gemini/`, `opencode.rs`, shared `transport.rs`)
    ├── skills/                  Compact single-line `registry.rs` (`define_skills!`), `dispatch.rs`, `context.rs` across `core/`, `collab/` (`todo/ai/`), `market/` (`quotes/`), `geek/`, `dev/`, `gaming/` (`hoyo/`)
    ├── engine/                  Modular prepare, `AsyncDb` persistence, eval, plan, race, guards + atomic Metrics + boundary Locale stamping
    ├── edge/                    Axum + Hyper HTTP/SSE with dual-stack `[::]` bind & bounded graceful drain, Telegram webhook/polling & Discord Gateway/REST + HMAC callbacks
    └── testing.rs               In-memory TestApp & shared TLS/HTTP test fixture (#[cfg(test)])
```

### Extending i18n Languages

Every crate and module owns its own co-located user-facing copy using `LocaleTable<T>` (in `crates/core/src/i18n.rs`) and deferred `LocaleSelect` (`fn(Locale) -> &'static str`) on `DomainError`:
1. **Add the `Locale` variant**: Update `crates/core/src/i18n.rs` (`Locale` enum, `Locale::ALL`, `Locale::as_str`, `Locale::native_name`, `Locale::parse`), add the new field to `LocaleTable<T>` and `LocaleTable::get`.
2. **Compiler-guided translation**: The Rust compiler immediately flags every co-located `LocaleTable<T>` and `LocaleSelect` across `rb-core`, `rb-store`, and `rachibot` (`infra/`, `engine/`, `edge/`, `skills/`) that needs the new language.

## Environment Variables

| Variable | Description | Default |
|---|---|---|
| `PORT` | HTTP server listen port | `3000` |
| `BIND_ADDR` | Optional explicit bind IP or `IP:PORT` override | dual-stack `[::]:$PORT` |
| `DB_PATH` | SQLite database file path | `./data/rachibot.db` |
| `LOG_LEVEL` | Tracing log filter (`debug`, `info`, `warn`, `error`) | `info` |
| `LOG_FORMAT` | Log format (`auto` = compact on TTY / JSON when piped, or force `pretty`/`json`) | `auto` |
| `TOKIO_WORKER_THREADS` | `0` = single-threaded `current_thread` runtime; `>0` = multi-thread workers | `0` |
| `OPENROUTER_API_KEY` | OpenRouter API key | — |
| `DEEPSEEK_API_KEY` | Official DeepSeek API key | — |
| `DEEPSEEK_BASE_URL` | Official DeepSeek API base URL override | `https://api.deepseek.com` |
| `GOOGLE_GENERATIVE_AI_API_KEY` | Google AI Studio key (fallback `GEMINI_API_KEY` / `GOOGLE_API_KEY`) | — |
| `GOOGLE_GENAI_API_VERSION` | Gemini API version | `v1beta` |
| `OPENCODE_URL` / `OPENCODE_SERVER_PASSWORD` | OpenCode v2 server base URL & Basic auth password | — |
| `OPENCODE_TIMEOUT_SECS` | Per-task timeout in seconds for OpenCode runs (clamped `10`–`86400`) | `3600` |
| `API_TOKEN` / `RACHIBOT_API_TOKEN` | Optional Bearer token protecting `POST /` | — |
| `ADMIN_USER_IDS` | Comma-separated user IDs allowed to run admin mutations (`set`/`del`/rollback, `balance`/`logs`, cross-user `vote #force`) | open when unset |
| `TELEGRAM_WEBHOOK_SECRET` | Optional `X-Telegram-Bot-Api-Secret-Token` check | — |
| `SHUTDOWN_TIMEOUT_SECS` | Default graceful drain budget in seconds on `SIGINT`/`SIGTERM` | `8` |
| `RAILWAY_DEPLOYMENT_DRAINING_SECONDS` | Railway platform draining window override (`0` skips HTTP grace period) | — |
| `RATE_LIMIT_PER_MIN` | Per-user GCRA requests/min (`0` = disabled) | `0` |
| `BOT_TOKEN` | Telegram Bot token | — |
| `DISCORD_BOT_TOKEN` | Discord Bot token (Gateway + REST) | — |
| `FUZZY_MATCH_URL` / `CER` | Card fuzzy-match API & beta version switch | — |
| `MEMOS_URL` / `MEMOS_TOKEN` | Memos instance URL & Bearer token | — |
| `GITHUB_TOKEN` | GitHub PAT token | — |
| `LOL_API_TOKEN` | Optional LOL esports match API token | — |
| `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY`, `S3_BUCKET`, `S3_ENDPOINT`, `S3_REGION`, `S3_FORCE_PATH_STYLE` | Main S3 bucket for generated images (`S3_REGION` defaults to `auto`) | — |
| `LOGS_S3_ACCESS_KEY_ID`, `LOGS_S3_SECRET_ACCESS_KEY`, `LOGS_S3_BUCKET`, `LOGS_S3_ENDPOINT`, `LOGS_S3_REGION`, `LOGS_S3_FORCE_PATH_STYLE` | Logs S3 bucket (`LOGS_S3_REGION` defaults to `auto`) | — |
| `ALIBABA_CLOUD_ACCESS_KEY_ID`, `ALIBABA_CLOUD_ACCESS_KEY_SECRET`, `ALIBABA_CLOUD_SECURITY_TOKEN` | Alibaba Cloud BSS credentials (`ly` / `yy` / `💰💰`) | — |
| `OTEL_EXPORTER_OTLP_ENDPOINT`, `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, `OTEL_EXPORTER_OTLP_HEADERS`, `OTEL_TRACES_EXPORTER`, `OTEL_SERVICE_NAME`, `OTEL_SERVICE_VERSION`, `OTEL_SDK_DISABLED` | Optional OpenTelemetry traces export (`http/protobuf`, disabled when unset) | — |

## Development & Verification

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo test --doc --workspace --all-features --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
cargo deny check --locked
cargo build --release --locked -p rachibot
cargo build --profile dist --locked -p rachibot
```
