// Package command executes Stage 1 short-circuit commands and Stage 2 prompt enrichers.
package command

import (
	"cmp"
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"net"
	"net/http"
	"net/netip"
	"slices"
	"strings"
	"sync"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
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
	KV                    store.KVStore
	LogsS3                ObjectStore
	Memos                 MemoClient
	OpenRouter            OpenRouterMeta
	GitHubToken           string
	GoogleAPIKey          string
	LOLAPIToken           string
	AliyunAccessKeyID     string
	AliyunAccessKeySecret string
	AliyunSecurityToken   string
	HTTPClient            *http.Client
	PublicHTTPClient      *http.Client
	BalanceFn             func() (string, error)
	Clock                 func() time.Time
}

func (d *Deps) http() *http.Client {
	if d != nil && d.HTTPClient != nil {
		return d.HTTPClient
	}
	return defaultCommandHTTPClient()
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
			TLSClientConfig:       &tls.Config{MinVersion: tls.VersionTLS12},
			ForceAttemptHTTP2:     true,
			MaxIdleConns:          8,
			MaxIdleConnsPerHost:   2,
			MaxConnsPerHost:       16,
			IdleConnTimeout:       30 * time.Second,
			ResponseHeaderTimeout: 15 * time.Second,
			TLSHandshakeTimeout:   10 * time.Second,
			ExpectContinueTimeout: 1 * time.Second,
		},
		CheckRedirect: func(req *http.Request, via []*http.Request) error {
			if len(via) >= 5 {
				return errors.New("stopped after 5 redirects")
			}
			if req.URL == nil {
				return errors.New("disallowed redirect with nil URL")
			}
			if req.URL.Scheme != "http" && req.URL.Scheme != "https" {
				return fmt.Errorf("disallowed redirect scheme %q", req.URL.Scheme)
			}
			if req.URL.User != nil {
				return errors.New("disallowed redirect with URL credentials")
			}
			host := req.URL.Hostname()
			if host == "" {
				return errors.New("disallowed redirect with empty host")
			}
			if ip, err := netip.ParseAddr(host); err == nil && netguard.IsBlockedIP(ip) {
				return fmt.Errorf("%w: redirect target ip %s is not allowed", netguard.ErrSSRFBlocked, ip.Unmap().String())
			}
			return nil
		},
	}
})

func (d *Deps) publicHTTP() *http.Client {
	if d != nil && d.PublicHTTPClient != nil {
		return d.PublicHTTPClient
	}
	return defaultPublicHTTPClient()
}

