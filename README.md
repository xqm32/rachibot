# rachibot

Multi-provider AI & utility bot written in Go (`1.27.4`), exposing a unified HTTP command pipeline, native Telegram Bot (`webhook` & `polling`), and Memos webhook integration with Chinese (`zh`, default) and English (`en`) localization.

## Architecture & Design Principles

`rachibot` is structured around clean software engineering principles with zero unofficial third-party dependencies:

1. **Parse, Don't Validate & Sealed Sum Types** — Incoming requests parse upfront into typed `dsl.Invocation` (`internal/dsl/parse.go`), `provider.Target` (`GeminiTarget` | `OpenRouterTarget` | `OpenCodeTarget` | `JevTarget`), `model.Part` (`TextPart` | `FilePart` | `InlineFilePart`), `model.Response` (`TextResponse` | `JSONResponse` | `ImagesResponse`), and `telegram` `botCommand` (`cardCommand` | `xCommand` | `startCommand` | `callbackCommand`) values so illegal cross-provider or mutually-exclusive states are unrepresentable at compile time.
2. **Algebraic Monoids & Immutable Multi-Pass IR** — `TagSet.Merge`/`Without`, `command.PromptDelta.Merge`, and `command.ComposePostProcessors` satisfy monoid identity and associativity laws without in-place `Invocation` mutation; `command.EnrichOutcome` (`ShortCircuitOutcome` | `ContinueOutcome`) cleanly separates Stage 2 short-circuits from prompt enrichment; `internal/pipeline` (`pipeline.go`, `plan.go`, `eval.go`) enforces Hoare invariants (`0 <= contextLength <= 42`, `O(cycle)` alias cycle detection + 42-hop bound, safe non-4xx retries, concurrent Memos archival/90s fallback).
3. **Hexagonal Architecture & Fitness Tests** — Consumers depend strictly on narrow typed ports (`store.KVStore`, `telegram.CardRenderer`, `command.MemoClient`, `command.OpenRouterMeta`, `provider.GeminiProvider`, `provider.OpenRouterProvider`, `provider.OpenCodeProvider`, `provider.Decider`) instead of concrete adapters or global config, enforced continuously by `arch_test.go`. Domain errors (`model.DomainError`) map cleanly to HTTP status codes (`httpStatusForError`) at the transport boundary.
4. **Functional Core, Imperative Shell & Property-Based Fuzzing** — `internal/dsl` zero-regex LL(1) header parsing (`doc.go`, `TagSet`, `FormatHeader`), `internal/command/lol.go` / `market.go` / `calc.go` / `util.go` / `dev.go` / `todo.go`, `internal/pipeline/plan.go`, `parseBotCommandWithBot`, `internal/telegram/html.go` (`markdownToTelegramHTML`), and streaming HTML extraction are pure, zero-I/O cores covered by algebraic law tests, unit tests, and property-based Go fuzz tests (`FuzzParse`, `FuzzParseFormatRetract`, `FuzzExtractURLs`, `FuzzExtractText`, `FuzzCalc`, `FuzzDecodeDataURL`).
5. **CALM Idempotence, Bulkheads & Memory Budget** — Webhook/polling retries are suppressed monotonically by bounded-memory `bg.Deduper` (`Telegram` `update_id` & `Memos` `activityType:memoName`), alongside `bg.Pool` (64-slot bulkhead, `10*time.Minute` timeout, `panic` recovery, `App.Drain`), per-user `bg.RateLimiter`, and bounded concurrency semaphores (`bg.Limiter`). Aligned request bounds (`12 MiB` HTTP uploads, `4 MiB` enrichers, `2 MiB` raw `#links` × 4 workers) match `GOGC=50 GOMEMLIMIT=96MiB`. Optional constant-time Bearer/webhook secrets (`API_TOKEN`, `TELEGRAM_WEBHOOK_SECRET`, `MEMOS_WEBHOOK_SECRET`) protect exposed endpoints.

### Performance & Memory Engineering

