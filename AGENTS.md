# AGENTS.md

Engineering guide for AI coding agents working on `rachibot`.

## Toolchain & Deployment

- **Language & Version**: Go `1.27.4` (pinned in `mise.toml` and `go.mod`).
- **Lint & CI**: Strict `golangci-lint` v2 rules in `.golangci.yml`; GitHub Actions workflow in `.github/workflows/ci.yml` (`test` including fuzz smoke tests, `lint`, `security` via `govulncheck`).
- **Container**: Google Distroless multi-stage/multi-target build in `Dockerfile` (`server` final stage and `--target bot`, `golang:1.27-bookworm` -> `gcr.io/distroless/static-debian12:nonroot`, `CGO_ENABLED=0`, embedded `time/tzdata`, default `GOGC=50 GOMEMLIMIT=96MiB`).
- **Entrypoints**:
  - `cmd/server` — HTTP server (`GET /`, `GET /readyz`, `POST /`, `POST /api/v1/chat/completions`, `POST /<BOT_TOKEN>`, `POST /memos`)
  - `cmd/bot` — Telegram Bot long-polling runner (`getUpdates`)

## Dependency Policy

Only use **Go stdlib** and **official vendor / authoritative organization SDKs**. Do not add unofficial community frameworks (e.g., Gin/Fiber/Telebot/Resty):

- Storage & Config: `github.com/redis/go-redis/v9`, `github.com/aws/aws-sdk-go-v2/...`, `go.yaml.in/yaml/v3`
- AI Providers: `google.golang.org/genai`, `github.com/OpenRouterTeam/go-sdk`
- Utilities & Telemetry: `github.com/google/uuid`, `golang.org/x/net`, `golang.org/x/sync`, `go.opentelemetry.io/otel/...`, `go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp`
- Stdlib `net/http` is used intentionally for the HTTP server, Telegram Bot API, Memos API, GitHub API, Alibaba Cloud BSS OpenAPI (`ACS3-HMAC-SHA256`), and OpenCode v2 HTTP API (`@opencode/client` v2 wire protocol, since `sst/opencode-sdk-go` targets OpenCode v1).

## Architecture & Package Map

- `internal/config` — Environment variable loading and tuned HTTP client factories (`NewHTTPClient`, SSRF-safe `NewSafePublicHTTPClient`).
- `internal/bg` — Bounded background worker `Pool` (64-slot bulkhead, lifecycle context, OTel span linking, panic recovery, graceful `Wait`), TTL idempotency `Deduper`, and per-user `RateLimiter`.
- `internal/cards` — Genius Invokation TCG card fuzzy-matching & image rendering adapter decoupled from Telegram.
- `internal/model` — Core domain ADTs (`Response` and `Part` sealed Sum Types with Redis-compatible `Message` JSON marshaling, `Request`, `CatalogEntry`, `DomainError` with `slog.LogValuer`, `HTTPError`, `UUIDv7`, `StripANSI`, `TruncateRunes`, `DrainBody`).
- `internal/dsl` — Pure zero-I/O, zero-regex LL(1) DSL parser (`doc.go`, `parse.go`, `TagSet` monoid, `FormatHeader`) and streaming HTML tokenizer (`html.go`) with property-based fuzz tests.
- `internal/store` — `KVStore` / `ObjectStore` ports, centralized Redis key builders (`keys.go`), and `go-redis/v9` (pipelined `MGet` / `AppendCappedList`) + AWS SDK v2 S3 adapters.
- `internal/memos` — Memos `/api` REST client.
- `internal/provider` — Sealed `Target` Sum Types (`GeminiTarget`, `OpenRouterTarget`, `OpenCodeTarget`, `JevTarget`), `ImageOptions` monoid & narrow provider ports (`GeminiProvider`, `OpenRouterProvider`, `OpenCodeProvider`, `Decider`).
- `internal/command` — Value-immutable Stage 1 short-circuit registry (`registry.go`, `cmd_*.go`), `EnrichResult` monoid (`enrich.go`), pure cores (`lol.go`, `market.go`, `util.go`, `dev.go`), shared HTTP helpers (`http.go`), embedded `help.md`, and deterministic `Clock` injection.
- `internal/pipeline` — Multi-pass immutable IR orchestrator (`pipeline.go`, `plan.go`, `eval.go`) with `ResolvedAIPlan`, `O(cycle)` alias guard, safe retry filtering, exhaustive `Target` dispatch, and concurrent Memos archival / 90s fallback.
- `internal/telegram` — Zero-regex Telegram Bot API client (`/7s`, `/card`, `/x`, webhook & polling) with `UpdateID` deduplication via `bg.Deduper`.
- `internal/server` — `net/http` router, readiness probe (`/readyz`), idempotent webhooks (`bg.Deduper`), and HTTP `DomainError` mapping.
- `internal/telemetry` — Structured single-line JSON `log/slog` logger (`time`, lowercase `level`, `message`, `trace_id`/`span_id`) and optional OTLP/HTTP OpenTelemetry tracing & runtime/request metrics.
- `internal/app` — Shared composition root (`app.New`, `App.Drain`, `App.Close`) for `cmd/server` and `cmd/bot`.
- `arch_test.go` — Architectural fitness tests enforcing Clean/Hexagonal import boundaries across `internal/*`.

