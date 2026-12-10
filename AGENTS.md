# AGENTS.md

Engineering guide for AI coding agents working on `rachibot`.

## Toolchain & Deployment

- **Language & Version**: Go `1.27.4` (pinned in `mise.toml` and `go.mod`).
- **Lint & CI**: Strict `golangci-lint` v2 rules in `.golangci.yml`; GitHub Actions workflow in `.github/workflows/ci.yml` (`test` including fuzz smoke tests, `lint`, `security` via `govulncheck`).
- **Container**: Google Distroless multi-stage/multi-target build in `Dockerfile` (`server` final stage, `--target bot`, and `--target migrate`, `golang:1.27-bookworm` -> `gcr.io/distroless/static-debian12:nonroot`, `CGO_ENABLED=0`, embedded `time/tzdata`, default `GOGC=50 GOMEMLIMIT=96MiB`).
- **Entrypoints**:
  - `cmd/server` — HTTP server (`GET /`, `GET /readyz`, `POST /`, `POST /<BOT_TOKEN>`, `POST /memos`)
  - `cmd/bot` — Telegram Bot long-polling runner (`getUpdates`)
  - `cmd/migrate` — One-shot Redis v1 → `rb:v2:` migration CLI (`--dry-run`, `--cleanup`)

## Dependency Policy

Only use **Go stdlib** and **official vendor / authoritative organization SDKs**. Do not add unofficial community frameworks (e.g., Gin/Fiber/Telebot/Resty):

- Storage & Config: `github.com/redis/go-redis/v9`, `github.com/aws/aws-sdk-go-v2/...`, `go.yaml.in/yaml/v3`
- AI Providers: `google.golang.org/genai`, `github.com/OpenRouterTeam/go-sdk`
- Utilities & Telemetry: `github.com/google/uuid`, `golang.org/x/net`, `golang.org/x/sync`, `go.opentelemetry.io/otel/...`, `go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp`
- Stdlib `net/http` is used intentionally for the HTTP server, Telegram Bot API, Memos API, GitHub API, Alibaba Cloud BSS OpenAPI (`ACS3-HMAC-SHA256`), and OpenCode v2 HTTP API (`@opencode/client` v2 wire protocol, since `sst/opencode-sdk-go` targets OpenCode v1).

## Architecture & Package Map

