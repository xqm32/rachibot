// Package pipeline orchestrates the request lifecycle from parsing through immutable IR lowering to evaluation.
package pipeline

import (
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"maps"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/bg"
	"github.com/xqm32/rachibot/internal/command"
	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/provider"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
)

var defaultTracer = otel.Tracer("rachibot/pipeline")

const (
	defaultRaceTimeout        = 90 * time.Second
	defaultBGTimeout          = 10 * time.Minute
	defaultMaxBGJobs          = 64
	defaultLimiterMaxInFlight = 16
	defaultLimiterMaxWait     = 5 * time.Second
)

// ObjectStore defines the object storage operations required for generated images.
type ObjectStore interface {
	Put(ctx context.Context, key string, data []byte, contentType string) error
	PresignGet(ctx context.Context, key string, expiry time.Duration) (string, error)
}

// MemoStore defines the Memos operations required for archival and 90s fallback tracking.
type MemoStore interface {
	Configured() bool
	MemoURL(name string) string
	Create(ctx context.Context, content string) (string, error)
	PatchContent(ctx context.Context, name, content string) error
}

// Options configures a Pipeline.
type Options struct {
	BaseContext        context.Context
	Deps               *command.Deps
	KV                 store.KVStore
	MainS3             ObjectStore
	Memos              MemoStore
	Gemini             provider.GeminiProvider
	OpenRouter         provider.OpenRouterProvider
	Decider            provider.Decider
	OpenCode           provider.OpenCodeProvider
	Tracer             trace.Tracer
	RaceTimeout        time.Duration
	BGTimeout          time.Duration
	MaxBGJobs          int
	RateLimitPerMin    int
	LimiterMaxInFlight int
	LimiterMaxWait     time.Duration
}

type upstreamPool uint8

const (
	poolGemini upstreamPool = iota
	poolOpenRouter
	poolOpenCode
)

// Pipeline orchestrates the multi-pass request lifecycle:
// Parse -> TagRoute -> ShortCircuit -> Builtins -> Enrich -> ResolveChain -> Context/Instructions -> Eval.
type Pipeline struct {
	baseCtx      context.Context
	deps         *command.Deps
	kv           store.KVStore
	mainS3       ObjectStore
	memos        MemoStore
	gemini       provider.GeminiProvider
	openRouter   provider.OpenRouterProvider
	decider      provider.Decider
	openCode     provider.OpenCodeProvider
	tracer       trace.Tracer
	raceTimeout  time.Duration
	pool         *bg.Pool
	limiter      *bg.RateLimiter
	poolLimiters [3]*bg.Limiter
}

// New constructs a Pipeline from opts.
func New(opts Options) *Pipeline {
	baseCtx := opts.BaseContext
	if baseCtx == nil {
		baseCtx = context.Background()
	}
	tracer := opts.Tracer
	if tracer == nil {
		tracer = defaultTracer
	}
	race := opts.RaceTimeout
	if race <= 0 {
		race = defaultRaceTimeout
	}
	bgTimeout := opts.BGTimeout
	if bgTimeout <= 0 {
		bgTimeout = defaultBGTimeout
	}
	maxBG := opts.MaxBGJobs
	if maxBG <= 0 {
		maxBG = defaultMaxBGJobs
	}
	maxInFlight := opts.LimiterMaxInFlight
	if maxInFlight <= 0 {
		maxInFlight = defaultLimiterMaxInFlight
	}
	maxWait := opts.LimiterMaxWait
	if maxWait <= 0 {
		maxWait = defaultLimiterMaxWait
	}
	return &Pipeline{
		baseCtx:     baseCtx,
		deps:        opts.Deps,
		kv:          opts.KV,
		mainS3:      opts.MainS3,
		memos:       opts.Memos,
		gemini:      opts.Gemini,
		openRouter:  opts.OpenRouter,
		decider:     opts.Decider,
		openCode:    opts.OpenCode,
		tracer:      tracer,
		raceTimeout: race,
		pool:        bg.New(baseCtx, maxBG, bgTimeout),
		limiter:     bg.NewRateLimiter(opts.RateLimitPerMin),
		poolLimiters: [3]*bg.Limiter{
			poolGemini:     bg.NewLimiter(maxInFlight, maxWait),
			poolOpenRouter: bg.NewLimiter(maxInFlight, maxWait),
			poolOpenCode:   bg.NewLimiter(maxInFlight, maxWait),
		},
	}
}