- **Zero-allocation UTF-8 truncation**: `model.TruncateRunes` walks UTF-8 rune boundaries in-place without allocating `[]rune` slices.
- **Streaming HTML extraction**: `ExtractText`, `ExtractCompactText`, `ExtractElementTextByID`, and `ExtractOGImage` stream bounded `io.LimitReader` HTTP responses through `html.NewTokenizer` in O(1) memory without allocating DOM trees or buffering full-page strings, and `fetchJSON` streams responses directly through `json.NewDecoder`.
- **Bounded concurrency, leak prevention & pooled I/O**: Concurrent fan-outs use bounded `errgroup.SetLimit` (`3` for `/x steam`, `4` for `/x match`/`#links`/quotes/versus, `5` for `/x hoyo`, `8` for `/x rooms`/`/x logs`/`/x news hn`); background pipeline/webhook/Telegram goroutines share `internal/bg.Pool` (64-slot bulkhead with `panic` recovery); `model.DrainBody` drains HTTP bodies for persistent HTTP/1.1 connection reuse; trusted outbound HTTP/S3 clients share one compact `config.NewBaseTransport` pool (TLS 1.2+) while `config.NewSafePublicHTTPClient` (`internal/netguard`, TLS 1.2+, 15s `ResponseHeaderTimeout`) isolates untrusted SSRF fetches; Redis defaults to a compact 16-conn pool (`MinIdleConns=1`, `ConnMaxIdleTime=2m`); `genai.Client` is cached and reused across requests.
- **Container memory tuning**: `Dockerfile` (multi-target `server`, `bot`, and `migrate`) defaults to `GOGC=50 GOMEMLIMIT=96MiB` alongside Go 1.27's Green Tea GC (`greenteagc`) aligned with the 12 MiB upload / 4 MiB enricher memory budget (override via env vars when needed).

### Package Layout

```text
cmd/
  server/             HTTP server entrypoint (webhooks + API + Telegram webhook)
  bot/                Telegram long-polling entrypoint
  migrate/            Standalone Redis v1 -> rb:v2: migration CLI
internal/
  netguard/           Pure stdlib SSRF guard & safe public DNS/IP dial control
  i18n/               Pure stdlib AST/types-verified zh (default) / en localization catalog
  ui/                 Pure stdlib + i18n proportional presentation primitives (Divider, Section, KV, Usage, Card)
  config/             Environment variable loading + isolated & SSRF-safe HTTP client factories
  bg/                 Bounded worker pool, span linking, bounded semaphore Limiter, TTL Deduper & per-user RateLimiter
  cards/              Genius Invokation TCG card fuzzy-match & image rendering adapter
  model/              Core ADTs (Response/Part/ActionButton), semantic DomainError, HTTPError, UUIDv7, TruncateRunes
  dsl/                Pure zero-I/O LL(1) DSL parser (doc.go, TagSet, FormatHeader) & streaming HTML tokenizer
  store/              KVStore / ObjectStore ports, rb:v2: Redis key builders, pipelined Redis, S3 & MigrateV1ToV2
  memos/              Memos /api REST client
  provider/           Typed Target Sum Types, narrow provider ports & Gemini / OpenRouter / OpenCode adapters
  command/            Value-immutable Stage 1 registry (todo/vote/quote/market/news/match/hoyo/steam/community/aliyun/util/usage), PromptDelta monoid / EnrichOutcome & bilingual help
  pipeline/           Multi-pass immutable IR pipeline (pipeline.go, plan.go, eval.go), cycle/range invariants & async Memos
  telegram/           Zero-regex Telegram Bot API client (/7s, /card, /x, HTML formatting, callbacks, incoming PDF attachment download)
  server/             net/http ServeMux router, optional auth, /readyz probe, idempotent webhooks, HTTP error mapping
  telemetry/          Structured JSON log/slog setup & OTLP/HTTP OpenTelemetry tracing/metrics
  app/                Shared composition root & strict DAG shutdown drain
arch_test.go          Architectural & sealed Sum Type exhaustiveness fitness tests
```

## Dependencies (Stdlib + Official / Authoritative Only)

| Capability | Package |
|---|---|
| HTTP server, Telegram Bot API, Memos, GitHub, OpenCode v2 HTTP API | Go stdlib (`net/http`, `embed`, `time/tzdata`) |
| HTML text extraction (`#js_content`, `tc39.es`, `#cheerio`) | `golang.org/x/net/html` |
| Structured concurrent fan-out & singleflight | `golang.org/x/sync/errgroup`, `golang.org/x/sync/singleflight` |
| UUIDv7 generation | `github.com/google/uuid` |
| Redis / Valkey | `github.com/redis/go-redis/v9` |
| S3 & presigned URLs | `github.com/aws/aws-sdk-go-v2/service/s3` |
| YAML (`$urls`, `jev` schemas) | `go.yaml.in/yaml/v3` |
| Google AI Studio (Gemini) | `google.golang.org/genai` |
| OpenRouter (Chat, Server Tools, Alpha Decisions, Credits, Models) | `github.com/OpenRouterTeam/go-sdk` |
| OpenCode v2 (`@opencode/client` v2.x wire protocol) | Stdlib `net/http` adapter (`internal/provider/opencode`) |
| Alibaba Cloud Account Balance (`/x ly` / `/x yy` / `/x 💰💰`) | Go stdlib (`net/http`, `crypto/hmac`, `ACS3-HMAC-SHA256`) |
| Structured Logging & Distributed Tracing | Go stdlib `log/slog`, `go.opentelemetry.io/otel/...`, `otelhttp` |

## Model Routing, DSL & i18n

