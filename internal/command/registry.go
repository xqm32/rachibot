// Package command executes Stage 1 short-circuit commands and Stage 2 prompt enrichers.
package command

import (
	"context"
	"net/http"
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

// ShortCommand defines a declarative Stage 1 command entry in the dispatch registry.
type ShortCommand struct {
	Name      string
	AllowLong bool
	Match     func(inv dsl.Invocation) bool
	Run       func(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error)
}

var defaultShortCommands = []ShortCommand{
	{Name: "tags", AllowLong: true, Match: exactMsg("tags"), Run: func(_ context.Context, _ *Deps, inv dsl.Invocation) (model.Response, error) {
		return textResp(strings.Join(inv.Tags.Keys(), ", ")), nil
	}},
	{Name: "labels", AllowLong: true, Match: exactMsg("labels"), Run: handleLabels},
	{Name: "set", AllowLong: true, Match: hasWord("set"), Run: handleSet},
	{Name: "get_history", AllowLong: true, Match: hasWord("get history"), Run: handleGetHistory},
	{Name: "get", AllowLong: true, Match: hasWord("get"), Run: handleGet},
	{Name: "logs", AllowLong: true, Match: hasWord("logs"), Run: handleLogs},
	{Name: "log", AllowLong: true, Match: hasWord("log"), Run: handleLog},
	{Name: "memo", AllowLong: true, Match: hasWord("memo"), Run: handleMemo},
	{Name: "echo", AllowLong: true, Match: hasWord("echo"), Run: func(_ context.Context, _ *Deps, inv dsl.Invocation) (model.Response, error) {
		return handleEcho(inv)
	}},
	{Name: "compile", AllowLong: true, Match: hasWord("compile"), Run: handleCompile},

	{Name: "ping", Match: exactMsg("ping"), Run: func(_ context.Context, _ *Deps, _ dsl.Invocation) (model.Response, error) {
		return textResp("pong"), nil
	}},
	{Name: "snapshot", Match: exactMsg("snapshot"), Run: handleSnapshot},
	{Name: "enable", Match: hasWord("enable"), Run: func(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
		return handleToggleFeature(ctx, d, inv, true)
	}},
	{Name: "disable", Match: hasWord("disable"), Run: func(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
		return handleToggleFeature(ctx, d, inv, false)
	}},
	{Name: "features", Match: exactMsg("features"), Run: handleFeatures},
	{Name: "rooms", Match: func(inv dsl.Invocation) bool { return inv.Msg == "rooms" || inv.Msg == "r" }, Run: handleRooms},
	{Name: "guyu", Match: func(inv dsl.Invocation) bool { return inv.Msg == "guyu" || inv.Msg == "gy" }, Run: func(ctx context.Context, d *Deps, _ dsl.Invocation) (model.Response, error) {
		return handleGuyu(ctx, d)
	}},
	{Name: "http_cat", Match: func(inv dsl.Invocation) bool { return isThreeDigits(inv.Msg) }, Run: func(_ context.Context, _ *Deps, inv dsl.Invocation) (model.Response, error) {
		return textResp("https://http.cat/" + inv.Msg + ".jpg"), nil
	}},
	{Name: "ip", Match: hasWord(".ip"), Run: handleIP},
	{Name: "resolve", Match: hasWord(".resolve"), Run: handleResolve},
	{Name: "list_models", Match: hasWord("list models"), Run: handleListModels},
	{Name: "esports", Match: func(inv dsl.Invocation) bool {
		for _, p := range []string{"lolm", "csm", "valm"} {
			if _, ok := matchWord(inv.Msg, p); ok {
				return true
			}
		}
		return false
	}, Run: handleEsportsMatches},
	{Name: "decks", Match: func(inv dsl.Invocation) bool {
		return inv.Msg == "来点儿牌组" || inv.Msg == "来点牌组" || inv.Msg == "牌组" || inv.Msg == "decks" || inv.Msg == "d"
	}, Run: func(ctx context.Context, d *Deps, _ dsl.Invocation) (model.Response, error) {
		return handleDecks(ctx, d)
	}},
	{Name: "usage", Match: exactMsg("usage"), Run: handleUsage},
	{Name: "credits", Match: exactMsg("credits"), Run: func(ctx context.Context, d *Deps, _ dsl.Invocation) (model.Response, error) {
		return handleCredits(ctx, d)
	}},
	{Name: "aliyun_balance", Match: func(inv dsl.Invocation) bool {
		return inv.Msg == "💰💰" || inv.Msg == "ly" || inv.Msg == "yy"
	}, Run: handleAliyunBalance},
	{Name: "memo_poll", Match: func(inv dsl.Invocation) bool { return inv.Ref != "" && inv.Msg == "m" }, Run: handleMemoPoll},
	{Name: "market_quotes", AllowLong: true, Match: isMarketQuery, Run: handleMarketQuotes},
	{Name: "fx", Match: isFXQuery, Run: handleFX},
	{Name: "weather", Match: isWeatherCommand, Run: handleWeather},
	{Name: "timestamp", Match: hasWord("ts"), Run: handleTimestamp},
	{Name: "world_clock", Match: isWorldClockQuery, Run: handleWorldClock},
	{Name: "roll", Match: isRollQuery, Run: handleRoll},
	{Name: "pick", AllowLong: true, Match: hasWord("pick"), Run: handlePick},
	{Name: "github_repo", Match: hasWord("gh"), Run: handleGitHubRepo},
	{Name: "arxiv", Match: hasWord("arxiv"), Run: handleArxiv},
	{Name: "steam", Match: hasWord("steam"), Run: handleSteam},
	{Name: "jrrp", Match: func(inv dsl.Invocation) bool { return inv.Msg == "jrrp" || inv.Msg == "今日人品" }, Run: handleJRRP},
	{Name: "jwt", AllowLong: true, Match: hasWord("jwt"), Run: handleJWT},
	{Name: "tldr", Match: hasWord("tldr"), Run: handleTLDR},
	{Name: "v2ex", Match: exactMsg("v2ex"), Run: handleV2EX},
}

func exactMsg(want string) func(dsl.Invocation) bool {
	return func(inv dsl.Invocation) bool { return inv.Msg == want }
}

func hasWord(prefix string) func(dsl.Invocation) bool {
	return func(inv dsl.Invocation) bool {
		_, ok := matchWord(inv.Msg, prefix)
		return ok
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
		if cmd.Match(inv) {
			span.SetAttributes(attribute.String("rachibot.command", cmd.Name))
			r, runErr := cmd.Run(ctx, d, inv)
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