// Close stops admitting new background tasks to the pipeline worker pool.
func (p *Pipeline) Close() {
	p.pool.Close()
}

// Wait blocks until all detached background generation tasks have finished.
func (p *Pipeline) Wait() {
	p.pool.Wait()
}

// Handle processes req through the multi-pass pipeline, emitting traces, metrics, and structured error logs.
func (p *Pipeline) Handle(ctx context.Context, req model.Request) (out model.Response, err error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.handle",
		trace.WithAttributes(
			attribute.String("rachibot.qq", req.QQ),
			attribute.String("rachibot.group", req.Group),
		),
	)
	defer func() { telemetry.EndServerSpan(span, err) }()

	slog.InfoContext(ctx, "handle request",
		"qq", req.QQ,
		"group", req.Group,
		"text", req.Msg,
		"ref", req.Ref,
		"image", model.TruncateRunes(req.Image, 42),
	)

	if p.limiter != nil && !p.limiter.Allow(req.QQ) {
		if loc, ok := peekRawHeaderLocale(req.Msg); ok {
			ctx = i18n.WithLocale(ctx, loc)
		}
		err = model.ErrDenied(i18n.T(ctx, i18n.KeyRateLimited))
		slog.WarnContext(ctx, "request rate limited", "qq", req.QQ, "group", req.Group, "err", err)
		span.SetAttributes(attribute.String("rachibot.outcome", "rate_limited"))
		telemetry.RecordPipelineRequest(ctx, "rate_limited", "", 0)
		return nil, err
	}

	startedAt := time.Now()
	var outcomeLabel, providerName string
	out, outcomeLabel, providerName, err = p.handle(ctx, req)
	if err != nil {
		outcomeLabel = "error"
		switch {
		case errors.Is(err, context.Canceled):
			slog.DebugContext(ctx, "request canceled", "qq", req.QQ, "group", req.Group, "err", err)
		case isClientError(err):
			slog.WarnContext(ctx, "request failed", "qq", req.QQ, "group", req.Group, "err", err)
		default:
			slog.ErrorContext(ctx, "request failed", "qq", req.QQ, "group", req.Group, "err", err)
		}
	}
	span.SetAttributes(
		attribute.String("rachibot.outcome", outcomeLabel),
		attribute.String("rachibot.provider", providerName),
	)
	telemetry.RecordPipelineRequest(ctx, outcomeLabel, providerName, time.Since(startedAt))
	return out, err
}

func isClientError(err error) bool {
	return model.ClassifyError(err).IsClient
}

func (p *Pipeline) handle(ctx context.Context, req model.Request) (model.Response, string, string, error) {
	ctx, inv, prefs, err := p.parseInvocationWithLocale(ctx, req)
	if err != nil {
		return nil, "error", "", err
	}

	chainStart, tagRoute, resp, outcome, handled, err := p.resolveRouteOrBuiltin(ctx, inv, prefs)
	if err != nil || handled {
		return resp, outcome, "", err
	}

	delta, resp, outcome, handled, err := p.applyEnrichers(ctx, inv, prefs, tagRoute)
	if err != nil || handled {
		return resp, outcome, "", err
	}

	plan, resp, outcome, backend, handled, err := p.planAIRequest(ctx, inv, prefs, chainStart, delta)
	if err != nil || handled {
		return resp, outcome, backend, err
	}

	resp, outcome, err = p.evalAIPlan(ctx, plan)
	return resp, outcome, plan.Target.Backend(), err
}

func (p *Pipeline) parseInvocationWithLocale(ctx context.Context, req model.Request) (context.Context, dsl.Invocation, *prefLoader, error) {
	span := trace.SpanFromContext(ctx)
	inv, err := dsl.Parse(req)
	if err != nil {
		loc := p.resolveLocaleForRawRequest(ctx, req)
		return ctx, dsl.Invocation{}, nil, localizeParseError(loc, err)
	}
	prefs := &prefLoader{kv: p.kv, qq: inv.QQ, group: inv.Group}
	loc, err := resolveLocale(ctx, inv, prefs)
	if err != nil {
		return ctx, dsl.Invocation{}, nil, err
	}
	ctx = i18n.WithLocale(ctx, loc)
	span.SetAttributes(
		attribute.String("rachibot.locale", loc.String()),
		attribute.String("rachibot.route", inv.Name),
		attribute.Int("rachibot.tags_count", len(inv.Tags.Keys())),
		attribute.Bool("rachibot.has_image", inv.Attachment != nil),
		attribute.Bool("rachibot.has_ref", inv.Ref != ""),
		attribute.Bool("rachibot.context_enabled", inv.Context.Enabled()),
		attribute.Bool("rachibot.escaped", inv.Escaped),
	)
	return ctx, inv, prefs, nil
}

