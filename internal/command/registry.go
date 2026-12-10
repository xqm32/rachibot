// Package command executes Stage 1 short-circuit commands and Stage 2 prompt enrichers.
package command

import (
	"cmp"
	"context"
	"fmt"
	"net/http"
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
	return netguard.NewSafePublicHTTPClient(20 * time.Second)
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

// ShortCommand defines a declarative Stage 1 command entry in the indexed dispatch table.
// ExactKeys and PrefixWords enable O(1) exact and first-word lookup before checking pattern fallbacks.
type ShortCommand struct {
	Name        string
	AllowLong   bool
	ExactKeys   []string
	PrefixWords []string
	run         func(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, bool, error)
}

type wordRule struct {
	prefix string
	cmd    ShortCommand
}

type commandIndex struct {
	exact     map[string]ShortCommand
	firstWord map[string][]wordRule
	fallback  []ShortCommand
}

var setEnglishStopwords = map[string]struct{}{
	"a": {}, "an": {}, "the": {}, "up": {}, "it": {}, "my": {}, "me": {},
	"to": {}, "on": {}, "in": {}, "off": {}, "out": {}, "this": {}, "that": {},
	"for": {}, "your": {}, "our": {}, "down": {}, "back": {}, "aside": {},
}

func parseSetCmd(_ dsl.Invocation, rest string) (string, bool) {
	key, _ := splitArg(rest)
	if key != "" {
		if _, isStop := setEnglishStopwords[strings.ToLower(key)]; isStop {
			return "", false
		}
	}
	return rest, true
}

func isThreeDigits(s string) bool {
	return len(s) == 3 &&
		s[0] >= '0' && s[0] <= '9' &&
		s[1] >= '0' && s[1] <= '9' &&
		s[2] >= '0' && s[2] <= '9'
}

func exactCommand(name string, fn func(context.Context, *Deps, dsl.Invocation) (model.Response, error), keys ...string) ShortCommand {
	return ShortCommand{
		Name:      name,
		ExactKeys: keys,
		run: func(ctx context.Context, d *Deps, inv dsl.Invocation, _ string) (model.Response, bool, error) {
			r, err := fn(ctx, d, inv)
			return r, true, err
		},
	}
}

func wordsCommand(name string, fn func(context.Context, *Deps, dsl.Invocation, string) (model.Response, error), prefixes ...string) ShortCommand {
	return ShortCommand{
		Name:        name,
		PrefixWords: prefixes,
		run: func(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, bool, error) {
			r, err := fn(ctx, d, inv, rest)
			return r, true, err
		},
	}
}

func esportsShortcut(prefix, game string) ShortCommand {
	return wordsCommand(prefix, func(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
		return handleEsportsMatches(ctx, d, inv, esportsQuery{game: game, rest: rest})
	}, prefix)
}

func parsedWordsCommand[T any](
	name string,
	parse func(dsl.Invocation, string) (T, bool),
	fn func(context.Context, *Deps, dsl.Invocation, T) (model.Response, error),
	prefixes ...string,
) ShortCommand {
	return ShortCommand{
		Name:        name,
		PrefixWords: prefixes,
		run: func(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, bool, error) {
			parsed, ok := parse(inv, rest)
			if !ok {
				return nil, false, nil
			}
			r, err := fn(ctx, d, inv, parsed)
			return r, true, err
		},
	}
}

func fallbackCommand[T any](
	name string,
	allowLong bool,
	parse func(dsl.Invocation) (T, bool),
	fn func(context.Context, *Deps, dsl.Invocation, T) (model.Response, error),
) ShortCommand {
	return ShortCommand{
		Name:      name,
		AllowLong: allowLong,
		run: func(ctx context.Context, d *Deps, inv dsl.Invocation, _ string) (model.Response, bool, error) {
			parsed, ok := parse(inv)
			if !ok {
				return nil, false, nil
			}
			r, err := fn(ctx, d, inv, parsed)
			return r, true, err
		},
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
		parsedWordsCommand("set", parseSetCmd, handleSet, "set"),
		wordsCommand("get_history", handleGetHistory, "get history"),
		wordsCommand("get", handleGet, "get"),
		wordsCommand("logs", handleLogs, "logs"),
		wordsCommand("log", handleLog, "log"),
		wordsCommand("memo", handleMemo, "memo"),
		exactCommand("memo_poll", handleMemoPoll, "m"),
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
		exactCommand("rooms", handleRooms, "rooms", "r"),
		exactCommand("guyu", handleGuyu, "guyu", "gy"),
		fallbackCommand("http_cat", false, func(inv dsl.Invocation) (string, bool) {
			if isThreeDigits(inv.Msg) {
				return inv.Msg, true
			}
			return "", false
		}, func(_ context.Context, _ *Deps, _ dsl.Invocation, code string) (model.Response, error) {
			return textResp("https://http.cat/" + code + ".jpg"), nil
		}),
		wordsCommand("list_models", handleListModels, "list models"),
		esportsShortcut("lolm", "lol"),
		esportsShortcut("csm", "cs"),
		esportsShortcut("valm", "val"),
		exactCommand("decks", handleDecks, "来点儿牌组", "来点牌组", "牌组", "decks", "d"),
		exactCommand("usage", handleUsage, "usage"),
		exactCommand("credits", handleCredits, "credits"),
		exactCommand("aliyun_balance", handleAliyunBalance, "💰💰", "ly", "yy"),
		fallbackCommand("market_quotes", true, func(inv dsl.Invocation) ([]quoteQuery, bool) {
			return parseMarketQuery(inv.Msg)
		}, handleMarketQuotes),
		fallbackCommand("fx", false, func(inv dsl.Invocation) (fxQuery, bool) {
			return parseFXQuery(inv.Msg)
		}, handleFX),
		wordsCommand("weather", func(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
			return handleWeather(ctx, d, inv, strings.TrimSpace(rest))
		}, "weather", "天气"),
		parsedWordsCommand("time", parseTimeCmd, handleTime, "time"),
		parsedWordsCommand("roll", parseRollCmd, handleRoll, "roll"),
		wordsCommand("pick", handlePick, "pick"),
		wordsCommand("github_repo", handleGitHubRepo, "gh"),
		wordsCommand("steam", handleSteam, "steam"),
		exactCommand("jrrp", handleJRRP, "jrrp", "今日人品"),
		wordsCommand("jwt", handleJWT, "jwt"),
		wordsCommand("tldr", handleTLDR, "tldr"),
		wordsCommand("watchlist", handleWatch, "watch", "w"),
		parsedWordsCommand("todo", parseTodoShortCmd, handleTodoShort, todoTriggers...),
		wordsCommand("vote", handleVote, "vote"),
		wordsCommand("quote", handleQuote, "quote"),
		exactCommand("epic_free", handleEpicFree, "free", "喜加一"),
		wordsCommand("hoyo_calendar", handleHoyoCalendar, "hoyo", "mhy", "米哈游日历", "米游日历"),
		wordsCommand("bangumi", handleBangumi, "bgm"),
		wordsCommand("tls_cert", handleTLS, "tls", "cert"),
		wordsCommand("package_info", handlePkg, "pkg"),
		wordsCommand("calc", handleCalc, "calc"),
		wordsCommand("cidr", handleCIDR, "cidr", "subnet"),
		wordsCommand("cron", handleCron, "cron"),
		wordsCommand("base64_encode", handleB64Encode, "b64e"),
		wordsCommand("base64_decode", handleB64Decode, "b64d"),
		wordsCommand("hash", handleHash, "hash"),
		wordsCommand("uuid", handleUUID, "uuid"),
		parsedWordsCommand("ip", parseIPCmd, handleIP, "ip"),
		parsedWordsCommand("resolve", parseResolveCmd, handleResolve, "resolve"),
	}

	defaultCommandIndex = compileCommandIndex(defaultShortCommands)

	// extraCompactTriggers lists fallback-matched single-word command prefixes
	// (such as "fx" handled by parseFXQuery) that also support compact /x<cmd> syntax.
	extraCompactTriggers = []string{"fx"}
)

func compileCommandIndex(cmds []ShortCommand) commandIndex {
	idx := commandIndex{
		exact:     make(map[string]ShortCommand),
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
			idx.exact[k] = cmd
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

// RunShortCircuit executes Stage 1 commands via indexed exact-key and first-word lookup
// before falling back to pattern-matched commands. If handled is false, Stage 2 proceeds.
func RunShortCircuit(ctx context.Context, d *Deps, inv dsl.Invocation) (resp model.Response, handled bool, err error) {
	if inv.Escaped || inv.Name != "" {
		return nil, false, nil
	}
	ctx, span := commandTracer.Start(ctx, "command.short_circuit")
	defer func() {
		span.SetAttributes(attribute.Bool("rachibot.handled", handled))
		telemetry.EndSpan(span, err)
	}()

	if cmd, ok := defaultCommandIndex.exact[inv.Msg]; ok {
		if r, matched, runErr := cmd.run(ctx, d, inv, ""); matched {
			span.SetAttributes(attribute.String("rachibot.command", cmd.Name))
			return r, true, runErr
		}
	}

	firstTok, _ := splitArg(inv.Msg)
	for _, rule := range defaultCommandIndex.firstWord[firstTok] {
		rest, ok := matchWord(inv.Msg, rule.prefix)
		if !ok {
			continue
		}
		if r, matched, runErr := rule.cmd.run(ctx, d, inv, rest); matched {
			span.SetAttributes(attribute.String("rachibot.command", rule.cmd.Name))
			return r, true, runErr
		}
	}

	isShort := utf8.RuneCountInString(inv.Msg) < 42
	for _, cmd := range defaultCommandIndex.fallback {
		if !cmd.AllowLong && !isShort {
			continue
		}
		if r, matched, runErr := cmd.run(ctx, d, inv, ""); matched {
			span.SetAttributes(attribute.String("rachibot.command", cmd.Name))
			return r, true, runErr
		}
	}
	return nil, false, nil
}

// Triggers returns the sorted, deduplicated set of single-word Stage 1 and Stage 2 command triggers.
func Triggers() []string {
	seen := make(map[string]struct{})
	addSingleWord := func(s string) {
		if s != "" && !strings.ContainsAny(s, " \t\r\n") {
			seen[s] = struct{}{}
		}
	}
	for _, cmd := range defaultShortCommands {
		for _, k := range cmd.ExactKeys {
			addSingleWord(k)
		}
		for _, p := range cmd.PrefixWords {
			addSingleWord(p)
		}
	}
	for _, trig := range extraCompactTriggers {
		addSingleWord(trig)
	}
	for _, rule := range primaryEnrichers {
		for _, trig := range rule.triggers {
			addSingleWord(trig)
		}
	}
	out := make([]string, 0, len(seen))
	for k := range seen {
		out = append(out, k)
	}
	slices.Sort(out)
	return out
}

func textResp(s string) model.Response {
	return model.TextResponse{Text: s}
}

func jsonResp(v any) model.Response {
	return model.JSONResponse{Value: v}
}
