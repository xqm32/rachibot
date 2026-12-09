// Package command executes Stage 1 short-circuit commands and Stage 2 prompt enrichers.
package command

import (
	"context"
	"net/http"
	"slices"
	"strings"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
)

const maxShortRespBytes = 4 << 20 // 4 MiB

var (
	commandTracer = otel.Tracer("rachibot/command")
	shanghaiLoc   = mustLoadShanghai()
)

func mustLoadShanghai() *time.Location {
	loc, err := time.LoadLocation("Asia/Shanghai")
	if err != nil {
		return time.FixedZone("CST", 8*3600)
	}
	return loc
}

// ObjectStore defines the object storage operations required by logs/log commands.
type ObjectStore interface {
	List(ctx context.Context, prefix string) ([]store.ObjectInfo, error)
	GetJSON(ctx context.Context, key string, dst any) error
	PresignGet(ctx context.Context, key string, expiry time.Duration) (string, error)
}

// MemoClient defines the Memos operations required by memo/m/#links commands.
type MemoClient interface {
	BaseURL() string
	Configured() bool
	MemoURL(name string) string
	Create(ctx context.Context, content string) (string, error)
	GetContent(ctx context.Context, name string) (string, error)
}

// OpenRouterMeta abstracts catalog and credit queries for Stage 1 commands.
type OpenRouterMeta interface {
	ListModels(ctx context.Context) ([]model.CatalogEntry, error)
	GetCredits(ctx context.Context) (totalCredits, totalUsage float64, err error)
}

// Deps bundles the narrow external ports and settings needed by command handlers.
type Deps struct {
	KV               store.KVStore
	LogsS3           ObjectStore
	Memos            MemoClient
	OpenRouter       OpenRouterMeta
	GitHubToken      string
	GoogleAPIKey     string
	HTTPClient       *http.Client
	PublicHTTPClient *http.Client
	BalanceFn        func() (string, error)
	Clock            func() time.Time
}

func (d *Deps) http() *http.Client {
	if d.HTTPClient != nil {
		return d.HTTPClient
	}
	return http.DefaultClient
}

func (d *Deps) publicHTTP() *http.Client {
	if d.PublicHTTPClient != nil {
		return d.PublicHTTPClient
	}
	return d.http()
}

func (d *Deps) now() time.Time {
	if d.Clock != nil {
		return d.Clock()
	}
	return time.Now()
}

type shortRunner func(ctx context.Context, d *Deps) (model.Response, error)

// ShortCommand defines a declarative Stage 1 command entry in the dispatch registry.
// Bind parses inv once and returns a bound runner carrying the typed arguments.
type ShortCommand struct {
	Name      string
	AllowLong bool
	Bind      func(inv dsl.Invocation) (shortRunner, bool)
}