func (p *Pipeline) resolveRouteOrBuiltin(
	ctx context.Context,
	inv dsl.Invocation,
	prefs *prefLoader,
) (chainStart []string, tagRoute string, resp model.Response, outcome string, handled bool, err error) {
	span := trace.SpanFromContext(ctx)
	chainStart = slices.Clone(inv.Chain)
	if inv.Name == "" {
		tagRoute, err = p.findTagRoute(ctx, inv.Tags)
		if err != nil {
			return nil, "", nil, "error", true, err
		}
		if tagRoute != "" {
			chainStart = []string{tagRoute}
			span.SetAttributes(attribute.String("rachibot.tag_route", tagRoute))
		}
	}

	if inv.Name == "" && tagRoute == "" {
		if resp, ok, scErr := command.RunShortCircuit(ctx, p.deps, inv); scErr != nil || ok {
			return nil, "", resp, "short_circuit", true, scErr
		}
	}

	if !inv.Escaped && tagRoute == "" && inv.Name == "" {
		switch inv.Msg {
		case "clear":
			if p.kv == nil {
				return nil, "", nil, "error", true, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置存储服务（Redis/KV）", "Storage backend (Redis/KV) is not configured"))
			}
			n, delErr := p.kv.Del(ctx, store.ContextKey(inv.QQ, inv.Group))
			if delErr != nil {
				return nil, "", nil, "error", true, delErr
			}
			if n == 0 {
				return nil, "", textResp(i18n.T(ctx, i18n.KeyClearEmpty)), "builtin", true, nil
			}
			return nil, "", textResp(i18n.T(ctx, i18n.KeyClearDone)), "builtin", true, nil
		case "context":
			cResp, cOut, cErr := p.inspectContext(ctx, inv, prefs)
			return nil, "", cResp, cOut, true, cErr
		}
	}

	return chainStart, tagRoute, nil, "", false, nil
}

func (p *Pipeline) applyEnrichers(
	ctx context.Context,
	inv dsl.Invocation,
	prefs *prefLoader,
	tagRoute string,
) (delta command.PromptDelta, resp model.Response, outcome string, handled bool, err error) {
	enrichOutcome, err := command.RunEnrichers(ctx, p.deps, inv)
	if err != nil {
		return command.PromptDelta{}, nil, "error", true, err
	}
	switch o := enrichOutcome.(type) {
	case command.ShortCircuitOutcome:
		return command.PromptDelta{}, o.Response, "enricher_short", true, nil
	case command.ContinueOutcome:
		delta = o.Delta
	}

	if !inv.Escaped && tagRoute == "" && inv.Msg == "" && inv.Ref == "" && inv.Attachment == nil && inv.Context.Enabled() &&
		len(delta.Parts) == 0 && delta.MsgOverride == nil && delta.RouteOverride == "" {
		cResp, cOut, cErr := p.inspectContext(ctx, inv, prefs)
		return command.PromptDelta{}, cResp, cOut, true, cErr
	}
	return delta, nil, "", false, nil
}