- **Single whitespace-free header**: User-facing commands start with `/x`; after upstream `/x` trimming, everything before the first whitespace (when starting with `/`, `#`, `>`, or `<N>`) is the DSL header `[/<route>][#<tag>[:<val>]...][> | <N>]`, and everything after the first whitespace is the message verbatim.
- `/x/<alias>` — Recursively resolves `rb:v2:alias:<name>` in Redis (`/` maps to `default`, up to depth 42) until a `<prefix>/<model>` is reached (e.g. `/x/g`, or `/x set /todo` which falls back to `/` when unset). Specifying `/<route>` skips Stage 1 pure utility short-circuit commands.
- `/x#<tag>` / `/x#<key>:<value>` — Bare `#<tag>` attaches system instructions (`rb:v2:prompt:<tag>`) in writing order, or routes via `rb:v2:alias:#<tag>` when no `/alias` is given; `#zh`/`#en` overrides output language for a single message; `#<key>:<value>` supplies command/provider options (`#vs:<alias>`, `#judge:<alias>`) without querying Redis. Bare `/x#` (or `/x/g#`) escapes command matching.
- `/x>` / `/x<N>` — Placed at header tail (e.g. `/x> msg`, `/x/g> msg`, `/x/g#concise<12> msg`) to enable multi-turn Redis conversation context (`rb:v2:ctx:<qq>:<group>`, capped `-42..-1`, TTL `2h` / `7200s`, default `7`). Language preference persists in `rb:v2:pref:<qq>:global` / `rb:v2:pref:<qq>:<group>` via `/x lang [zh|en|reset]`.
- **Redis v2 keyspace (`rb:v2:`)**: `rb:v2:meta` (Hash), `rb:v2:kv:<name>`, `rb:v2:alias:<name>`, `rb:v2:prompt:<tag>`, `rb:v2:cfg:<name>`, `rb:v2:audit:<kind>:<name>` (List capped `-42..-1`), `rb:v2:pref:<qq>:global` & `rb:v2:pref:<qq>:<group>`, `rb:v2:ctx:<qq>:<group>` (capped `-42..-1`, TTL `2h` / `7200s`), `rb:v2:usage:<qq>:<group>` (TTL `30d`), `rb:v2:logs:<scope>` (TTL `1h`), `rb:v2:watch:<qq>`, `rb:v2:vote:<group>` (TTL `24h`), `rb:v2:quote:<group>` (Hash with `_seq` + quote IDs, pruned at `100`), `rb:v2:todo:<scope>`.

### Supported Model Prefixes

| Prefix | Backend | Notes |
|---|---|---|
| `gemini/<model>[$variant]` | Google AI Studio (`genai`, default `v1beta` via `GOOGLE_GENAI_API_VERSION`) | Enables `GoogleSearch`, `URLContext`, `CodeExecution` for text models; auto-enables `TEXT`+`IMAGE` output and optional `#ratio:` / `#size:` / `#bg:` / `#task:` / `#search` tags for native image models (`gemini-nano-banana-3`, `gemini-nano-banana-2.1`, `nano-banana-pro-preview`, `*-image*`); maps `$variant` (`minimal`..`xhigh`) to `ThinkingConfig` |
| `opencode/<provider>/<model>[$variant]` | OpenCode v2 server | Creates `piovium` session, sends prompt (`ref\n---\nmsg`), waits, reads latest assistant message (legacy `/<variant>` also supported) |
| `agent/<model>[@provider][$variant]` | OpenRouter | Enables OpenRouter server tools (`openrouter:web_search`, `openrouter:web_fetch`, `openrouter:datetime`) |
| `jev/<model>` | OpenRouter Alpha Decisions | Evaluates YAML questions from `#tag` instruction against `ref` / `msg` state |
| `<model>[@provider][$variant]` | OpenRouter | Standard chat completions with optional `provider.only` and `reasoning.effort` |

## Environment Variables

