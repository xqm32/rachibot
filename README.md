# rachibot

Ultra-low-memory, streaming-first multi-provider AI & utility bot written in Rust (`edition = "2024"`).

Designed for single-container cloud deployment with embedded SQLite (WAL, coherent 30s `EntriesCache`, zero Redis sidecar), exposing a unified engine across:
- **QQ Bot / Fixed HTTP (`POST /`)** — clean QQ plain-text formatting by default (`Accept: text/markdown` returns raw Markdown), `application/json`, `X-Images`, and 90s Memos async fallback
- **`curl` / Streaming HTTP (`POST /` with `Accept: text/event-stream`)** — real-time Server-Sent Events (`delta`, `images`, `done`, `error`)
- **Telegram Bot (Webhook & Long Polling)** — native `sendMessageDraft` streaming in private chats (with `can_stop`/`stopped_message_generation` cancel and automatic `sendMessage`/`editMessageText` fallback), upgraded Markdown→HTML formatting (tables, expandable blockquotes, spoilers, 16 KiB HTML cap), semantic button styles, `👀` reaction feedback on `/7s`/`/card`, ephemeral-or-fallback group `/start`, PDF/image attachments, and `/7s` / `/card` rendering
- **Discord Bot (Gateway v10 + REST)** — progressive fence-closing message editing, user-installable Slash Commands (with guild-only HTTP 400 fallback), `Ask Rachibot` & `Add to Todo` message context menus, local autocomplete for `/help` and `/x`, semantic button styles, image embeds, `allowed_mentions` safety, replies/attachments, and 2,000-char fence-aware splitting

## Quickstart & Owner CLI

```bash
mise install
cp .env.example .env # `mise` loads `.env` automatically

# Inspect read-only SQLite readiness, schema version, and configured capabilities (never creates or mutates DB, never prints secrets)
cargo run -p rachibot -- doctor
cargo run -p rachibot -- doctor --json --strict --integrity

# Execute a single local command or DSL prompt against SQLite
cargo run -p rachibot -- exec "ping"
cargo run -p rachibot -- exec "status #stats #raw"

# Start the HTTP + webhook server (also starts Discord Gateway when DISCORD_BOT_TOKEN is set)
cargo run -p rachibot -- serve

# Start standalone Telegram long-polling and/or Discord Gateway bot mode
BOT_TOKEN=123456:ABC... cargo run -p rachibot -- bot

# Verify a live deployment's /healthz, /readyz, and POST / ping
CANARY_URL=https://your-instance.example mise run canary
```

## Container Deployment (Single Service + Volume)

1. Attach a persistent Volume mounted at `/data`.
2. Set `DB_PATH=/data/rachibot.db` (defaults to `./data/rachibot.db`).
3. Deploy from the [Dockerfile](Dockerfile) (`FROM scratch` minimal image containing the static `musl` binary `/rachibot` with TLS root certificates compiled in via `webpki-roots`, default `serve` binding dual-stack `[::]:$PORT` (`3000`) for Railway IPv4/IPv6 compatibility, zero shell wrapper). Pass `--build-arg CARGO_PROFILE=dist` for full fat-LTO binary size minimization.
4. Configure health probes: `/healthz` for lightweight liveness, and `/readyz` for readiness (returns `503` while draining or if SQLite is unreachable).

### Database & Schema Migrations

`rachibot serve`, `rachibot bot`, `rachibot migrate`, and `rachibot exec` automatically run forward-only embedded `PRAGMA user_version` schema migrations before handling requests; `rachibot doctor` inspects the database strictly read-only.

```bash
# Run SQLite schema migrations only
/rachibot migrate --db-path /data/rachibot.db

# Verify DB integrity + runtime capability matrix in container (read-only)
/rachibot doctor --db-path /data/rachibot.db --strict --integrity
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

Dependencies follow a strictly acyclic 7-crate DAG enforced by Cargo (non-DAG rules checked via `syn` AST visitors in [`crates/rachibot/tests/architecture.rs`](crates/rachibot/tests/architecture.rs)):

```text
crates/
├── core/      (rb-core)    Zero-I/O ADTs, `APP_VERSION`/`APP_USER_AGENT`, `DomainError`, `locale_text!`, `json_struct!`, DSL, HTML5, DST time, `ui`
├── store/     (rb-store)   SQLite WAL (`STRICT` + `WITHOUT ROWID`, dual handles, frozen `user_version` migrations, `EntriesCache`, `plugin_kv`)
├── infra/     (rb-infra)   `Config` (`ShutdownBudget`, `SecretBytes`), `telemetry`, `task`, `AsyncDb`, SSRF-guarded `HttpClients` + `http::tls`, OTel, clients, AI providers, `test-support`
├── skills/    (rb-skills)  Declarative `define_skills!` registry, `dispatch.rs`, `SkillContext`, closed `CallbackAction` (zero `reqwest`/`rustls` dep)
├── engine/    (rb-engine)  Streaming-first pipeline (`run_stream`), `OpenCode` isolation, `prepare`, `eval`, `plan`, Memos detach `race`, `guards`
├── edge/      (rb-edge)    Axum + Hyper HTTP/SSE (`/healthz`, `/readyz`, `x-request-id`, graceful drain), Telegram, Discord, `common.rs`, `render/`
└── rachibot/  (rachibot)   CLI binary (`serve`, `bot`, `exec`, `migrate`, `doctor`), MiMalloc, CLI/integration/`syn` architecture tests
```

### Extending i18n Languages

Every crate and module owns its own co-located user-facing copy via `locale_text!` (for `&'static str` tables) or `LocaleTable<T>` (in `crates/core/src/i18n.rs`) and deferred `LocaleSelect` on `DomainError`:
1. **Add the `Locale` variant**: Update `crates/core/src/i18n.rs` (`Locale` enum, `Locale::ALL`, `Locale::as_str`, `Locale::native_name`, `Locale::parse`, `LocaleTable<T>`, `LocaleTable::get`).
2. **Compiler-guided translation**: `rustc` flags every co-located `locale_text!`, `LocaleTable<T>`, and `LocaleSelect` across the workspace that needs the new language.