func (p *Pipeline) planAIRequest(
	ctx context.Context,
	inv dsl.Invocation,
	prefs *prefLoader,
	chainStart []string,
	delta command.PromptDelta,
) (plan ResolvedAIPlan, resp model.Response, outcome, backend string, handled bool, err error) {
	loc := i18n.FromContext(ctx)
	if delta.RouteOverride != "" {
		if len(chainStart) == 1 && chainStart[0] == "" {
			chainStart = []string{delta.RouteOverride}
		} else {
			chainStart = append(chainStart, delta.RouteOverride)
		}
	}
	msg := inv.Msg
	if delta.MsgOverride != nil {
		msg = *delta.MsgOverride
	}

	name, chain, err := p.resolveChain(ctx, chainStart)
	if err != nil {
		return ResolvedAIPlan{}, nil, "error", "", true, err
	}
	target, err := provider.ParseTargetLocale(name, loc)
	if err != nil {
		return ResolvedAIPlan{}, nil, "error", "", true, err
	}
	backend = target.Backend()
	effectiveTags := inv.Tags
	if delta.ExtraTags != nil {
		effectiveTags = inv.Tags.Merge(delta.ExtraTags)
	}
	imageOpts, imgConsumed := extractImageOptions(target, effectiveTags)

	if !inv.Escaped && (inv.Tags.HasBare("name") || msg == "name") {
		return ResolvedAIPlan{}, textResp(name), "builtin", backend, true, nil
	}
	if !inv.Escaped && (inv.Tags.HasBare("chain") || msg == "chain") {
		return ResolvedAIPlan{}, textResp(store.FormatAliasChain(chain)), "builtin", backend, true, nil
	}

	skipCtx := delta.SkipContext && !inv.Context.Enabled() && !inv.Tags.Has("context")
	var convContext []model.Message
	var explicitLen int
	var hasExplicitLen bool
	if !skipCtx {
		convContext, explicitLen, hasExplicitLen, err = p.loadContext(ctx, inv, prefs, false)
		if err != nil {
			return ResolvedAIPlan{}, nil, "error", backend, true, err
		}
	}

	consumed := append(slices.Clone(delta.ConsumedTags), imgConsumed...)
	instructions, err := p.loadInstructions(ctx, effectiveTags, consumed)
	if err != nil {
		return ResolvedAIPlan{}, nil, "error", backend, true, err
	}
	if len(delta.InlineInstructions) > 0 {
		combined := make([]string, 0, len(delta.InlineInstructions)+len(instructions))
		combined = append(combined, delta.InlineInstructions...)
		combined = append(combined, instructions...)
		instructions = combined
	}

	ref := inv.Ref
	if ref != "" && p.kv != nil {
		prefix, ok, getErr := p.kv.Get(ctx, store.Key("$prefix"))
		if getErr != nil {
			slog.WarnContext(ctx, "load $prefix failed", "err", getErr)
		} else if ok && prefix != "" && strings.HasPrefix(ref, prefix) {
			ref = strings.TrimSpace(strings.TrimPrefix(ref, prefix))
		}
	}

	userParts := buildUserParts(inv, delta.Parts, msg, ref)
	if len(userParts) == 0 {
		return ResolvedAIPlan{}, textResp(store.FormatAliasChain(chain)), "builtin", backend, true, nil
	}
	turnMessages := []model.Message{{Role: model.RoleUser, Parts: userParts}}
	allMessages := append(append([]model.Message(nil), convContext...), turnMessages...)
	enrichedText := extractTextParts(delta.Parts)

	jevRuleYAML, err := validateTarget(loc, target, instructions)
	if err != nil {
		return ResolvedAIPlan{}, nil, "error", backend, true, err
	}

	versusTargets, judgeTarget, err := p.resolveVersus(ctx, target, effectiveTags, instructions)
	if err != nil {
		return ResolvedAIPlan{}, nil, "error", backend, true, err
	}
	if len(versusTargets) > 0 && delta.PostProcess != nil {
		return ResolvedAIPlan{}, nil, "error", backend, true, model.ErrBadInput(i18n.ByLocale(loc,
			"该命令不支持与 #vs 多模型对比模式同时使用",
			"This command cannot be combined with #vs versus comparison mode",
		))
	}

	return ResolvedAIPlan{
		QQ:             inv.QQ,
		Group:          inv.Group,
		Target:         target,
		ImageOpts:      imageOpts,
		JevRuleYAML:    jevRuleYAML,
		Versus:         versusTargets,
		Judge:          judgeTarget,
		EffectiveTags:  effectiveTags,
		Instructions:   instructions,
		AllMessages:    allMessages,
		TurnMessages:   turnMessages,
		EnrichedText:   enrichedText,
		RawMsg:         msg,
		RawRef:         ref,
		JudgeQuestion:  buildJudgeQuestion(enrichedText, ref, msg),
		WantMemo:       inv.Tags.Has("memo"),
		SkipContext:    skipCtx,
		ExplicitLen:    explicitLen,
		HasExplicitLen: hasExplicitLen,
		PostProcess:    delta.PostProcess,
	}, nil, "", backend, false, nil
}

