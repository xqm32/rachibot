# rachibot

Multi-provider AI & utility bot written in Go (`1.27.4`), exposing a unified HTTP command pipeline, Telegram Bot (`webhook` & `polling`), Memos webhook integration, and an OpenRouter proxy endpoint.

## Architecture & Design Principles

`rachibot` is structured around clean software engineering principles with zero unofficial third-party dependencies:

1. **Parse, Don't Validate** — Incoming requests are parsed upfront into typed `dsl.Invocation` (`internal/dsl/parse.go`) and `provider.ModelSpec` (`internal/provider/provider.go`) values rather than mutating raw strings across handlers.
2. **Pipes and Filters** — Every `POST /` request flows through a linear pipeline (`internal/pipeline/pipeline.go`):
   `Parse → #tag→/#tag override → ShortCircuitCommands → PromptEnrichers → AliasResolution → Context & Instructions → Provider.Generate → PostProcess (Usage / Context / S3 Images / Memos)`.
3. **Hexagonal Architecture & Fitness Tests** — Consumers depend strictly on narrow interfaces (`pipeline.KVStore`, `server.KVGetter`, `command.KVStore`, `provider.Provider`, `provider.Decider`, `command.OpenRouterMeta`) instead of concrete adapters or global config, enforced continuously by `arch_test.go`. Domain errors (`model.DomainError`) map cleanly to HTTP status codes (`httpStatusForError`) at the transport boundary.
4. **Functional Core, Imperative Shell** — `internal/dsl` parsing, URL extraction, HTML text extraction, model spec parsing, and formatting are pure, zero-I/O functions covered by table-driven unit tests and native Go fuzz tests (`FuzzParse`, `FuzzExtractURLs`, `FuzzExtractText`, `FuzzDecodeDataURL`).
5. **Structured Concurrency, Resilience & Bulkheads** — If an AI generation exceeds 90 seconds, the pipeline returns the placeholder Memos URL immediately while the background goroutine continues under a unified lifecycle `BaseContext` with `10*time.Minute` timeout, capped by a 64-slot bulkhead semaphore, `panic` recovery, and `sync.WaitGroup` draining (`app.Drain`) on `SIGTERM`. Public URL fetching (`#links`, `#image`, user image URLs) uses an SSRF-hardened `NewSafePublicHTTPClient` that blocks private/loopback/link-local IPs at dial time and limits redirects; `GET /readyz` verifies live Redis connectivity.

### Performance & Memory Engineering

- **Zero-allocation UTF-8 truncation**: `model.TruncateRunes` walks UTF-8 rune boundaries in-place without allocating `[]rune` slices.
- **Streaming HTML extraction**: `ExtractText`, `ExtractCompactText`, and `ExtractElementTextByID` stream bounded `io.LimitReader` HTTP responses directly through `golang.org/x/net/html` without buffering full-page strings.
- **Bounded concurrency, leak prevention & pooled I/O**: Concurrent fan-outs (`rooms`, `logs`, `lol`, `#links`) use `errgroup.SetLimit(8)`; background pipeline/webhook/Telegram goroutines are bounded by 64-slot semaphores with `panic` recovery; `model.DrainBody` drains HTTP bodies for persistent HTTP/1.1 connection reuse; SSE proxy copying reuses 32 KiB buffers via `sync.Pool`; `config.NewHTTPClient` tunes HTTP/2 connection pooling; `genai.Client` is cached and reused across requests.
- **Container memory tuning**: Set `GOMEMLIMIT` (e.g. `GOMEMLIMIT=200MiB`) in container environments to keep Go's GC tightly aligned with memory limits.

### Package Layout

```text
cmd/
  server/             HTTP server entrypoint (webhooks + API + Telegram webhook)
  bot/                Telegram long-polling entrypoint
internal/
  config/             Environment variable loading + isolated & SSRF-safe HTTP client factories
  model/              Shared DTOs, semantic DomainError, HTTPError, UUIDv7, ANSI stripping, TruncateRunes, DrainBody
  dsl/                Pure zero-I/O DSL parser & streaming HTML extractor (unit + fuzz tested)
  store/              KVStore / ObjectStore ports, Redis key builders, pipelined Redis & S3 adapters
  memos/              Memos /api REST client
  provider/           ModelSpec parser + Gemini / OpenRouter / OpenCode adapters
  command/            Declarative Stage 1 short-circuit registry, Stage 2 enrichers, Clock injection, help.md
  pipeline/           Core orchestration & 90s Memos fallback race
  telegram/           Telegram Bot API client (/7s, /card, /x)
  server/             net/http ServeMux router, /readyz readiness probe, webhooks, HTTP error mapping
  telemetry/          Structured JSON log/slog setup & OTLP/HTTP OpenTelemetry tracing
  app/                Shared composition root & bounded shutdown drain
arch_test.go          Architectural fitness tests enforcing internal package dependency boundaries
```

## Dependencies (Stdlib + Official / Authoritative Only)