func (d *Deps) now() time.Time {
	if d != nil && d.Clock != nil {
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

var setEnglishStopwords = map[string]struct{}{
	"a": {}, "an": {}, "the": {}, "up": {}, "it": {}, "my": {}, "me": {},
	"to": {}, "on": {}, "in": {}, "off": {}, "out": {}, "this": {}, "that": {},
	"for": {}, "your": {}, "our": {}, "down": {}, "back": {}, "aside": {},
}

func parseSetCmd(inv dsl.Invocation) (string, bool) {
	rest, ok := matchWord(inv.Msg, "set")
	if !ok {
		return "", false
	}
	key, _ := splitArg(rest)
	if key != "" {
		if _, isStop := setEnglishStopwords[strings.ToLower(key)]; isStop {
			return "", false
		}
	}
	return rest, true
}

func exactCommand(name string, fn func(context.Context, *Deps, dsl.Invocation) (model.Response, error), keys ...string) ShortCommand {
	return ShortCommand{
		Name:      name,
		ExactKeys: keys,
		Bind:      bindExact(fn, keys...),
	}
}

func wordsCommand(name string, fn func(context.Context, *Deps, dsl.Invocation, string) (model.Response, error), prefixes ...string) ShortCommand {
	return ShortCommand{
		Name:        name,
		PrefixWords: prefixes,
		Bind:        bindWords(prefixes, fn),
	}
}

var (
	defaultShortCommands = []ShortCommand{
		exactCommand("tags", func(ctx context.Context, _ *Deps, inv dsl.Invocation) (model.Response, error) {
			keys := inv.Tags.Keys()
			if len(keys) == 0 {
				return textResp(i18n.Pick(ctx, "📭 当前消息未携带任何标签", "📭 No tags on this message")), nil
			}
			return textResp(strings.Join(keys, ", ")), nil
		}, "tags"),
		exactCommand("labels", handleLabels, "labels"),
		wordsCommand("lang", handleLang, "lang"),
		{Name: "set", PrefixWords: []string{"set"}, Bind: bindParsed(parseSetCmd, handleSet)},
		wordsCommand("get_history", handleGetHistory, "get history"),
		wordsCommand("get", handleGet, "get"),
		wordsCommand("logs", handleLogs, "logs"),
		wordsCommand("log", handleLog, "log"),
		wordsCommand("memo", handleMemo, "memo"),
		wordsCommand("echo", handleEcho, "echo"),

		exactCommand("ping", func(_ context.Context, _ *Deps, _ dsl.Invocation) (model.Response, error) {
			return textResp("pong"), nil
		}, "ping"),
		exactCommand("snapshot", handleSnapshot, "snapshot"),
		wordsCommand("enable", func(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
			return handleToggleFeature(ctx, d, inv, rest, true)
		}, "enable"),
		wordsCommand("disable", func(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
			return handleToggleFeature(ctx, d, inv, rest, false)
		}, "disable"),
		exactCommand("features", handleFeatures, "features"),
		exactCommand("rooms", handleRooms, "rooms"),
		exactCommand("guyu", handleGuyu, "guyu", "gy"),
		wordsCommand("list_models", handleListModels, "list models"),
		exactCommand("decks", handleDecks, "来点儿牌组", "来点牌组", "牌组", "decks"),
		exactCommand("usage", handleUsage, "usage"),
		exactCommand("credits", handleCredits, "credits"),
		exactCommand("aliyun_balance", handleAliyunBalance, "💰💰", "ly", "yy"),
		{Name: "market_quotes", AllowLong: true, Bind: bindParsed(func(inv dsl.Invocation) ([]quoteQuery, bool) {
			return parseMarketQuery(inv.Msg)
		}, handleMarketQuotes)},
		{Name: "fx", Bind: bindParsed(func(inv dsl.Invocation) (fxQuery, bool) {
			return parseFXQuery(inv.Msg)
		}, handleFX)},
		{Name: "weather", PrefixWords: []string{"weather", "天气"}, Bind: bindParsed(func(inv dsl.Invocation) (string, bool) {
			return matchWeatherPrefix(inv.Msg)
		}, handleWeather)},
		{Name: "time", PrefixWords: []string{"time"}, Bind: bindParsed(parseTimeCmd, handleTime)},
		{Name: "roll", PrefixWords: []string{"roll"}, Bind: bindParsed(parseRollCmd, handleRoll)},
		wordsCommand("pick", handlePick, "pick"),
		wordsCommand("github_repo", handleGitHubRepo, "gh"),
		wordsCommand("steam", handleSteam, "steam"),
		exactCommand("jrrp", handleJRRP, "jrrp", "今日人品"),
		wordsCommand("watchlist", handleWatch, "watch"),
		{Name: "todo", PrefixWords: []string{"todo", "td", "待办"}, Bind: bindParsed(parseTodoShortCmd, handleTodoShort)},
		wordsCommand("vote", handleVote, "vote"),
		wordsCommand("quote", handleQuote, "quote"),
		exactCommand("epic_free", handleEpicFree, "free", "喜加一"),
		wordsCommand("hoyo_calendar", handleHoyoCalendar, "hoyo", "mhy", "米哈游日历", "米游日历"),
		wordsCommand("bangumi", handleBangumi, "bgm"),
		wordsCommand("calc", handleCalc, "calc"),
		{Name: "ip", PrefixWords: []string{"ip"}, Bind: bindParsed(parseIPCmd, handleIP)},
		{Name: "resolve", PrefixWords: []string{"resolve"}, Bind: bindParsed(parseResolveCmd, handleResolve)},
	}

	defaultCommandIndex = compileCommandIndex(defaultShortCommands)
)

func compileCommandIndex(cmds []ShortCommand) commandIndex {
	idx := commandIndex{
		exact:     make(map[string][]ShortCommand),
		firstWord: make(map[string][]wordRule),
	}
	seenExact := make(map[string]string)
	seenPrefix := make(map[string]string)
	for _, cmd := range cmds {
		indexed := false
		for _, k := range cmd.ExactKeys {
			if prev, dup := seenExact[k]; dup {
				panic(fmt.Sprintf("command registry: duplicate ExactKey %q (%s vs %s)", k, prev, cmd.Name))
			}
			seenExact[k] = cmd.Name
			idx.exact[k] = append(idx.exact[k], cmd)
			indexed = true
		}
		for _, p := range cmd.PrefixWords {
			if prev, dup := seenPrefix[p]; dup {
				panic(fmt.Sprintf("command registry: duplicate PrefixWord %q (%s vs %s)", p, prev, cmd.Name))
			}
			seenPrefix[p] = cmd.Name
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

	for _, cmd := range defaultCommandIndex.exact[inv.Msg] {
		if run, ok := cmd.Bind(inv); ok {
			span.SetAttributes(attribute.String("rachibot.command", cmd.Name))
			r, runErr := run(ctx, d)
			return r, true, runErr
		}
	}

	firstTok, _ := splitArg(inv.Msg)
	for _, rule := range defaultCommandIndex.firstWord[firstTok] {
		if _, ok := matchWord(inv.Msg, rule.prefix); !ok {
			continue
		}
		if run, ok := rule.cmd.Bind(inv); ok {
			span.SetAttributes(attribute.String("rachibot.command", rule.cmd.Name))
			r, runErr := run(ctx, d)
			return r, true, runErr
		}
	}

	isShort := utf8.RuneCountInString(inv.Msg) < 42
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