func (p *Pipeline) resolveVersus(
	ctx context.Context,
	primary provider.Target,
	tags *dsl.TagSet,
	instructions []string,
) ([]provider.Target, provider.Target, error) {
	versusTargets, err := p.resolveVersusTargets(ctx, primary, tags.Values("vs"))
	if err != nil {
		return nil, nil, err
	}
	if len(versusTargets) == 0 {
		return nil, nil, nil
	}

	loc := i18n.FromContext(ctx)
	for _, t := range versusTargets {
		if _, err := validateTarget(loc, t, instructions); err != nil {
			return nil, nil, err
		}
	}

	var judgeTarget provider.Target
	if rawJudge, ok := tags.First("judge"); ok && strings.TrimSpace(rawJudge) != "" {
		jt, jErr := p.resolveTargetSpec(ctx, rawJudge)
		if jErr != nil {
			return nil, nil, jErr
		}
		if _, isJev := jt.(provider.JevTarget); isJev {
			return nil, nil, model.ErrBadInput(i18n.Pick(ctx, "裁判模型不支持决策模型（jev）", "Judge model cannot be a decision model (jev)"))
		}
		judgeTarget = jt
	}
	return versusTargets, judgeTarget, nil
}

func (p *Pipeline) resolveTargetSpec(ctx context.Context, spec string) (provider.Target, error) {
	cleaned := strings.TrimPrefix(strings.TrimSpace(spec), "/")
	if cleaned == "" {
		return nil, model.ErrBadInput(i18n.Pick(ctx, "模型配置为空，请检查 set 别名设置", "Empty model configuration; check your set alias settings"))
	}
	if strings.Contains(cleaned, "/") {
		return provider.ParseTargetLocale(cleaned, i18n.FromContext(ctx))
	}
	resolved, _, err := p.resolveChain(ctx, []string{cleaned})
	if err != nil {
		return nil, err
	}
	return provider.ParseTargetLocale(resolved, i18n.FromContext(ctx))
}

func localizeParseError(loc i18n.Locale, err error) error {
	if pe, ok := errors.AsType[*dsl.ParseError](err); ok {
		switch pe.Code {
		case dsl.ErrContextFormat:
			return model.ErrBadInput(i18n.ByLocaleKey(loc, i18n.KeyDSLContextFormat))
		case dsl.ErrContextRange:
			return model.ErrBadInput(i18n.ByLocaleKey(loc, i18n.KeyDSLContextRange))
		}
	}
	return err
}

func peekRawHeaderLocale(msg string) (i18n.Locale, bool) {
	if msg == "" {
		return "", false
	}
	head := msg
	if idx := strings.IndexAny(head, " \t\r\n"); idx >= 0 {
		head = head[:idx]
	}
	if head == "" || (head[0] != '/' && head[0] != '#' && head[0] != '>' && head[0] != '<') {
		return "", false
	}
	hashIdx := strings.IndexByte(head, '#')
	if hashIdx < 0 {
		return "", false
	}
	tagsPart := head[hashIdx+1:]
	if ltIdx := strings.IndexAny(tagsPart, "<>"); ltIdx >= 0 {
		tagsPart = tagsPart[:ltIdx]
	}
	var tagLoc, langLoc i18n.Locale
	var hasTagLoc, hasLangLoc bool
	for seg := range strings.SplitSeq(tagsPart, "#") {
		switch seg {
		case "zh":
			tagLoc, hasTagLoc = i18n.Zh, true
		case "en":
			tagLoc, hasTagLoc = i18n.En, true
		default:
			if k, v, ok := strings.Cut(seg, ":"); ok && k == "lang" {
				if loc, parsed := i18n.ParseLocale(v); parsed {
					langLoc, hasLangLoc = loc, true
				}
			}
		}
	}
	if hasTagLoc {
		return tagLoc, true
	}
	if hasLangLoc {
		return langLoc, true
	}
	return "", false
}

