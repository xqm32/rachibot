// Package pipeline orchestrates the request lifecycle from parsing through immutable IR lowering to evaluation.
package pipeline

import (
	"context"
	"errors"
	"log/slog"
	"slices"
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

const (
	builtinChain   = "chain"
	builtinClear   = "clear"
	builtinContext = "context"
	builtinName    = "name"
)

// BuiltinCommandNames returns the sorted list of command words handled directly by the pipeline.
func BuiltinCommandNames() []string {
	return []string{builtinChain, builtinClear, builtinContext, builtinName}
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
		case builtinClear:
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
		case builtinContext:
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

	if !inv.Escaped && (inv.Tags.HasBare(builtinName) || msg == builtinName) {
		return ResolvedAIPlan{}, textResp(name), "builtin", backend, true, nil
	}
	if !inv.Escaped && (inv.Tags.HasBare(builtinChain) || msg == builtinChain) {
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

func textResp(s string) model.Response {
	return model.TextResponse{Text: s}
}
