// Package command executes Stage 1 short-circuit commands and Stage 2 prompt enrichers.
package command

import (
	"cmp"
	"context"
	"errors"
	"fmt"
	"net"
	"net/http"
	"slices"
	"strings"
	"sync"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/netguard"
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

var defaultPublicHTTPClient = sync.OnceValue(func() *http.Client {
	dialer := &net.Dialer{
		Timeout:   15 * time.Second,
		KeepAlive: 30 * time.Second,
		Control:   netguard.Control,
	}
	return &http.Client{
		Timeout: 20 * time.Second,
		Transport: &http.Transport{
			Proxy:                 nil,
			DialContext:           dialer.DialContext,
			ForceAttemptHTTP2:     true,
			MaxIdleConns:          8,
			MaxIdleConnsPerHost:   2,
			MaxConnsPerHost:       16,
			IdleConnTimeout:       30 * time.Second,
			TLSHandshakeTimeout:   10 * time.Second,
			ExpectContinueTimeout: 1 * time.Second,
		},
		CheckRedirect: func(req *http.Request, via []*http.Request) error {
			if len(via) >= 5 {
				return errors.New("stopped after 5 redirects")
			}
			if req.URL.Scheme != "http" && req.URL.Scheme != "https" {
				return fmt.Errorf("disallowed redirect scheme %q", req.URL.Scheme)
			}
			return nil
		},
	}
})

func (d *Deps) publicHTTP() *http.Client {
	if d.PublicHTTPClient != nil {
		return d.PublicHTTPClient
	}
	return defaultPublicHTTPClient()
}

func (d *Deps) now() time.Time {
	if d.Clock != nil {
		return d.Clock()
	}
	return time.Now()
}

type shortRunner func(ctx context.Context, d *Deps) (model.Response, error)

// ShortCommand defines a declarative Stage 1 command entry in the indexed dispatch table.
// ExactKeys and PrefixWords enable O(1) relational projection before checking pattern fallbacks.
type ShortCommand struct {
	Name        string
	AllowLong   bool
	ExactKeys   []string
	PrefixWords []string
	Bind        func(inv dsl.Invocation) (shortRunner, bool)
}

type wordRule struct {
	prefix string
	cmd    ShortCommand
}

type commandIndex struct {
	exact     map[string][]ShortCommand
	firstWord map[string][]wordRule
	fallback  []ShortCommand
}

var (
	defaultShortCommands = []ShortCommand{
		{Name: "tags", AllowLong: true, ExactKeys: []string{"tags"}, Bind: bindExact(func(_ context.Context, _ *Deps, inv dsl.Invocation) (model.Response, error) {
			return textResp(strings.Join(inv.Tags.Keys(), ", ")), nil
		}, "tags")},
		{Name: "labels", AllowLong: true, ExactKeys: []string{"labels"}, Bind: bindExact(handleLabels, "labels")},
		{Name: "set", AllowLong: true, PrefixWords: []string{"set"}, Bind: bindWord("set", handleSet)},
		{Name: "get_history", AllowLong: true, PrefixWords: []string{"get history"}, Bind: bindWord("get history", handleGetHistory)},
		{Name: "get", AllowLong: true, PrefixWords: []string{"get"}, Bind: bindWord("get", handleGet)},
		{Name: "migrate", PrefixWords: []string{"migrate"}, Bind: bindWord("migrate", handleMigrate)},
		{Name: "logs", AllowLong: true, PrefixWords: []string{"logs"}, Bind: bindWord("logs", handleLogs)},
		{Name: "log", AllowLong: true, PrefixWords: []string{"log"}, Bind: bindWord("log", handleLog)},
		{Name: "memo", AllowLong: true, PrefixWords: []string{"memo"}, Bind: bindWord("memo", handleMemo)},
		{Name: "echo", AllowLong: true, PrefixWords: []string{"echo"}, Bind: bindWord("echo", handleEcho)},
		{Name: "compile", AllowLong: true, PrefixWords: []string{"compile"}, Bind: bindWord("compile", handleCompile)},

		{Name: "ping", ExactKeys: []string{"ping"}, Bind: bindExact(func(_ context.Context, _ *Deps, _ dsl.Invocation) (model.Response, error) {
			return textResp("pong"), nil
		}, "ping")},
		{Name: "snapshot", ExactKeys: []string{"snapshot"}, Bind: bindExact(handleSnapshot, "snapshot")},
		{Name: "enable", PrefixWords: []string{"enable"}, Bind: bindWord("enable", func(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
			return handleToggleFeature(ctx, d, inv, rest, true)
		})},
		{Name: "disable", PrefixWords: []string{"disable"}, Bind: bindWord("disable", func(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
			return handleToggleFeature(ctx, d, inv, rest, false)
		})},
		{Name: "features", ExactKeys: []string{"features"}, Bind: bindExact(handleFeatures, "features")},
		{Name: "rooms", ExactKeys: []string{"rooms", "r"}, Bind: bindExact(handleRooms, "rooms", "r")},
		{Name: "guyu", ExactKeys: []string{"guyu", "gy"}, Bind: bindExact(handleGuyu, "guyu", "gy")},
		{Name: "http_cat", Bind: bindCond(func(inv dsl.Invocation) bool { return isThreeDigits(inv.Msg) }, func(_ context.Context, _ *Deps, inv dsl.Invocation) (model.Response, error) {
			return textResp("https://http.cat/" + inv.Msg + ".jpg"), nil
		})},
		{Name: "ip", PrefixWords: []string{".ip"}, Bind: bindWord(".ip", handleIP)},
		{Name: "resolve", PrefixWords: []string{".resolve"}, Bind: bindWord(".resolve", handleResolve)},
		{Name: "list_models", PrefixWords: []string{"list models"}, Bind: bindWord("list models", handleListModels)},
		{Name: "esports", Bind: bindParsed(parseEsportsMatchCmd, handleEsportsMatches)},
		{Name: "decks", ExactKeys: []string{"来点儿牌组", "来点牌组", "牌组", "decks", "d"}, Bind: bindExact(handleDecks, "来点儿牌组", "来点牌组", "牌组", "decks", "d")},
		{Name: "usage", ExactKeys: []string{"usage"}, Bind: bindExact(handleUsage, "usage")},
		{Name: "credits", ExactKeys: []string{"credits"}, Bind: bindExact(handleCredits, "credits")},
		{Name: "aliyun_balance", ExactKeys: []string{"💰💰", "ly", "yy"}, Bind: bindExact(handleAliyunBalance, "💰💰", "ly", "yy")},
		{Name: "memo_poll", ExactKeys: []string{"m"}, Bind: bindCond(func(inv dsl.Invocation) bool { return inv.Ref != "" && inv.Msg == "m" }, handleMemoPoll)},
		{Name: "market_quotes", AllowLong: true, Bind: bindParsed(func(inv dsl.Invocation) ([]quoteQuery, bool) {
			return parseMarketQuery(inv.Msg)
		}, handleMarketQuotes)},
		{Name: "fx", Bind: bindParsed(func(inv dsl.Invocation) (fxQuery, bool) {
			return parseFXQuery(inv.Msg)
		}, handleFX)},
		{Name: "weather", Bind: bindParsed(func(inv dsl.Invocation) (string, bool) {
			return matchWeatherPrefix(inv.Msg)
		}, handleWeather)},
		{Name: "timestamp", PrefixWords: []string{"ts"}, Bind: bindWord("ts", handleTimestamp)},
		{Name: "world_clock", Bind: bindParsed(parseWorldClockCmd, handleWorldClock)},
		{Name: "roll", Bind: bindParsed(parseRollCmd, handleRoll)},
		{Name: "pick", AllowLong: true, PrefixWords: []string{"pick"}, Bind: bindWord("pick", handlePick)},
		{Name: "github_repo", PrefixWords: []string{"gh"}, Bind: bindWord("gh", handleGitHubRepo)},
		{Name: "arxiv", PrefixWords: []string{"arxiv"}, Bind: bindWord("arxiv", handleArxiv)},
		{Name: "steam", PrefixWords: []string{"steam"}, Bind: bindWord("steam", handleSteam)},
		{Name: "jrrp", ExactKeys: []string{"jrrp", "今日人品"}, Bind: bindExact(handleJRRP, "jrrp", "今日人品")},
		{Name: "jwt", AllowLong: true, PrefixWords: []string{"jwt"}, Bind: bindWord("jwt", handleJWT)},
		{Name: "tldr", PrefixWords: []string{"tldr"}, Bind: bindWord("tldr", handleTLDR)},
		{Name: "v2ex", ExactKeys: []string{"v2ex"}, Bind: bindExact(handleV2EX, "v2ex")},
		{Name: "watchlist", AllowLong: true, PrefixWords: []string{"watch"}, Bind: bindWord("watch", handleWatch)},
		{Name: "watchlist_short", PrefixWords: []string{"w"}, Bind: bindWord("w", handleWatch)},
		{Name: "todo", AllowLong: true, PrefixWords: []string{"todo", "td", "待办"}, Bind: bindParsed(parseTodoShortCmd, handleTodoShort)},
		{Name: "vote", AllowLong: true, PrefixWords: []string{"vote"}, Bind: bindWord("vote", handleVote)},
		{Name: "quote", AllowLong: true, PrefixWords: []string{"quote"}, Bind: bindWord("quote", handleQuote)},
		{Name: "bilibili", AllowLong: true, PrefixWords: []string{"bv"}, Bind: bindWord("bv", handleBilibili)},
		{Name: "epic_free", ExactKeys: []string{"free", "喜加一"}, Bind: bindExact(handleEpicFree, "free", "喜加一")},
		{
			Name:        "hoyo_calendar",
			AllowLong:   true,
			PrefixWords: []string{"hoyo", "mhy", "米哈游日历", "米游日历"},
			Bind:        bindWords([]string{"hoyo", "mhy", "米哈游日历", "米游日历"}, handleHoyoCalendar),
		},
		{Name: "bangumi", PrefixWords: []string{"bgm"}, Bind: bindWord("bgm", handleBangumi)},
		{Name: "wikipedia", AllowLong: true, PrefixWords: []string{"wiki"}, Bind: bindWord("wiki", handleWiki)},
		{
			Name:        "tls_cert",
			PrefixWords: []string{"tls", "cert"},
			Bind:        bindWords([]string{"tls", "cert"}, handleTLS),
		},
		{Name: "package_info", PrefixWords: []string{"pkg"}, Bind: bindWord("pkg", handlePkg)},
		{Name: "calc", AllowLong: true, PrefixWords: []string{"calc"}, Bind: bindWord("calc", handleCalc)},
		{
			Name:        "cidr",
			PrefixWords: []string{"cidr", "subnet"},
			Bind:        bindWords([]string{"cidr", "subnet"}, handleCIDR),
		},
		{Name: "cron", AllowLong: true, PrefixWords: []string{"cron"}, Bind: bindWord("cron", handleCron)},
		{Name: "base64_encode", AllowLong: true, PrefixWords: []string{"b64e"}, Bind: bindWord("b64e", handleB64Encode)},
		{Name: "base64_decode", AllowLong: true, PrefixWords: []string{"b64d"}, Bind: bindWord("b64d", handleB64Decode)},
		{Name: "hash", AllowLong: true, PrefixWords: []string{"hash"}, Bind: bindWord("hash", handleHash)},
		{Name: "uuid", PrefixWords: []string{"uuid"}, Bind: bindWord("uuid", handleUUID)},
	}

	defaultCommandIndex = compileCommandIndex(defaultShortCommands)
)

func compileCommandIndex(cmds []ShortCommand) commandIndex {
	idx := commandIndex{
		exact:     make(map[string][]ShortCommand),
		firstWord: make(map[string][]wordRule),
	}
	for _, cmd := range cmds {
		indexed := false
		for _, k := range cmd.ExactKeys {
			idx.exact[k] = append(idx.exact[k], cmd)
			indexed = true
		}
		for _, p := range cmd.PrefixWords {
			fw, _ := splitArg(p)
			if fw == "" {
				continue
			}
			idx.firstWord[fw] = append(idx.firstWord[fw], wordRule{prefix: p, cmd: cmd})
			indexed = true
		}
		if !indexed {
			idx.fallback = append(idx.fallback, cmd)
		}
	}
	// Longest multi-word prefix first within each firstWord bucket (e.g. "get history" before "get").
	for fw, rules := range idx.firstWord {
		slices.SortStableFunc(rules, func(a, b wordRule) int {
			return cmp.Compare(len(b.prefix), len(a.prefix))
		})
		idx.firstWord[fw] = rules
	}
	return idx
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

func bindWords(prefixes []string, fn func(context.Context, *Deps, dsl.Invocation, string) (model.Response, error)) func(dsl.Invocation) (shortRunner, bool) {
	return func(inv dsl.Invocation) (shortRunner, bool) {
		for _, prefix := range prefixes {
			if rest, ok := matchWord(inv.Msg, prefix); ok {
				return func(ctx context.Context, d *Deps) (model.Response, error) {
					return fn(ctx, d, inv, rest)
				}, true
			}
		}
		return nil, false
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

// RunShortCircuit executes Stage 1 commands via O(1) relational projection before
// falling back to pattern-matched commands. If handled is false, Stage 2 proceeds.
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

	for _, cmd := range defaultCommandIndex.exact[inv.Msg] {
		if !cmd.AllowLong && !isShort {
			continue
		}
		if run, ok := cmd.Bind(inv); ok {
			span.SetAttributes(attribute.String("rachibot.command", cmd.Name))
			r, runErr := run(ctx, d)
			return r, true, runErr
		}
	}

	firstTok, _ := splitArg(inv.Msg)
	for _, rule := range defaultCommandIndex.firstWord[firstTok] {
		if !rule.cmd.AllowLong && !isShort {
			continue
		}
		if _, ok := matchWord(inv.Msg, rule.prefix); !ok {
			continue
		}
		if run, ok := rule.cmd.Bind(inv); ok {
			span.SetAttributes(attribute.String("rachibot.command", rule.cmd.Name))
			r, runErr := run(ctx, d)
			return r, true, runErr
		}
	}

	for _, cmd := range defaultCommandIndex.fallback {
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