func (p *Pipeline) resolveLocaleForRawRequest(ctx context.Context, req model.Request) i18n.Locale {
	if loc, ok := peekRawHeaderLocale(req.Msg); ok {
		return loc
	}
	prefs := &prefLoader{kv: p.kv, qq: req.QQ, group: req.Group}
	loc, err := resolveLocaleFromPrefs(ctx, prefs)
	if err != nil {
		return i18n.Zh
	}
	return loc
}

func (p *Pipeline) resolveVersusTargets(ctx context.Context, primary provider.Target, rawSpecs []string) ([]provider.Target, error) {
	if len(rawSpecs) == 0 {
		return nil, nil
	}
	seen := map[string]struct{}{primary.RawSpec(): {}}
	var out []provider.Target
	for _, spec := range rawSpecs {
		if len(out) >= 3 {
			break
		}
		if strings.TrimSpace(spec) == "" {
			continue
		}
		t, err := p.resolveTargetSpec(ctx, spec)
		if err != nil {
			return nil, err
		}
		if _, dup := seen[t.RawSpec()]; dup {
			continue
		}
		seen[t.RawSpec()] = struct{}{}
		out = append(out, t)
	}
	return out, nil
}

type prefLoader struct {
	kv     store.KVReader
	qq     string
	group  string
	loaded bool
	vals   map[string]string
}

func (l *prefLoader) get(ctx context.Context, field string) (string, error) {
	if l == nil || l.kv == nil {
		return "", nil
	}
	if !l.loaded {
		merged := make(map[string]string)
		if l.group != "" {
			global, err := l.kv.HGetAll(ctx, store.PrefGlobalKey(l.qq))
			if err != nil {
				return "", err
			}
			maps.Copy(merged, global)
		}
		scoped, err := l.kv.HGetAll(ctx, store.PrefKey(l.qq, l.group))
		if err != nil {
			return "", err
		}
		maps.Copy(merged, scoped)
		l.vals = merged
		l.loaded = true
	}
	return l.vals[field], nil
}

func resolveLocale(ctx context.Context, inv dsl.Invocation, prefs *prefLoader) (i18n.Locale, error) {
	var tagLoc i18n.Locale
	var hasTagLoc bool
	for _, tag := range inv.Tags.BareKeys() {
		switch tag {
		case "zh":
			tagLoc, hasTagLoc = i18n.Zh, true
		case "en":
			tagLoc, hasTagLoc = i18n.En, true
		}
	}
	if hasTagLoc {
		return tagLoc, nil
	}
	if raw, ok := inv.Tags.First("lang"); ok {
		if loc, parsed := i18n.ParseLocale(raw); parsed {
			return loc, nil
		}
	}
	return resolveLocaleFromPrefs(ctx, prefs)
}

func resolveLocaleFromPrefs(ctx context.Context, prefs *prefLoader) (i18n.Locale, error) {
	rawPref, err := prefs.get(ctx, "lang")
	if err != nil {
		return i18n.Zh, err
	}
	if loc, ok := i18n.ParseLocale(rawPref); ok {
		return loc, nil
	}
	return i18n.Zh, nil
}

func (p *Pipeline) findTagRoute(ctx context.Context, tags *dsl.TagSet) (string, error) {
	if p.kv == nil {
		return "", nil
	}
	var candidateTags []string
	var keys []store.ScalarKey
	for _, tag := range tags.BareKeys() {
		if tag == "" || tag == "zh" || tag == "en" {
			continue
		}
		candidateTags = append(candidateTags, tag)
		keys = append(keys, store.AliasKey("#"+tag))
	}
	if len(keys) == 0 {
		return "", nil
	}
	_, found, err := p.kv.MGet(ctx, keys...)
	if err != nil {
		return "", err
	}
	for i, ok := range found {
		if ok {
			return "#" + candidateTags[i], nil
		}
	}
	return "", nil
}

func (p *Pipeline) resolveChain(ctx context.Context, start []string) (name string, chain []string, err error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.resolve_chain")
	defer func() {
		span.SetAttributes(
			attribute.Int("rachibot.chain_depth", len(chain)),
			attribute.String("rachibot.resolved_model", name),
		)
		telemetry.EndSpan(span, err)
	}()
	if p.kv == nil && len(start) > 0 && !strings.Contains(strings.TrimPrefix(strings.TrimSpace(start[len(start)-1]), "/"), "/") {
		return "", nil, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置存储服务（Redis/KV）", "Storage backend (Redis/KV) is not configured"))
	}
	return store.ResolveAliasChain(ctx, p.kv, start, maxContextLength)
}