### Notes on Breaking Changes & Stability

- **`links` boundary**: The `links` command/tag no longer fetches internal-network or Memos URLs.
- **Memos compatibility**: Memos HTTP payloads, `PATCH /api/{clean}?updateMask=content`, `GET /api/{clean}`, public URLs, `MEMO_PENDING`, 90s SSE detach (`{"type":"detached","text":"<memo_url>"}`), `#memo` headers (`"📝 {memo_url}\n\n"`), `/xm` plain text, and `POST /memos` returning `404` are preserved unchanged.

## Environment Variables

See [`.env.example`](.env.example) for a ready-to-copy template (verified against `crates/infra/src/config.rs` by `architecture.rs`).

| Variable | Description | Default |
|---|---|---|
| `PORT` | HTTP server listen port | `3000` |
| `BIND_ADDR` | Optional explicit bind IP or `IP:PORT` override | dual-stack `[::]:$PORT` |
| `DB_PATH` | SQLite database file path | `./data/rachibot.db` |
| `LOG_LEVEL` | Tracing log filter (`debug`, `info`, `warn`, `error`) | `info` |
| `LOG_FORMAT` | Log format (`auto` = compact on TTY / JSON when piped, or force `pretty`/`json`) | `auto` |
| `TOKIO_WORKER_THREADS` | `0` = single-threaded `current_thread` runtime; `>0` = multi-thread workers | `2` |
| `OPENROUTER_API_KEY` | OpenRouter API key | — |
| `OPENROUTER_BASE_URL` | OpenRouter API base URL override | `https://openrouter.ai/api/v1` |
| `DEEPSEEK_API_KEY` | Official DeepSeek API key | — |
| `DEEPSEEK_BASE_URL` | Official DeepSeek API base URL override | `https://api.deepseek.com` |
| `GOOGLE_GENERATIVE_AI_API_KEY` | Google AI Studio key (fallback `GEMINI_API_KEY` / `GOOGLE_API_KEY`) | — |
| `GOOGLE_GENAI_API_VERSION` | Gemini API version | `v1beta` |
| `GEMINI_BASE_URL` / `GOOGLE_GENAI_BASE_URL` | Gemini base URL override (`GEMINI_BASE_URL` takes precedence) | — |
| `OPENCODE_URL` / `OPENCODE_SERVER_PASSWORD` | OpenCode v2 server base URL & Basic auth password | — |
| `OPENCODE_TIMEOUT_SECS` | Per-task timeout in seconds for OpenCode runs (clamped `10`–`86400`) | `3600` |
| `API_TOKEN` / `RACHIBOT_API_TOKEN` | Optional Bearer token protecting `POST /` | — |
| `ADMIN_USER_IDS` | Comma-separated admin user IDs (Discord uses `dc_<user_id>`) gating `set`/`del`/rollback, `credits`/`balance`, `logs`/`log`, `status #stats`, `piovision force`, cross-user `vote #force`, and unrecorded `/xm` Bearer auth; pair with `API_TOKEN` when exposing HTTP `POST /` | open when unset |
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
| `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY`, `S3_BUCKET`, `S3_ENDPOINT`, `S3_REGION`, `S3_FORCE_PATH_STYLE` | Main S3 bucket for generated images (`S3_REGION` defaults to `auto`; `S3_FORCE_PATH_STYLE` auto-detects when unset) | — |
| `LOGS_S3_ACCESS_KEY_ID`, `LOGS_S3_SECRET_ACCESS_KEY`, `LOGS_S3_BUCKET`, `LOGS_S3_ENDPOINT`, `LOGS_S3_REGION`, `LOGS_S3_FORCE_PATH_STYLE` | Logs S3 bucket (`LOGS_S3_REGION` defaults to `auto`; `LOGS_S3_FORCE_PATH_STYLE` auto-detects when unset) | — |
| `ALIBABA_CLOUD_ACCESS_KEY_ID`, `ALIBABA_CLOUD_ACCESS_KEY_SECRET`, `ALIBABA_CLOUD_SECURITY_TOKEN` | Alibaba Cloud BSS credentials (`ly` / `yy` / `💰💰`) | — |
| `OTEL_EXPORTER_OTLP_ENDPOINT`, `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, `OTEL_EXPORTER_OTLP_HEADERS`, `OTEL_TRACES_EXPORTER`, `OTEL_SERVICE_NAME`, `OTEL_SERVICE_VERSION`, `OTEL_SDK_DISABLED` | Optional OpenTelemetry traces export (`http/protobuf`, disabled when unset) | — |

## Development & Verification

```bash
mise run ci # fmt, clippy (all + default features), rustdoc, tests, audit
# or run individual checks:
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo clippy --workspace --lib --bins --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo test --doc --workspace --all-features --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features --locked
cargo deny --locked check
cargo shear
cargo build --release --locked --bin rachibot
cargo build --profile dist --locked --bin rachibot
```

See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md) for architecture rules and vulnerability reporting.
