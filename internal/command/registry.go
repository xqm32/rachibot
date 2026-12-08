// Package command executes Stage 1 short-circuit commands and Stage 2 prompt enrichers.
package command

import (
	"context"
	"net/http"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
)

const maxShortRespBytes = 10 << 20 // 10 MiB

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

// KVStore defines the minimal KV operations required by command handlers.
type KVStore interface {
	Get(ctx context.Context, key string) (string, bool, error)
	Set(ctx context.Context, key, value string) error
	SetEX(ctx context.Context, key, value string, ttl time.Duration) error
	Del(ctx context.Context, key string) (int64, error)
	RPush(ctx context.Context, key string, values ...string) error
	LRange(ctx context.Context, key string, start, stop int64) ([]string, error)
	LTrim(ctx context.Context, key string, start, stop int64) error
	HGet(ctx context.Context, key, field string) (string, bool, error)
	HSet(ctx context.Context, key, field, value string) (int64, error)
	HGetAll(ctx context.Context, key string) (map[string]string, error)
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
	KV               KVStore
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
	Match     func(inv *dsl.Invocation) bool
	Run       func(ctx context.Context, d *Deps, inv *dsl.Invocation) (model.Response, error)
}

var defaultShortCommands = []ShortCommand{
	{Name: "tags", AllowLong: true, Match: exactMsg("tags"), Run: func(_ context.Context, _ *Deps, inv *dsl.Invocation) (model.Response, error) {
		return textResp(strings.Join(inv.Tags.Values(), ", ")), nil
	}},
	{Name: "labels", AllowLong: true, Match: exactMsg("labels"), Run: handleLabels},
	{Name: "set", AllowLong: true, Match: prefixMsg("set"), Run: handleSet},
	{Name: "get_history", AllowLong: true, Match: prefixMsg("get history"), Run: handleGetHistory},
	{Name: "get", AllowLong: true, Match: prefixMsg("get"), Run: handleGet},
	{Name: "logs", AllowLong: true, Match: prefixMsg("logs"), Run: handleLogs},
	{Name: "log", AllowLong: true, Match: prefixMsg("log"), Run: handleLog},
	{Name: "memo", AllowLong: true, Match: prefixMsg("memo"), Run: handleMemo},
	{Name: "echo", AllowLong: true, Match: prefixMsg("echo"), Run: func(_ context.Context, _ *Deps, inv *dsl.Invocation) (model.Response, error) {
		return handleEcho(inv)
	}},
	{Name: "compile", AllowLong: true, Match: prefixMsg("compile"), Run: handleCompile},

	{Name: "ping", Match: exactMsg("ping"), Run: func(_ context.Context, _ *Deps, _ *dsl.Invocation) (model.Response, error) {
		return textResp("pong"), nil
	}},
	{Name: "snapshot", Match: exactMsg("snapshot"), Run: handleSnapshot},
	{Name: "enable", Match: prefixMsg("enable"), Run: func(ctx context.Context, d *Deps, inv *dsl.Invocation) (model.Response, error) {
		return handleToggleFeature(ctx, d, inv, true)
	}},
	{Name: "disable", Match: prefixMsg("disable"), Run: func(ctx context.Context, d *Deps, inv *dsl.Invocation) (model.Response, error) {
		return handleToggleFeature(ctx, d, inv, false)
	}},
	{Name: "features", Match: exactMsg("features"), Run: handleFeatures},
	{Name: "rooms", Match: func(inv *dsl.Invocation) bool { return inv.Msg == "rooms" || inv.Msg == "r" }, Run: handleRooms},
	{Name: "guyu", Match: func(inv *dsl.Invocation) bool { return inv.Msg == "guyu" || inv.Msg == "gy" }, Run: func(ctx context.Context, d *Deps, _ *dsl.Invocation) (model.Response, error) {
		return handleGuyu(ctx, d)
	}},
	{Name: "http_cat", Match: func(inv *dsl.Invocation) bool { return threeDigitRe.MatchString(inv.Msg) }, Run: func(_ context.Context, _ *Deps, inv *dsl.Invocation) (model.Response, error) {
		return textResp("https://http.cat/" + inv.Msg + ".jpg"), nil
	}},
	{Name: "ip", Match: prefixMsg(".ip"), Run: handleIP},
	{Name: "resolve", Match: prefixMsg(".resolve"), Run: handleResolve},
	{Name: "list_models", Match: prefixMsg("list models"), Run: handleListModels},
	{Name: "esports", Match: func(inv *dsl.Invocation) bool {
		return strings.HasPrefix(inv.Msg, "lolm") || strings.HasPrefix(inv.Msg, "csm") || strings.HasPrefix(inv.Msg, "valm")
	}, Run: handleEsportsMatches},
	{Name: "decks", Match: func(inv *dsl.Invocation) bool {
		return inv.Msg == "来点儿牌组" || inv.Msg == "来点牌组" || inv.Msg == "牌组" || inv.Msg == "decks" || inv.Msg == "d"
	}, Run: func(ctx context.Context, d *Deps, _ *dsl.Invocation) (model.Response, error) {
		return handleDecks(ctx, d)
	}},
	{Name: "usage", Match: exactMsg("usage"), Run: handleUsage},
	{Name: "credits", Match: exactMsg("credits"), Run: func(ctx context.Context, d *Deps, _ *dsl.Invocation) (model.Response, error) {
		return handleCredits(ctx, d)
	}},
	{Name: "aliyun_balance", Match: func(inv *dsl.Invocation) bool {
		return inv.Msg == "💰💰" || inv.Msg == "ly" || inv.Msg == "yy"
	}, Run: handleAliyunBalance},
	{Name: "memo_poll", Match: func(inv *dsl.Invocation) bool { return inv.Ref != "" && inv.Msg == "m" }, Run: handleMemoPoll},
}

func exactMsg(want string) func(*dsl.Invocation) bool {
	return func(inv *dsl.Invocation) bool { return inv.Msg == want }
}

func prefixMsg(prefix string) func(*dsl.Invocation) bool {
	return func(inv *dsl.Invocation) bool { return strings.HasPrefix(inv.Msg, prefix) }
}

// RunShortCircuit executes Stage 1 commands that return immediately without invoking an AI model.
// If handled is false, the pipeline proceeds to Stage 2 enrichers and AI generation.
func RunShortCircuit(ctx context.Context, d *Deps, inv *dsl.Invocation) (resp model.Response, handled bool, err error) {
	if inv.Escaped {
		return model.Response{}, false, nil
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
	return model.Response{}, false, nil
}

func textResp(s string) model.Response {
	return model.Response{Body: s, ContentType: "text/plain; charset=utf-8"}
}

func jsonResp(v any) model.Response {
	return model.Response{JSON: v, ContentType: "application/json; charset=utf-8"}
}