- `internal/netguard` — Pure stdlib SSRF guard & safe dial control (`IsBlockedIP`, `Control`).
- `internal/i18n` — Pure stdlib AST/types-verified bilingual localization (`zh` default + `en`, no auto-sniffing).
- `internal/ui` — Pure stdlib + `i18n` proportional-font, QQ/Telegram multi-surface presentation primitives (`Divider`, `Section`, `Title`, `KV`, `Meta`, `Bar`, `CompactCount`, `CompactMetric`, `Usage`, `Card`).
- `internal/config` — Environment variable loading and tuned HTTP client factories (`NewHTTPClient`, SSRF-safe `NewSafePublicHTTPClient`).
- `internal/bg` — Bounded background worker `Pool` (64-slot bulkhead, lifecycle context, OTel span linking, panic recovery, graceful `Drain`), bounded semaphore `Limiter`, jitter backoff helpers, TTL idempotency `Deduper`, and per-user `RateLimiter`.
- `internal/cards` — Genius Invokation TCG card fuzzy-matching & image rendering adapter decoupled from Telegram (with TTL-cached version lookup and SSRF-safe image download client).
- `internal/model` — Core domain ADTs (`Response` with `ActionButton` inline actions and `ImagesResponse.Text` for Telegram, plus `Part` sealed Sum Types with Redis-compatible `Message` JSON marshaling), `Request` (including `RefAuthor`), `CatalogEntry`, `ErrorKind` / `DomainError` with `slog.LogValuer`, `HTTPError`, `UUIDv7`, `StripANSI`, `TruncateRunes`, `DrainBody`, `NormalizeMIME`.
- `internal/dsl` — Pure zero-I/O, zero-regex LL(1) DSL parser (`doc.go`, `parse.go`, `TagSet`, `FormatHeader`) and streaming HTML tokenizer (`html.go`) with property-based fuzz tests.
- `internal/store` — `KVStore` / `ObjectStore` ports, centralized `rb:v2:` Redis key builders (`keys.go`), atomic CAS (`UpdateScalar` / `UpdateJSON`), `MigrateV1ToV2` (`migrate.go`), and `go-redis/v9` (pipelined `MGet` / `AppendCappedList` / `RecordUsage`, bounded `Scan`) + AWS SDK v2 S3 adapters.
- `internal/memos` — Memos `/api` REST client.
- `internal/provider` — Sealed `Target` Sum Types (`GeminiTarget`, `OpenRouterTarget`, `OpenCodeTarget`, `JevTarget`), `ImageOptions` & narrow provider ports (`GeminiProvider`, `OpenRouterProvider`, `OpenCodeProvider`, `Decider`).
- `internal/command` — Stage 1 short-circuit registry (`registry.go`, `cmd_{community,gaming,geek,hoyo,kv,logs,market,meta,network,ops,quote,steam,todo,todo_ai,util,vote,watch}.go`), `PromptDelta` & `EnrichOutcome` (`ShortCircuitOutcome`, `ContinueOutcome`) (`enrich.go`), pure/domain helpers (`lol.go`, `market.go`, `calc.go`, `util.go`, `dev.go`, `ops.go`, `geek.go`, `todo.go`, `todo_ai.go`, `community.go`, `hoyo.go`, `steam.go`, `usage.go`), Aliyun BSS signer (`aliyun.go`), shared HTTP helpers (`http.go`), bilingual `help_zh.md` / `help_en.md` (`help.go`), and deterministic `Clock` injection.
- `internal/pipeline` — Multi-pass request orchestrator (`pipeline.go`, `state.go`, `plan.go`, `eval.go`, `race.go`) with locale resolution, `ResolvedAIPlan`, `O(cycle)` alias guard, safe retry filtering, exhaustive `Target` dispatch, and async Memos archival / 90s fallback.
- `internal/telegram` — Zero-regex Telegram Bot API client (`bot.go`, `client.go`, `parse.go`, `format.go`, `html.go`, `types.go`) handling `/7s`, `/card`, `/x`, Markdown→HTML + 400 plain-text fallback, inline keyboards + `callback_query`, incoming PDF attachment download, singleflight-coalesced `getMe` bot username check, and `UpdateID` deduplication.
- `internal/server` — `net/http` router, readiness probe (`/readyz`), idempotent webhooks (`bg.Deduper`), `MaxBytesReader` 413 bounds, `nosniff` security headers, and HTTP `DomainError` mapping.
- `internal/telemetry` — Structured single-line JSON `log/slog` logger (`time`, lowercase `level`, `message`, `trace_id`/`span_id`) and optional OTLP/HTTP OpenTelemetry tracing & runtime/GC/request metrics.
- `internal/app` — Shared composition root (`app.NewServer`, `app.NewBot`, `App.Drain`, `App.Close`) for `cmd/server` and `cmd/bot`.
- `arch_test.go` — Architectural, sealed Sum Type exhaustiveness, AST/types-verified `i18n`, safety, and Telegram compact-command sync tests (`TestArchitecturalBoundaries`, `TestSealedSumTypeExhaustiveness`, `TestI18nInvariants`, `TestInternalSafetyInvariants`, `TestTelegramCompactCommandsSync`).

### Design & Performance Principles

