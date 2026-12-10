// Package pipeline orchestrates the request lifecycle from parsing through immutable IR lowering to evaluation.
package pipeline

import (
	"context"
	"encoding/json"
	"errors"
	"log/slog"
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
	"golang.org/x/sync/singleflight"
)

var defaultTracer = otel.Tracer("rachibot/pipeline")

const (
	defaultRaceTimeout = 90 * time.Second
	defaultBGTimeout   = 10 * time.Minute
	defaultMaxBGJobs   = 64
)

// ObjectStore defines the object storage operations required for generated images.
type ObjectStore interface {
	Exists(ctx context.Context, key string) (bool, error)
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
	BaseContext     context.Context
	Deps            *command.Deps
	KV              store.KVStore
	MainS3          ObjectStore
	Memos           MemoStore
	Gemini          provider.GeminiProvider
	OpenRouter      provider.OpenRouterProvider
	Decider         provider.Decider
	OpenCode        provider.OpenCodeProvider
	Tracer          trace.Tracer
	RaceTimeout     time.Duration
	BGTimeout       time.Duration
	MaxBGJobs       int
	RateLimitPerMin int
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
	baseCtx         context.Context
	deps            *command.Deps
	kv              store.KVStore
	mainS3          ObjectStore
	memos           MemoStore
	gemini          provider.GeminiProvider
	openRouter      provider.OpenRouterProvider
	decider         provider.Decider
	openCode        provider.OpenCodeProvider
	tracer          trace.Tracer
	raceTimeout     time.Duration
	pool            *bg.Pool
	limiter         *bg.RateLimiter
	poolLimiters    [3]*bg.AdaptiveLimiter
	memoRetryBudget *bg.RetryBudget
	imgCacheSF      singleflight.Group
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
		poolLimiters: [3]*bg.AdaptiveLimiter{
			poolGemini:     bg.NewAdaptiveLimiter(bg.AdaptiveConfig{}),
			poolOpenRouter: bg.NewAdaptiveLimiter(bg.AdaptiveConfig{}),
			poolOpenCode:   bg.NewAdaptiveLimiter(bg.AdaptiveConfig{}),
		},
		memoRetryBudget: bg.NewRetryBudget(10, 0.2),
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
		if isClientError(err) {
			slog.WarnContext(ctx, "request failed", "qq", req.QQ, "group", req.Group, "err", err)
		} else {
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
	span := trace.SpanFromContext(ctx)
	inv, err := dsl.Parse(req)
	if err != nil {
		loc := p.resolveLocaleForRawRequest(ctx, req)
		return nil, "error", "", localizeParseError(loc, err)
	}
	loc, err := p.resolveLocale(ctx, inv)
	if err != nil {
		return nil, "error", "", err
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

	chainStart := slices.Clone(inv.Chain)
	var tagRoute string
	if inv.Name == "" {
		tagRoute, err = p.findTagRoute(ctx, inv.Tags)
		if err != nil {
			return nil, "error", "", err
		}
		if tagRoute != "" {
			chainStart = []string{tagRoute}
			span.SetAttributes(attribute.String("rachibot.tag_route", tagRoute))
		}
	}

	if inv.Name == "" && tagRoute == "" {
		if resp, handled, err := command.RunShortCircuit(ctx, p.deps, inv); err != nil || handled {
			return resp, "short_circuit", "", err
		}
	}

	if !inv.Escaped {
		switch {
		case inv.Msg == "clear" && inv.Name == "":
			n, err := p.kv.Del(ctx, store.ContextKey(inv.QQ, inv.Group))
			if err != nil {
				return nil, "error", "", err
			}
			if n == 0 {
				return textResp(i18n.T(ctx, i18n.KeyClearEmpty)), "builtin", "", nil
			}
			return textResp(i18n.T(ctx, i18n.KeyClearDone)), "builtin", "", nil
		case (inv.Msg == "context" && inv.Name == "") || (inv.Msg == "" && inv.Ref == "" && inv.Attachment == nil && inv.Context.Enabled()):
			convContext, _, _, err := p.loadContext(ctx, inv, true)
			if err != nil {
				return nil, "error", "", err
			}
			if inv.Tags.Has("raw") {
				return model.JSONResponse{Value: convContext}, "builtin", "", nil
			}
			if len(convContext) == 0 {
				return textResp(i18n.T(ctx, i18n.KeyContextEmpty)), "builtin", "", nil
			}
			return textResp(formatContextSummary(convContext)), "builtin", "", nil
		}
	}

	enrichOutcome, err := command.RunEnrichers(ctx, p.deps, inv)
	if err != nil {
		return nil, "error", "", err
	}
	var delta command.PromptDelta
	switch o := enrichOutcome.(type) {
	case command.ShortCircuitOutcome:
		return o.Response, "enricher_short", "", nil
	case command.ContinueOutcome:
		delta = o.Delta
	}

	if delta.RouteOverride != "" {
		chainStart = append(chainStart, delta.RouteOverride)
	}
	msg := inv.Msg
	if delta.MsgOverride != nil {
		msg = *delta.MsgOverride
	}

	name, chain, err := p.resolveChain(ctx, chainStart)
	if err != nil {
		return nil, "error", "", err
	}
	target, err := provider.ParseTargetLocale(name, loc)
	if err != nil {
		return nil, "error", "", err
	}
	effectiveTags := inv.Tags
	if delta.ExtraTags != nil {
		effectiveTags = inv.Tags.Merge(delta.ExtraTags)
	}
	imageOpts, imgConsumed := extractImageOptions(target, effectiveTags)

	if !inv.Escaped && (inv.Tags.HasBare("name") || msg == "name") {
		return textResp(name), "builtin", target.Backend(), nil
	}
	if !inv.Escaped && (inv.Tags.HasBare("chain") || msg == "chain") {
		return textResp(store.FormatAliasChain(chain)), "builtin", target.Backend(), nil
	}

	skipCtx := delta.SkipContext && !inv.Context.Enabled() && !inv.Tags.Has("context")
	var convContext []model.Message
	var explicitLen int
	var hasExplicitLen bool
	if !skipCtx {
		convContext, explicitLen, hasExplicitLen, err = p.loadContext(ctx, inv, false)
		if err != nil {
			return nil, "error", target.Backend(), err
		}
	}

	consumed := append(slices.Clone(delta.ConsumedTags), imgConsumed...)
	instructions, err := p.loadInstructions(ctx, effectiveTags, consumed)
	if err != nil {
		return nil, "error", target.Backend(), err
	}
	if len(delta.InlineInstructions) > 0 {
		combined := make([]string, 0, len(delta.InlineInstructions)+len(instructions))
		combined = append(combined, delta.InlineInstructions...)
		combined = append(combined, instructions...)
		instructions = combined
	}

	ref := inv.Ref
	if ref != "" {
		prefix, ok, err := p.kv.Get(ctx, store.Key("$prefix"))
		if err != nil {
			slog.WarnContext(ctx, "load $prefix failed", "err", err)
		} else if ok && prefix != "" && strings.HasPrefix(ref, prefix) {
			ref = strings.TrimSpace(strings.TrimPrefix(ref, prefix))
		}
	}

	userParts := buildUserParts(inv, delta.Parts, msg, ref)
	if len(userParts) == 0 {
		return textResp(store.FormatAliasChain(chain)), "builtin", target.Backend(), nil
	}
	turnMessages := []model.Message{{Role: model.RoleUser, Parts: userParts}}
	allMessages := append(append([]model.Message(nil), convContext...), turnMessages...)
	enrichedText := extractTextParts(delta.Parts)

	call, err := buildProviderCall(loc, target, instructions, allMessages, imageOpts, enrichedText, msg, ref)
	if err != nil {
		return nil, "error", target.Backend(), err
	}

	mode, err := p.resolveEvalMode(ctx, target, inv.Tags, instructions, allMessages, enrichedText, msg, ref)
	if err != nil {
		return nil, "error", target.Backend(), err
	}

	if !skipCtx && hasExplicitLen {
		if _, saveErr := p.kv.HSet(ctx, store.PrefKey(inv.QQ, inv.Group), "length", strconv.Itoa(explicitLen)); saveErr != nil {
			slog.WarnContext(ctx, "save context length failed", "qq", inv.QQ, "group", inv.Group, "err", saveErr)
		}
	}

	plan := ResolvedAIPlan{
		QQ:                inv.QQ,
		Group:             inv.Group,
		Call:              call,
		Mode:              mode,
		Instructions:      instructions,
		AllMessages:       allMessages,
		TurnMessages:      turnMessages,
		RawMsg:            msg,
		RawRef:            ref,
		JudgeQuestion:     buildJudgeQuestion(enrichedText, ref, msg),
		WantMemo:          inv.Tags.Has("memo"),
		SkipContext:       skipCtx,
		ImageCacheKey:     computeImageCacheKey(delta.ImageCache.Namespace, call),
		ImageCacheRefresh: delta.ImageCache.Refresh,
		PostProcess:       delta.PostProcess,
	}
	var (
		resp    model.Response
		outcome string
	)
	if plan.ImageCacheKey != "" && p.mainS3 != nil {
		resp, outcome, err = p.evalWithImageCache(ctx, plan)
	} else {
		resp, outcome, err = p.evalAIPlan(ctx, plan)
	}
	return resp, outcome, call.Backend(), err
}

type cachedImageArtifact struct {
	keys         []string
	fallbackText string
	preExisting  bool
}

func (p *Pipeline) tryImageCacheHit(ctx context.Context, key string) (model.Response, bool) {
	exists, err := p.mainS3.Exists(ctx, key)
	if err != nil {
		if !errors.Is(err, store.ErrS3NotConfigured) {
			slog.WarnContext(ctx, "image cache Exists check failed", "key", key, "err", err)
		}
		return nil, false
	}
	if !exists {
		return nil, false
	}
	presigned, err := p.mainS3.PresignGet(ctx, key, time.Hour)
	if err != nil {
		slog.WarnContext(ctx, "image cache PresignGet failed", "key", key, "err", err)
		return nil, false
	}
	return model.ImagesResponse{URLs: []string{presigned}}, true
}

func (p *Pipeline) evalWithImageCache(ctx context.Context, plan ResolvedAIPlan) (model.Response, string, error) {
	switch plan.Mode.(type) {
	case nil, singleMode:
	case versusMode:
		return p.evalAIPlan(ctx, plan)
	}
	if plan.PostProcess != nil || plan.WantMemo {
		return p.evalAIPlan(ctx, plan)
	}

	if !plan.ImageCacheRefresh {
		if cached, hit := p.tryImageCacheHit(ctx, plan.ImageCacheKey); hit {
			trace.SpanFromContext(ctx).SetAttributes(attribute.String("rachibot.image_cache", "hit"))
			return cached, "cache_hit", nil
		}
	}

	loc := i18n.FromContext(ctx)
	parentLink := trace.LinkFromContext(ctx)
	sfKey := plan.ImageCacheKey
	if plan.ImageCacheRefresh {
		sfKey = "refresh:" + plan.ImageCacheKey
	}
	ch := p.imgCacheSF.DoChan(sfKey, func() (any, error) {
		flightCtx, cancel := context.WithTimeout(p.baseCtx, p.raceTimeout)
		defer cancel()
		flightCtx = i18n.WithLocale(flightCtx, loc)
		return p.fillImageCache(flightCtx, parentLink, plan)
	})

	select {
	case <-ctx.Done():
		return nil, "error", ctx.Err()
	case res := <-ch:
		if res.Err != nil {
			return nil, "error", res.Err
		}
		art := res.Val.(cachedImageArtifact)
		cacheStatus := "miss"
		switch {
		case plan.ImageCacheRefresh:
			cacheStatus = "refresh"
		case res.Shared || art.preExisting:
			cacheStatus = "hit"
		}
		trace.SpanFromContext(ctx).SetAttributes(attribute.String("rachibot.image_cache", cacheStatus))

		if len(art.keys) == 0 {
			return textResp(art.fallbackText), "ai", nil
		}

		urls := make([]string, 0, len(art.keys))
		for _, key := range art.keys {
			presigned, presignErr := p.mainS3.PresignGet(ctx, key, time.Hour)
			if presignErr != nil {
				return nil, "error", presignErr
			}
			urls = append(urls, presigned)
		}
		outcome := "ai"
		if cacheStatus == "hit" {
			outcome = "cache_hit"
		}
		return model.ImagesResponse{URLs: urls}, outcome, nil
	}
}

func (p *Pipeline) fillImageCache(
	ctx context.Context,
	parentLink trace.Link,
	plan ResolvedAIPlan,
) (art cachedImageArtifact, err error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.image_cache_fill",
		trace.WithLinks(parentLink),
		trace.WithAttributes(
			attribute.String("rachibot.provider", plan.Call.Backend()),
			attribute.String("rachibot.model", plan.Call.ModelID()),
			attribute.Bool("rachibot.image_cache_refresh", plan.ImageCacheRefresh),
		),
	)
	defer func() { telemetry.EndSpan(span, err) }()

	if !plan.ImageCacheRefresh {
		exists, existsErr := p.mainS3.Exists(ctx, plan.ImageCacheKey)
		if existsErr == nil && exists {
			return cachedImageArtifact{
				keys:        []string{plan.ImageCacheKey},
				preExisting: true,
			}, nil
		}
	}

	res, genErr := p.generate(ctx, plan)
	if genErr != nil {
		return cachedImageArtifact{}, genErr
	}
	p.recordUsage(ctx, plan.QQ, plan.Group, res.ModelID, res.Usage)
	if len(res.Images) == 0 {
		return cachedImageArtifact{
			fallbackText: res.Text,
		}, nil
	}

	keys := make([]string, 0, len(res.Images))
	for _, img := range res.Images {
		key := plan.ImageCacheKey
		if len(res.Images) != 1 {
			id, idErr := model.UUIDv7()
			if idErr != nil {
				return cachedImageArtifact{}, idErr
			}
			key = id + "." + imageExt(img.MediaType)
		}
		if putErr := p.mainS3.Put(ctx, key, img.Data, img.MediaType); putErr != nil {
			return cachedImageArtifact{}, putErr
		}
		keys = append(keys, key)
	}
	return cachedImageArtifact{keys: keys}, nil
}

func (p *Pipeline) resolveEvalMode(
	ctx context.Context,
	primary provider.Target,
	tags *dsl.TagSet,
	instructions []string,
	allMessages []model.Message,
	enrichedText, rawMsg, rawRef string,
) (evalMode, error) {
	versusTargets, err := p.resolveVersusTargets(ctx, primary, tags.Values("vs"))
	if err != nil {
		return nil, err
	}
	if len(versusTargets) == 0 {
		return singleMode{}, nil
	}

	opponents := make([]ProviderCall, 0, len(versusTargets))
	loc := i18n.FromContext(ctx)
	for _, t := range versusTargets {
		call, callErr := buildProviderCall(loc, t, instructions, allMessages, nil, enrichedText, rawMsg, rawRef)
		if callErr != nil {
			return nil, callErr
		}
		opponents = append(opponents, call)
	}

	var judgeTarget provider.Target
	if rawJudge, ok := tags.First("judge"); ok && strings.TrimSpace(rawJudge) != "" {
		jt, jErr := p.resolveTargetSpec(ctx, rawJudge)
		if jErr != nil {
			return nil, jErr
		}
		if _, isJev := jt.(provider.JevTarget); isJev {
			return nil, model.ErrBadInput(i18n.Pick(ctx, "裁判模型不支持决策模型（jev）", "Judge model cannot be a decision model (jev)"))
		}
		judgeTarget = jt
	}
	return versusMode{
		Opponents: opponents,
		Judge:     judgeTarget,
	}, nil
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
	var resolved i18n.Locale
	var found bool
	for seg := range strings.SplitSeq(tagsPart, "#") {
		switch seg {
		case "zh":
			resolved, found = i18n.Zh, true
		case "en":
			resolved, found = i18n.En, true
		default:
			if k, v, ok := strings.Cut(seg, ":"); ok && k == "lang" {
				if loc, parsed := i18n.ParseLocale(v); parsed {
					resolved, found = loc, true
				}
			}
		}
	}
	return resolved, found
}

func (p *Pipeline) resolveLocaleForRawRequest(ctx context.Context, req model.Request) i18n.Locale {
	if loc, ok := peekRawHeaderLocale(req.Msg); ok {
		return loc
	}
	if p.kv == nil {
		return i18n.Zh
	}
	rawPref, found, err := p.kv.HGet(ctx, store.PrefKey(req.QQ, req.Group), "lang")
	if err == nil && found {
		if loc, ok := i18n.ParseLocale(rawPref); ok {
			return loc
		}
	}
	if req.Group != "" {
		rawPref, found, err = p.kv.HGet(ctx, store.PrefGlobalKey(req.QQ), "lang")
		if err == nil && found {
			if loc, ok := i18n.ParseLocale(rawPref); ok {
				return loc
			}
		}
	}
	return i18n.Zh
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

func (p *Pipeline) resolveLocale(ctx context.Context, inv dsl.Invocation) (i18n.Locale, error) {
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
	if p.kv == nil {
		return i18n.Zh, nil
	}
	rawPref, found, err := p.kv.HGet(ctx, store.PrefKey(inv.QQ, inv.Group), "lang")
	if err != nil {
		return i18n.Zh, err
	}
	if !found && inv.Group != "" {
		rawPref, _, err = p.kv.HGet(ctx, store.PrefGlobalKey(inv.QQ), "lang")
		if err != nil {
			return i18n.Zh, err
		}
	}
	if loc, ok := i18n.ParseLocale(rawPref); ok {
		return loc, nil
	}
	return i18n.Zh, nil
}

func (p *Pipeline) findTagRoute(ctx context.Context, tags *dsl.TagSet) (string, error) {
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
	return store.ResolveAliasChain(ctx, p.kv, start, maxContextLength)
}

func (p *Pipeline) loadContext(ctx context.Context, inv dsl.Invocation, forceInspect bool) (out []model.Message, explicitLen int, hasExplicitLen bool, err error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.load_context")
	defer func() {
		span.SetAttributes(attribute.Int("rachibot.context_messages", len(out)))
		telemetry.EndSpan(span, err)
	}()

	out = []model.Message{}
	hasExplicit := forceInspect || inv.Context.Enabled() || inv.Tags.Has("context")
	prefKey := store.PrefKey(inv.QQ, inv.Group)
	if !hasExplicit {
		featCtx, found, err := p.kv.HGet(ctx, prefKey, "context")
		if err != nil {
			return nil, 0, false, err
		}
		if !found && inv.Group != "" {
			featCtx, _, err = p.kv.HGet(ctx, store.PrefGlobalKey(inv.QQ), "context")
			if err != nil {
				return nil, 0, false, err
			}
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
		length, hasExplicitLen = parseContextLength(v, defaultContext)
		if hasExplicitLen {
			explicitLen = length
		}
	} else {
		featLen, found, err := p.kv.HGet(ctx, prefKey, "length")
		if err != nil {
			return nil, 0, false, err
		}
		if !found && inv.Group != "" {
			featLen, _, err = p.kv.HGet(ctx, store.PrefGlobalKey(inv.QQ), "length")
			if err != nil {
				return nil, 0, false, err
			}
		}
		length, _ = parseContextLength(featLen, defaultContext)
	}

	if length <= 0 {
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

	vals, found, err := p.kv.MGet(ctx, keys...)
	if err != nil {
		return nil, err
	}
	instructions = make([]string, 0, len(keys))
	for i, tag := range activeTags {
		if !found[i] {
			return nil, model.ErrMissing(i18n.PickF(ctx, "未找到提示词标签 #%s，可用 set #%s <提示词内容> 设置", "Prompt tag #%s not found; set it with set #%s <prompt>", tag, tag))
		}
		instructions = append(instructions, vals[i])
	}
	return instructions, nil
}

func textResp(s string) model.Response {
	return model.TextResponse{Text: s}
}