var defaultShortCommands = []ShortCommand{
	{Name: "tags", AllowLong: true, Bind: bindExact(func(_ context.Context, _ *Deps, inv dsl.Invocation) (model.Response, error) {
		return textResp(strings.Join(inv.Tags.Keys(), ", ")), nil
	}, "tags")},
	{Name: "labels", AllowLong: true, Bind: bindExact(handleLabels, "labels")},
	{Name: "set", AllowLong: true, Bind: bindWord("set", handleSet)},
	{Name: "get_history", AllowLong: true, Bind: bindWord("get history", handleGetHistory)},
	{Name: "get", AllowLong: true, Bind: bindWord("get", handleGet)},
	{Name: "logs", AllowLong: true, Bind: bindWord("logs", handleLogs)},
	{Name: "log", AllowLong: true, Bind: bindWord("log", handleLog)},
	{Name: "memo", AllowLong: true, Bind: bindWord("memo", handleMemo)},
	{Name: "echo", AllowLong: true, Bind: bindWord("echo", handleEcho)},
	{Name: "compile", AllowLong: true, Bind: bindWord("compile", handleCompile)},

	{Name: "ping", Bind: bindExact(func(_ context.Context, _ *Deps, _ dsl.Invocation) (model.Response, error) {
		return textResp("pong"), nil
	}, "ping")},
	{Name: "snapshot", Bind: bindExact(handleSnapshot, "snapshot")},
	{Name: "enable", Bind: bindWord("enable", func(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
		return handleToggleFeature(ctx, d, inv, rest, true)
	})},
	{Name: "disable", Bind: bindWord("disable", func(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
		return handleToggleFeature(ctx, d, inv, rest, false)
	})},
	{Name: "features", Bind: bindExact(handleFeatures, "features")},
	{Name: "rooms", Bind: bindExact(handleRooms, "rooms", "r")},
	{Name: "guyu", Bind: bindExact(handleGuyu, "guyu", "gy")},
	{Name: "http_cat", Bind: bindCond(func(inv dsl.Invocation) bool { return isThreeDigits(inv.Msg) }, func(_ context.Context, _ *Deps, inv dsl.Invocation) (model.Response, error) {
		return textResp("https://http.cat/" + inv.Msg + ".jpg"), nil
	})},
	{Name: "ip", Bind: bindWord(".ip", handleIP)},
	{Name: "resolve", Bind: bindWord(".resolve", handleResolve)},
	{Name: "list_models", Bind: bindWord("list models", handleListModels)},
	{Name: "esports", Bind: bindParsed(parseEsportsMatchCmd, handleEsportsMatches)},
	{Name: "decks", Bind: bindExact(handleDecks, "来点儿牌组", "来点牌组", "牌组", "decks", "d")},
	{Name: "usage", Bind: bindExact(handleUsage, "usage")},
	{Name: "credits", Bind: bindExact(handleCredits, "credits")},
	{Name: "aliyun_balance", Bind: bindExact(handleAliyunBalance, "💰💰", "ly", "yy")},
	{Name: "memo_poll", Bind: bindCond(func(inv dsl.Invocation) bool { return inv.Ref != "" && inv.Msg == "m" }, handleMemoPoll)},
	{Name: "market_quotes", AllowLong: true, Bind: bindParsed(func(inv dsl.Invocation) ([]quoteQuery, bool) {
		return parseMarketQuery(inv.Msg)
	}, handleMarketQuotes)},
	{Name: "fx", Bind: bindParsed(func(inv dsl.Invocation) (fxQuery, bool) {
		return parseFXQuery(inv.Msg)
	}, handleFX)},
	{Name: "weather", Bind: bindParsed(func(inv dsl.Invocation) (string, bool) {
		return matchWeatherPrefix(inv.Msg)
	}, handleWeather)},
	{Name: "timestamp", Bind: bindWord("ts", handleTimestamp)},
	{Name: "world_clock", Bind: bindParsed(parseWorldClockCmd, handleWorldClock)},
	{Name: "roll", Bind: bindParsed(parseRollCmd, handleRoll)},
	{Name: "pick", AllowLong: true, Bind: bindWord("pick", handlePick)},
	{Name: "github_repo", Bind: bindWord("gh", handleGitHubRepo)},
	{Name: "arxiv", Bind: bindWord("arxiv", handleArxiv)},
	{Name: "steam", Bind: bindWord("steam", handleSteam)},
	{Name: "jrrp", Bind: bindExact(handleJRRP, "jrrp", "今日人品")},
	{Name: "jwt", AllowLong: true, Bind: bindWord("jwt", handleJWT)},
	{Name: "tldr", Bind: bindWord("tldr", handleTLDR)},
	{Name: "v2ex", Bind: bindExact(handleV2EX, "v2ex")},
	{Name: "watchlist", AllowLong: true, Bind: bindWord("watch", handleWatch)},
	{Name: "watchlist_short", Bind: bindWord("w", handleWatch)},
	{Name: "todo", AllowLong: true, Bind: bindParsed(parseTodoShortCmd, handleTodoShort)},
	{Name: "vote", AllowLong: true, Bind: bindWord("vote", handleVote)},
	{Name: "quote", AllowLong: true, Bind: bindWord("quote", handleQuote)},
	{Name: "bilibili", AllowLong: true, Bind: bindWord("bv", handleBilibili)},
	{Name: "epic_free", Bind: bindExact(handleEpicFree, "free", "喜加一")},
	{Name: "hoyo_calendar", AllowLong: true, Bind: bindWord("hoyo", handleHoyoCalendar)},
	{Name: "hoyo_calendar_mhy", AllowLong: true, Bind: bindWord("mhy", handleHoyoCalendar)},
	{Name: "hoyo_calendar_zh", AllowLong: true, Bind: bindWord("米哈游日历", handleHoyoCalendar)},
	{Name: "hoyo_calendar_zh2", AllowLong: true, Bind: bindWord("米游日历", handleHoyoCalendar)},
	{Name: "bangumi", Bind: bindWord("bgm", handleBangumi)},
	{Name: "wikipedia", AllowLong: true, Bind: bindWord("wiki", handleWiki)},
	{Name: "tls_cert", Bind: bindWord("tls", handleTLS)},
	{Name: "tls_cert_alias", Bind: bindWord("cert", handleTLS)},
	{Name: "package_info", Bind: bindWord("pkg", handlePkg)},
	{Name: "calc", AllowLong: true, Bind: bindWord("calc", handleCalc)},
	{Name: "cidr", Bind: bindWord("cidr", handleCIDR)},
	{Name: "subnet", Bind: bindWord("subnet", handleCIDR)},
	{Name: "cron", AllowLong: true, Bind: bindWord("cron", handleCron)},
	{Name: "base64_encode", AllowLong: true, Bind: bindWord("b64e", handleB64Encode)},
	{Name: "base64_decode", AllowLong: true, Bind: bindWord("b64d", handleB64Decode)},
	{Name: "hash", AllowLong: true, Bind: bindWord("hash", handleHash)},
	{Name: "uuid", Bind: bindWord("uuid", handleUUID)},
}