1. **Make Illegal States Unrepresentable (ADT / Sum Types)** — Incoming `model.Request` parses upfront into typed `dsl.Invocation`, `provider.Target`, `model.Part`, `model.Response`, and `telegram.botCommand` sealed Sum Types so cross-provider or mutually-exclusive fields cannot exist.
2. **Immutable Multi-Pass Pipeline** — `TagSet.Merge`/`Without`, `PromptDelta.Merge`, and `ComposePostProcessors` combine values immutably without mutating `Invocation` in place; `pipeline` lowers through `Parse -> LocaleResolve -> TagRoute -> ShortCircuit (no /model and no #tag route) -> Builtins -> Enrich -> ResolveChain -> Target/Context/Instructions -> Eval (PostProcess + async Memos archival / 90s fallback)` while enforcing `O(cycle)` alias guards and `[0, 42]` context bounds.
3. **Hexagonal Architecture & Narrow Ports** — Consumers define minimal typed ports (`store.KVStore`, `telegram.CardRenderer`, `command.MemoClient`, `command.OpenRouterMeta`, `provider.GeminiProvider`, `provider.OpenRouterProvider`, `provider.OpenCodeProvider`, `provider.Decider`), verified by `arch_test.go`, avoiding shallow pass-through wrappers.
4. **Functional Core, Imperative Shell** — Keep `internal/dsl`, `internal/i18n`, `internal/netguard`, `internal/command/{lol,market,calc,util,dev,todo,todo_ai}.go`, `internal/pipeline/plan.go`, and `internal/telegram/{parse,format,html}.go` pure (`net/http`- and `regexp`-free) with unit, table-driven, and fuzz tests.
5. **Idempotence & Structured Concurrency** — Webhook/polling retries are suppressed by `bg.Deduper`; detached background work uses `internal/bg.Pool` (`64` slots, `panic` recovery, `sync.WaitGroup` tracking, and lifecycle `BaseContext` drained with a grace timeout in strict DAG order on shutdown).
6. **Low-Allocation & Bounded I/O** — Use `model.TruncateRunes` (zero-alloc), drain bounded HTTP response bodies (`model.DrainBody`) for keep-alive reuse, stream bounded `io.LimitReader` bodies directly through `html.NewTokenizer` / `json.NewDecoder`, share one compact `config.NewBaseTransport` across trusted HTTP/S3 clients, cap fan-out concurrency with `errgroup.SetLimit` (`3` for `steam`, `4` for `lol`/`#links`/quotes/versus, `5` for `hoyo`, `8` for `rooms`/`logs`/`hn`), and reuse cached SDK/HTTP clients.

## Compatibility Invariants

- **Redis key schema (`rb:v2:` namespace; legacy v1 keys remain migrable via `cmd/migrate`)**:
  - Meta, KV & Aliases: `rb:v2:meta` (Hash), `rb:v2:kv:<name>`, `rb:v2:alias:<name>` (`/` maps to `default`), `rb:v2:prompt:<tag>`, `rb:v2:cfg:<name>`, `rb:v2:audit:<kind>:<name>` (List capped to `-42..-1`, `<kind>` in `kv`/`alias`/`prompt`/`cfg`)
  - Preferences (Hash, fields `context`, `cheerio`, `length`, `lang`): `rb:v2:pref:<qq>:global` (DM/global), `rb:v2:pref:<qq>:<group>` (group override)
  - Session State: `rb:v2:ctx:<qq>:<group>` (List capped `-42..-1`, TTL `2h` / `7200s`), `rb:v2:usage:<qq>:<group>` (Hash, fields `last`, `total_calls`, `total_in`, `total_out`, TTL `30d`)
  - Logs & Social: `rb:v2:logs:<scope>` (TTL `3600s` / `1h`), `rb:v2:watch:<qq>`, `rb:v2:vote:<group>` (Hash with `_meta` + `v:<qq>`, TTL `86400s` / `24h`), `rb:v2:quote:<group>` (Hash with `_seq` + quote IDs, pruned at `100`), `rb:v2:todo:<scope>` (`<scope>` is `<qq>` or `group:<group>`)
- **Limits & defaults**: `42` max alias chain depth / max context turns / history cap; default context length `7`; `137`-rune context summary truncation; default locale `zh` (switchable via `lang` or `#en`/`#zh`); `90s` Memos timeout race.
- **Headers & encoding**: Set `X-Images` when returning generated image URLs; slice Telegram replies by **runes** (`<= 4096`), never bytes; QQ `/x` prefix is trimmed upstream before HTTP delivery.
- **Redis Nil**: `KVStore.Get` and `KVStore.HGet` return `("", false, nil)` on `redis.Nil`.

## Verification Commands

```bash
go test -race ./...
go vet ./...
golangci-lint run
go build ./cmd/server ./cmd/bot ./cmd/migrate
```