func (p *Pipeline) loadContext(ctx context.Context, inv dsl.Invocation, prefs *prefLoader, forceInspect bool) (out []model.Message, explicitLen int, hasExplicitLen bool, err error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.load_context")
	defer func() {
		span.SetAttributes(attribute.Int("rachibot.context_messages", len(out)))
		telemetry.EndSpan(span, err)
	}()

	out = []model.Message{}
	hasExplicit := forceInspect || inv.Context.Enabled() || inv.Tags.Has("context")
	if !hasExplicit {
		featCtx, err := prefs.get(ctx, "context")
		if err != nil {
			return nil, 0, false, err
		}
		if featCtx != "true" {
			return out, 0, false, nil
		}
	}

	var length int
	if n, ok := inv.Context.Length(); ok {
		length = n
		explicitLen = n
		hasExplicitLen = true
	} else if v, ok := inv.Tags.First("context"); ok {
		parsed, convErr := strconv.Atoi(strings.TrimSpace(v))
		if convErr != nil {
			return nil, 0, false, model.ErrBadInput(i18n.T(ctx, i18n.KeyDSLContextFormat))
		}
		if parsed < 0 || parsed > maxContextLength {
			return nil, 0, false, model.ErrBadInput(i18n.T(ctx, i18n.KeyDSLContextRange))
		}
		length = parsed
		explicitLen = parsed
		hasExplicitLen = true
	} else {
		featLen, err := prefs.get(ctx, "length")
		if err != nil {
			return nil, 0, false, err
		}
		length, _ = parseContextLength(featLen, defaultContext)
	}

	if length <= 0 || p.kv == nil {
		return out, explicitLen, hasExplicitLen, nil
	}

	rawItems, err := p.kv.LRange(ctx, store.ContextKey(inv.QQ, inv.Group), -int64(length), -1)
	if err != nil {
		return nil, 0, false, err
	}
	for _, item := range rawItems {
		var turn []model.Message
		if err := json.Unmarshal([]byte(item), &turn); err != nil {
			slog.WarnContext(ctx, "skip corrupt context entry", "qq", inv.QQ, "group", inv.Group, "err", err)
			continue
		}
		out = append(out, turn...)
	}
	return out, explicitLen, hasExplicitLen, nil
}

func (p *Pipeline) loadInstructions(
	ctx context.Context,
	tags *dsl.TagSet,
	consumedTags []string,
) (instructions []string, err error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.load_instructions")
	defer func() {
		span.SetAttributes(attribute.Int("rachibot.instructions_count", len(instructions)))
		telemetry.EndSpan(span, err)
	}()

	activeTags, keys := planInstructionTags(tags, consumedTags)
	if len(keys) == 0 {
		return nil, nil
	}
	if p.kv == nil {
		return nil, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置存储服务（Redis/KV）", "Storage backend (Redis/KV) is not configured"))
	}

	vals, found, err := p.kv.MGet(ctx, keys...)
	if err != nil {
		return nil, err
	}
	instructions = make([]string, 0, len(keys))
	for i, tag := range activeTags {
		if !found[i] {
			return nil, model.ErrMissing(i18n.PickF(ctx, "未找到提示词标签 #%s，可用 /x set #%s <提示词内容> 设置", "Prompt tag #%s not found; set it with /x set #%s <prompt>", tag, tag))
		}
		instructions = append(instructions, vals[i])
	}
	return instructions, nil
}

func (p *Pipeline) inspectContext(ctx context.Context, inv dsl.Invocation, prefs *prefLoader) (model.Response, string, error) {
	convContext, _, _, err := p.loadContext(ctx, inv, prefs, true)
	if err != nil {
		return nil, "error", err
	}
	if inv.Tags.Has("raw") {
		return model.JSONResponse{Value: convContext}, "builtin", nil
	}
	if len(convContext) == 0 {
		return textResp(i18n.T(ctx, i18n.KeyContextEmpty)), "builtin", nil
	}
	return textResp(formatContextSummary(convContext)), "builtin", nil
}

func textResp(s string) model.Response {
	return model.TextResponse{Text: s}
}