| Variable | Description |
|---|---|
| `PORT` | HTTP server port (default `3000`) |
| `LOG_LEVEL` | Structured JSON log level: `debug`, `info`, `warn`, `error` (default `info`) |
| `REDIS_URL` / `REDIS_PRIVATE_URL` / `VALKEY_URL` | Redis connection URL (default `redis://localhost:6379`; supports IPv6 and `?family=0\|4\|6`) |
| `OPENROUTER_API_KEY` | OpenRouter API key |
| `GOOGLE_GENERATIVE_AI_API_KEY` | Google AI Studio API key (also falls back to `GEMINI_API_KEY` / `GOOGLE_API_KEY`) |
| `GOOGLE_GENAI_API_VERSION` | Optional Gemini Developer API version override (default `v1beta`) |
| `OPENCODE_URL` | Base URL of OpenCode v2 server |
| `OPENCODE_SERVER_PASSWORD` | Password for OpenCode Basic Auth (`opencode:<password>`) |
| `API_TOKEN` / `RACHIBOT_API_TOKEN` | Optional Bearer token protecting `POST /` |
| `TELEGRAM_WEBHOOK_SECRET` | Optional `X-Telegram-Bot-Api-Secret-Token` check for Telegram webhook |
| `MEMOS_WEBHOOK_SECRET` | Optional `Authorization: Bearer` / `X-Memos-Secret` check for `POST /memos` |
| `RATE_LIMIT_PER_MIN` | Optional per-user requests-per-minute GCRA rate limiter (`0` = disabled) |
| `BOT_TOKEN` | Telegram Bot token (webhook `POST /<BOT_TOKEN>` and `cmd/bot` polling) |
| `FUZZY_MATCH_URL` | Card fuzzy-match endpoint for `/7s` and `/card` |
| `CER` | When non-empty, fetches live beta game version for card rendering |
| `MEMOS_URL` / `MEMOS_TOKEN` | Memos instance URL and Bearer token |
| `GITHUB_TOKEN` | GitHub PAT for `/x guyu` / `/x gy` PR lookup |
| `LOL_API_TOKEN` | Optional Esports LOL match API token (`Authorization` header; falls back to Redis `$lol`) |
| `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY`, `S3_BUCKET`, `S3_ENDPOINT`, `S3_REGION` | Main S3 bucket for generated images (`S3_REGION` defaults to `"auto"`) |
| `LOGS_S3_ACCESS_KEY_ID`, `LOGS_S3_SECRET_ACCESS_KEY`, `LOGS_S3_BUCKET`, `LOGS_S3_ENDPOINT`, `LOGS_S3_REGION` | Logs S3 bucket for `/x logs` / `/x log` (`LOGS_S3_REGION` defaults to `"auto"`) |
| `ALIBABA_CLOUD_ACCESS_KEY_ID` (fallback `ALIBABA_CLOUD_ACCESS_KEY_Id`), `ALIBABA_CLOUD_ACCESS_KEY_SECRET`, `ALIBABA_CLOUD_SECURITY_TOKEN` | Alibaba Cloud BSS credentials (and optional STS token) for `/x ly` / `/x yy` / `/x 💰💰` balance lookup |
| `OTEL_EXPORTER_OTLP_ENDPOINT` / `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` / `OTEL_TRACES_EXPORTER` | Enables OTLP/HTTP trace export when endpoint is set (`OTEL_TRACES_EXPORTER=none` disables) |
| `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT` / `OTEL_METRICS_EXPORTER` | Enables OTLP/HTTP runtime memory & pipeline metrics export (`otlp`, 60s interval; `none` disables) |
| `OTEL_EXPORTER_OTLP_PROTOCOL` / `OTEL_EXPORTER_OTLP_TRACES_PROTOCOL` | Optional OTLP transport protocol (`http/protobuf`; warns if `grpc`) |
| `OTEL_EXPORTER_OTLP_HEADERS`, `OTEL_SERVICE_NAME`, `OTEL_SDK_DISABLED` | Optional OTLP auth headers, service name override, and SDK kill switch |

## Container Deployment (Google Distroless)

The multi-target [Dockerfile](Dockerfile) builds a static `CGO_ENABLED=0` binary into `gcr.io/distroless/static-debian12:nonroot`:

- **Targets**: Final default stage is `server` (`cmd/server`), with optional `--target bot` (`cmd/bot`) and `--target migrate` (`cmd/migrate`), built reproducibly with standard Docker layer caching.
- **Networking & probes**: Listens dual-stack on `:$PORT` (default `3000`), exposes `/readyz` for readiness checks, and supports private-network Redis URLs (`REDIS_PRIVATE_URL`, IPv6, `?family=0|4|6`).
- **Runtime footprint**: Runs as unprivileged `nonroot:nonroot` user with embedded `time/tzdata`, defaults to `GOGC=50 GOMEMLIMIT=96MiB`, and emits single-line JSON logs.

## CI & Verification

GitHub Actions (`.github/workflows/ci.yml`) runs `gofmt`, `go mod verify`, `go vet`, `go test -race -covermode=atomic -coverprofile=coverage.out ./...`, 2s fuzz smoke runs, `go build -trimpath ./cmd/server ./cmd/bot ./cmd/migrate`, `golangci-lint` (configured via `.golangci.yml`), and `govulncheck ./...`.

```bash
go run ./cmd/server
go run ./cmd/bot
go run ./cmd/migrate --dry-run
go test -race ./...
go test -fuzz='^FuzzParse$' -fuzztime=5s ./internal/dsl
go vet ./...
golangci-lint run
go build ./cmd/server ./cmd/bot ./cmd/migrate
```