func bindExact(fn func(context.Context, *Deps, dsl.Invocation) (model.Response, error), words ...string) func(dsl.Invocation) (shortRunner, bool) {
	return func(inv dsl.Invocation) (shortRunner, bool) {
		if !slices.Contains(words, inv.Msg) {
			return nil, false
		}
		return func(ctx context.Context, d *Deps) (model.Response, error) {
			return fn(ctx, d, inv)
		}, true
	}
}

func bindCond(match func(dsl.Invocation) bool, fn func(context.Context, *Deps, dsl.Invocation) (model.Response, error)) func(dsl.Invocation) (shortRunner, bool) {
	return func(inv dsl.Invocation) (shortRunner, bool) {
		if !match(inv) {
			return nil, false
		}
		return func(ctx context.Context, d *Deps) (model.Response, error) {
			return fn(ctx, d, inv)
		}, true
	}
}

func bindWord(prefix string, fn func(context.Context, *Deps, dsl.Invocation, string) (model.Response, error)) func(dsl.Invocation) (shortRunner, bool) {
	return func(inv dsl.Invocation) (shortRunner, bool) {
		rest, ok := matchWord(inv.Msg, prefix)
		if !ok {
			return nil, false
		}
		return func(ctx context.Context, d *Deps) (model.Response, error) {
			return fn(ctx, d, inv, rest)
		}, true
	}
}

func bindParsed[T any](parse func(dsl.Invocation) (T, bool), fn func(context.Context, *Deps, dsl.Invocation, T) (model.Response, error)) func(dsl.Invocation) (shortRunner, bool) {
	return func(inv dsl.Invocation) (shortRunner, bool) {
		parsed, ok := parse(inv)
		if !ok {
			return nil, false
		}
		return func(ctx context.Context, d *Deps) (model.Response, error) {
			return fn(ctx, d, inv, parsed)
		}, true
	}
}

func matchWord(msg, prefix string) (string, bool) {
	if !strings.HasPrefix(msg, prefix) {
		return "", false
	}
	after := msg[len(prefix):]
	if after == "" {
		return "", true
	}
	r, _ := utf8.DecodeRuneInString(after)
	if !unicode.IsSpace(r) {
		return "", false
	}
	return strings.TrimLeftFunc(after, unicode.IsSpace), true
}

func splitArg(s string) (first, rest string) {
	s = strings.TrimLeftFunc(s, unicode.IsSpace)
	if idx := strings.IndexFunc(s, unicode.IsSpace); idx >= 0 {
		return s[:idx], strings.TrimLeftFunc(s[idx:], unicode.IsSpace)
	}
	return s, ""
}

func isThreeDigits(s string) bool {
	return len(s) == 3 &&
		s[0] >= '0' && s[0] <= '9' &&
		s[1] >= '0' && s[1] <= '9' &&
		s[2] >= '0' && s[2] <= '9'
}

// RunShortCircuit executes Stage 1 commands that return immediately without invoking an AI model.
// If handled is false, the pipeline proceeds to Stage 2 enrichers and AI generation.
func RunShortCircuit(ctx context.Context, d *Deps, inv dsl.Invocation) (resp model.Response, handled bool, err error) {
	if inv.Escaped || inv.Name != "" {
		return nil, false, nil
	}
	ctx, span := commandTracer.Start(ctx, "command.short_circuit")
	defer func() {
		span.SetAttributes(attribute.Bool("rachibot.handled", handled))
		telemetry.EndSpan(span, err)
	}()

	isShort := utf8.RuneCountInString(inv.Msg) < 42
	for _, cmd := range defaultShortCommands {
		if !cmd.AllowLong && !isShort {
			continue
		}
		if run, ok := cmd.Bind(inv); ok {
			span.SetAttributes(attribute.String("rachibot.command", cmd.Name))
			r, runErr := run(ctx, d)
			return r, true, runErr
		}
	}
	return nil, false, nil
}

func textResp(s string) model.Response {
	return model.TextResponse{Text: s}
}

func jsonResp(v any) model.Response {
	return model.JSONResponse{Value: v}
}