### Design & Performance Principles

1. **Make Illegal States Unrepresentable (ADT / Sum Types)** — Incoming `model.Request` parses upfront into typed `dsl.Invocation`, `provider.Target`, `model.Part`, `model.Response`, and `telegram.botCommand` sealed Sum Types so cross-provider or mutually-exclusive fields cannot exist.
2. **Algebraic Monoids & Multi-Pass Immutable IR** — `TagSet.Merge`/`Without`, `ImageOptions.Merge`, and `EnrichResult.Merge` obey monoid laws; `pipeline` lowers immutably through `Parse -> TagRoute -> ShortCircuit (no /model) -> Builtins -> Enrich -> ResolveChain -> Context/Instructions -> Eval (concurrent Memos archival) -> PostProcess` while enforcing `O(cycle)` alias guards and `[0, 42]` context bounds.
3. **Hexagonal Architecture & Deep Modules** — Consumers define minimal typed ports (`store.KVStore`, `server.KVGetter`, `telegram.CardRenderer`, `command.MemoClient`, `command.OpenRouterMeta`, `provider.GeminiProvider`, `provider.OpenRouterProvider`, `provider.OpenCodeProvider`, `provider.Decider`), verified by `arch_test.go`, avoiding shallow pass-through wrappers.
4. **Functional Core, Imperative Shell** — Keep `internal/dsl`, `internal/command/lol.go`, `internal/pipeline/plan.go`, `parseBotCommand`, formatting, and model-spec splitting pure (`net/http`-free) with algebraic, table-driven, and fuzz tests.
5. **CALM Idempotence & Structured Concurrency** — Webhook/polling retries are suppressed monotonically by `bg.Deduper`; detached background work uses `internal/bg.Pool` (`64` slots, `panic` recovery, `sync.WaitGroup` tracking, and lifecycle `BaseContext` drained with a grace timeout on shutdown).
6. **Low-Allocation & Bounded I/O** — Use `model.TruncateRunes` (zero-alloc), drain bounded HTTP response bodies (`model.DrainBody`) for keep-alive reuse, stream bounded `io.LimitReader` bodies directly through `html.NewTokenizer` / `json.NewDecoder`, share one compact `config.NewBaseTransport` across trusted HTTP/S3 clients, cap fan-out concurrency with `errgroup.SetLimit(8)`, pool SSE proxy buffers with `sync.Pool`, and reuse cached SDK/HTTP clients.

## Compatibility Invariants

- **Redis key schema**: `key:<k>`, `key:<k>:history` (capped to `-42..-1`), `key:/<alias>`, `key:#<tag>`, `feature:<qq>`, `context:<qq>:<group>` (capped `-42..-1`, TTL `3600s`), `usage:<qq>:<group>:last`, `logs:<group>` (TTL `3600s`), `watch:<qq>`, `vote:<group>` (TTL `86400s`), `quotes:<group>` (capped `-100..-1`).
- **Limits & defaults**: `42` max short-command rune length / alias chain depth / max context turns / history cap; default context length `7`; `137`-rune context summary truncation; `90s` Memos timeout race.
- **Headers & encoding**: Set `X-Images` when returning generated image URLs; slice Telegram replies by **runes** (`<= 4096`), never bytes.
- **Redis Nil**: `KVStore.Get` and `KVStore.HGet` return `("", false, nil)` on `redis.Nil`.

## Verification Commands

```bash
go test -race ./...
go vet ./...
golangci-lint run
go build ./cmd/server ./cmd/bot
```