| Capability | Package |
|---|---|
| HTTP server, Telegram Bot API, Memos, GitHub, OpenCode v2 HTTP API | Go stdlib (`net/http`, `embed`, `time/tzdata`) |
| HTML text extraction (`#js_content`, `tc39.es`, `#cheerio`, `xkcd`) | `golang.org/x/net/html` |
| Structured concurrent fan-out | `golang.org/x/sync/errgroup` |
| UUIDv7 generation | `github.com/google/uuid` |
| Redis / Valkey | `github.com/redis/go-redis/v9` |
| S3 & presigned URLs | `github.com/aws/aws-sdk-go-v2/service/s3` |
| YAML (`$urls`, `jev` schemas) | `go.yaml.in/yaml/v3` |
| Google AI Studio (Gemini) | `google.golang.org/genai` |
| OpenRouter (Chat, Server Tools, Alpha Decisions, Credits, Models) | `github.com/OpenRouterTeam/go-sdk` |
| OpenCode v2 (`@opencode/client` v2.x wire protocol) | Stdlib `net/http` adapter (`internal/provider/opencode`) |
| Alibaba Cloud Account Balance (`ly` / `yy` / `💰💰`) | `github.com/alibabacloud-go/bssopenapi-20171214/v4` |
| Structured Logging & Distributed Tracing | Go stdlib `log/slog`, `go.opentelemetry.io/otel/...`, `otelhttp` |

## Model Routing & Command DSL

- `/<alias>` — Recursively resolves `key:/<alias>` in Redis (up to depth 42) until a `<prefix>/<model>` is reached.
- `#<tag>` / `#<key>:<value>` — Attaches system instructions (`key:#<tag>`) or command labels. If no `/alias` is given, `#tag` first checks `key:/#<tag>`. A bare `#` escapes short-circuit commands.
- `> [msg]` / `<N> [msg]` — Enables multi-turn Redis conversation context (`0..42`, default `7`).

### Supported Model Prefixes

| Prefix | Backend | Notes |
|---|---|---|
| `gemini/<model>[$variant]` | Google AI Studio (`genai`, `v1beta`) | Enables `GoogleSearch`, `URLContext`, `CodeExecution` for text models; auto-enables `TEXT`+`IMAGE` output and optional `#ratio:` / `#size:` / `#bg:` / `#task:` / `#search` tags for native image models (`gemini-nano-banana-3`, `gemini-nano-banana-2.1`, `nano-banana-pro-preview`, `*-image*`); maps `$variant` (`minimal`..`xhigh`) to `ThinkingConfig` |
| `opencode/<provider>/<model>[/<variant>]` | OpenCode v2 server | Creates `piovium` session, sends prompt (`ref\n---\nmsg`), waits, reads latest assistant message |
| `agent/<model>[@provider][$variant]` | OpenRouter | Enables OpenRouter server tools (`openrouter:web_search`, `openrouter:web_fetch`, `openrouter:datetime`) |
| `jev/<model>` | OpenRouter Alpha Decisions | Evaluates YAML questions from `#tag` instruction against `ref` / `msg` state |
| `<model>[@provider][$variant]` | OpenRouter | Standard chat completions with optional `provider.only` and `reasoning.effort` |

## Environment Variables

| Variable | Description |
|---|---|
| `PORT` | HTTP server port (default `3000`) |
| `LOG_LEVEL` | Structured JSON log level: `debug`, `info`, `warn`, `error` (default `info`) |
| `REDIS_URL` / `VALKEY_URL` | Redis connection URL (default `redis://localhost:6379`) |
| `OPENROUTER_API_KEY` | OpenRouter API key |
| `GOOGLE_GENERATIVE_AI_API_KEY` | Google AI Studio API key (also falls back to `GEMINI_API_KEY` / `GOOGLE_API_KEY`) |
| `OPENCODE_URL` | Base URL of OpenCode v2 server |
| `OPENCODE_SERVER_PASSWORD` | Password for OpenCode Basic Auth (`opencode:<password>`) |
| `BOT_TOKEN` | Telegram Bot token (webhook `POST /<BOT_TOKEN>` and `cmd/bot` polling) |
| `FUZZY_MATCH_URL` | Card fuzzy-match endpoint for `/7s` and `/card` |
| `CER` | When non-empty, fetches live beta game version for card rendering |
| `MEMOS_URL` / `MEMOS_TOKEN` | Memos instance URL and Bearer token |
| `GITHUB_TOKEN` | GitHub PAT for `guyu` / `gy` PR lookup |
| `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY`, `S3_BUCKET`, `S3_ENDPOINT`, `S3_REGION` | Main S3 bucket for generated images |
| `LOGS_S3_ACCESS_KEY_ID`, `LOGS_S3_SECRET_ACCESS_KEY`, `LOGS_S3_BUCKET`, `LOGS_S3_ENDPOINT`, `LOGS_S3_REGION` | Logs S3 bucket for `logs` / `log` |
| `OTEL_EXPORTER_OTLP_ENDPOINT` / `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` | Enables OTLP/HTTP trace export when set (disabled cleanly when unset) |
| `OTEL_EXPORTER_OTLP_HEADERS`, `OTEL_SERVICE_NAME`, `OTEL_SDK_DISABLED` | Optional OTLP auth headers, service name override, and SDK kill switch |

## Container Deployment (Google Distroless)

The included [Dockerfile](Dockerfile) builds a static `CGO_ENABLED=0` binary into `gcr.io/distroless/static-debian12:nonroot`:

- Runs as unprivileged `nonroot:nonroot` user with zero shell or package manager attack surface.
- Uses `time/tzdata` embedded in the Go binary so `Asia/Shanghai` formatting works inside `distroless/static`.
- Configure the listening port via `PORT` (default `3000`).

## CI & Verification

GitHub Actions (`.github/workflows/ci.yml`) runs `go vet`, `go test -race -coverprofile=coverage.out ./...`, `go build ./cmd/server ./cmd/bot`, and `golangci-lint` (configured via `.golangci.yml`).

```bash
go run ./cmd/server
go run ./cmd/bot
go test -race ./...
go test -fuzz=FuzzParse -fuzztime=5s ./internal/dsl
go test -bench=. -benchmem ./...
go vet ./...
golangci-lint run
go build ./cmd/server ./cmd/bot
```
