// Package pipeline orchestrates the request lifecycle from parsing through immutable IR lowering to evaluation.
package pipeline

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/bg"
	"github.com/xqm32/rachibot/internal/command"
	"github.com/xqm32/rachibot/internal/dsl"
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
	defaultRaceTimeout = 90 * time.Second
	defaultBGTimeout   = 10 * time.Minute
	defaultMaxBGJobs   = 64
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

// Pipeline orchestrates the multi-pass request lifecycle:
// Parse -> TagRoute -> ShortCircuit -> Builtins -> Enrich -> ResolveChain -> Context/Instructions -> Eval.
type Pipeline struct {
	deps        *command.Deps
	kv          store.KVStore
	mainS3      ObjectStore
	memos       MemoStore
	gemini      provider.GeminiProvider
	openRouter  provider.OpenRouterProvider
	decider     provider.Decider
	openCode    provider.OpenCodeProvider
	tracer      trace.Tracer
	raceTimeout time.Duration
	pool        *bg.Pool
	limiter     *bg.RateLimiter
}

// New constructs a Pipeline from opts.
func New(opts Options) *Pipeline {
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
		pool:        bg.New(opts.BaseContext, maxBG, bgTimeout),
		limiter:     bg.NewRateLimiter(opts.RateLimitPerMin),
	}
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
	defer func() { telemetry.EndSpan(span, err) }()

	slog.InfoContext(ctx, "handle request",
		"qq", req.QQ,
		"group", req.Group,
		"text", req.Msg,
		"ref", req.Ref,
		"image", model.TruncateRunes(req.Image, 42),
	)

	if p.limiter != nil && !p.limiter.Allow(req.QQ) {
		err = model.ErrDenied("请求过于频繁，请稍后再试")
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
	if errors.Is(err, model.ErrInvalidInput) ||
		errors.Is(err, model.ErrNotFound) ||
		errors.Is(err, model.ErrForbidden) ||
		errors.Is(err, model.ErrUnprocessable) {
		return true
	}
	if he, ok := errors.AsType[*model.HTTPError](err); ok && he.Code >= 400 && he.Code < 500 {
		return true
	}
	return false
}

func (p *Pipeline) handle(ctx context.Context, req model.Request) (model.Response, string, string, error) {
	span := trace.SpanFromContext(ctx)
	inv, err := dsl.Parse(req)
	if err != nil {
		return nil, "error", "", err
	}
	span.SetAttributes(
		attribute.String("rachibot.route", inv.Name),
		attribute.Int("rachibot.tags_count", len(inv.Tags.Keys())),
		attribute.Bool("rachibot.has_image", inv.Attachment != nil),
		attribute.Bool("rachibot.has_ref", inv.Ref != ""),
		attribute.Bool("rachibot.context_enabled", inv.Context.Enabled()),
		attribute.Bool("rachibot.escaped", inv.Escaped),
	)

	chainStart := slices.Clone(inv.Chain)
	if inv.Name == "" {
		tagRoute, err := p.findTagRoute(ctx, inv.Tags)
		if err != nil {
			return nil, "error", "", err
		}
		if tagRoute != "" {
			chainStart = []string{tagRoute}
			span.SetAttributes(attribute.String("rachibot.tag_route", tagRoute))
		}
	}

	if resp, handled, err := command.RunShortCircuit(ctx, p.deps, inv); err != nil || handled {
		return resp, "short_circuit", "", err
	}

	if !inv.Escaped {
		switch inv.Msg {
		case "clear":
			n, err := p.kv.Del(ctx, store.ContextKey(inv.QQ, inv.Group))
			if err != nil {
				return nil, "error", "", err
			}
			return textResp(strconv.FormatInt(n, 10)), "builtin", "", nil
		case "context":
			convContext, err := p.loadContext(ctx, inv, true)
			if err != nil {
				return nil, "error", "", err
			}
			if inv.Tags.Has("raw") {
				return model.JSONResponse{Value: convContext}, "builtin", "", nil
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
	target, err := provider.ParseTarget(name)
	if err != nil {
		return nil, "error", "", err
	}
	imageOpts, imgConsumed := extractImageOptions(target, inv.Tags)

	if !inv.Escaped && (inv.Tags.HasBare("name") || msg == "name") {
		return textResp(name), "builtin", target.Backend(), nil
	}
	if !inv.Escaped && (inv.Tags.HasBare("chain") || msg == "chain") {
		return textResp(formatChain(chain)), "builtin", target.Backend(), nil
	}

	convContext, err := p.loadContext(ctx, inv, false)
	if err != nil {
		return nil, "error", target.Backend(), err
	}

	consumed := append(slices.Clone(delta.ConsumedTags), imgConsumed...)
	instructions, err := p.loadInstructions(ctx, inv.Tags, delta.ExtraTags, consumed)
	if err != nil {
		return nil, "error", target.Backend(), err
	}
	if len(delta.InlineInstructions) > 0 {
		combined := make([]string, 0, len(delta.InlineInstructions)+len(instructions))
		combined = append(combined, delta.InlineInstructions...)
		combined = append(combined, instructions...)
		instructions = combined
	}

	mode, err := p.resolveEvalMode(ctx, target, inv.Tags)
	if err != nil {
		return nil, "error", target.Backend(), err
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
		return textResp(formatChain(chain)), "builtin", target.Backend(), nil
	}
	turnMessages := []model.Message{{Role: model.RoleUser, Parts: userParts}}
	allMessages := append(append([]model.Message(nil), convContext...), turnMessages...)

	plan := ResolvedAIPlan{
		QQ:           inv.QQ,
		Group:        inv.Group,
		Target:       target,
		Mode:         mode,
		Instructions: instructions,
		AllMessages:  allMessages,
		TurnMessages: turnMessages,
		RawMsg:       msg,
		RawRef:       ref,
		WantMemo:     inv.Tags.Has("memo"),
		ImageOpts:    imageOpts,
		PostProcess:  delta.PostProcess,
	}
	resp, outcome, err := p.evalAIPlan(ctx, plan)
	return resp, outcome, target.Backend(), err
}

func (p *Pipeline) resolveEvalMode(ctx context.Context, primary provider.Target, tags *dsl.TagSet) (evalMode, error) {
	if pipeSpecs := tags.Values("pipe"); len(pipeSpecs) > 0 {
		var stages []provider.Target
		for _, spec := range pipeSpecs {
			if len(stages) >= 3 {
				break
			}
			if strings.TrimSpace(spec) == "" {
				continue
			}
			t, err := p.resolveTargetSpec(ctx, spec)
			if err != nil {
				return nil, err
			}
			stages = append(stages, t)
		}
		if len(stages) > 0 {
			return pipeMode{Stages: stages}, nil
		}
	}

	if rawOpponent, ok := tags.First("debate"); ok && strings.TrimSpace(rawOpponent) != "" {
		opp, err := p.resolveTargetSpec(ctx, rawOpponent)
		if err != nil {
			return nil, err
		}
		rounds := 2
		if rawRounds, hasRounds := tags.First("rounds"); hasRounds {
			if n, convErr := strconv.Atoi(strings.TrimSpace(rawRounds)); convErr == nil {
				rounds = min(max(n, 1), 3)
			}
		}
		var judgeTarget provider.Target
		if rawJudge, hasJudge := tags.First("judge"); hasJudge && strings.TrimSpace(rawJudge) != "" {
			jt, jErr := p.resolveTargetSpec(ctx, rawJudge)
			if jErr != nil {
				return nil, jErr
			}
			judgeTarget = jt
		}
		return debateMode{
			Opponent: opp,
			Rounds:   rounds,
			Judge:    judgeTarget,
		}, nil
	}

	versusTargets, err := p.resolveVersusTargets(ctx, primary, tags.Values("vs"))
	if err != nil {
		return nil, err
	}
	if len(versusTargets) > 0 {
		var judgeTarget provider.Target
		if rawJudge, ok := tags.First("judge"); ok && strings.TrimSpace(rawJudge) != "" {
			jt, jErr := p.resolveTargetSpec(ctx, rawJudge)
			if jErr != nil {
				return nil, jErr
			}
			judgeTarget = jt
		}
		return versusMode{
			Opponents: versusTargets,
			Judge:     judgeTarget,
		}, nil
	}
	return singleMode{}, nil
}

func (p *Pipeline) resolveTargetSpec(ctx context.Context, spec string) (provider.Target, error) {
	cleaned := strings.TrimPrefix(strings.TrimSpace(spec), "/")
	if cleaned == "" {
		return nil, model.ErrBadInput("模型配置为空，请检查 /xset 别名设置")
	}
	if strings.Contains(cleaned, "/") {
		return provider.ParseTarget(cleaned)
	}
	resolved, _, err := p.resolveChain(ctx, []string{cleaned})
	if err != nil {
		return nil, err
	}
	return provider.ParseTarget(resolved)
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

func (p *Pipeline) findTagRoute(ctx context.Context, tags *dsl.TagSet) (string, error) {
	var candidateTags []string
	var keys []store.ScalarKey
	for _, tag := range tags.BareKeys() {
		if tag == "" {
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
	chain = slices.Clone(start)
	defer func() {
		span.SetAttributes(
			attribute.Int("rachibot.chain_depth", len(chain)),
			attribute.String("rachibot.resolved_model", name),
		)
		telemetry.EndSpan(span, err)
	}()

	if len(chain) == 0 {
		return "", nil, model.ErrBadInput("未指定模型，请在消息开头加上 /别名 或 /provider/model\n示例：/x/g 你好")
	}
	name = chain[len(chain)-1]
	seen := map[string]struct{}{name: {}}
	for !strings.Contains(name, "/") {
		if len(chain) > maxContextLength {
			return "", nil, model.ErrBadInput("模型别名跳转层级过深（最多 42 层），请检查 /xset 配置")
		}
		val, ok, err := p.kv.Get(ctx, store.AliasKey(name))
		if err != nil {
			return "", nil, err
		}
		if !ok {
			last := chain[len(chain)-1]
			return "", nil, model.ErrMissing(fmt.Sprintf("未找到模型别名 %s（调用链：%s），可用 /xset /%s <provider/model> 设置，或发 /xlist models 查看可用模型", last, formatChain(chain), last))
		}
		next := strings.TrimPrefix(strings.TrimSpace(val), "/")
		chain = append(chain, next)
		if _, dup := seen[next]; dup {
			return "", nil, model.ErrBadInput(fmt.Sprintf("检测到模型别名循环引用：%s，请用 /xset 修改", formatChain(chain)))
		}
		seen[next] = struct{}{}
		name = next
	}
	return name, chain, nil
}

func (p *Pipeline) loadContext(ctx context.Context, inv dsl.Invocation, forceInspect bool) (out []model.Message, err error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.load_context")
	defer func() {
		span.SetAttributes(attribute.Int("rachibot.context_messages", len(out)))
		telemetry.EndSpan(span, err)
	}()

	out = []model.Message{}
	hasExplicit := forceInspect || inv.Context.Enabled() || inv.Tags.Has("context")
	featKey := store.FeatureKey(inv.QQ)
	if !hasExplicit {
		featCtx, _, err := p.kv.HGet(ctx, featKey, "context")
		if err != nil {
			return nil, err
		}
		if featCtx != "true" {
			return out, nil
		}
	}

	var length int
	var hasExplicitLen bool
	if n, ok := inv.Context.Length(); ok {
		length = clampContextLength(n, defaultContext)
		hasExplicitLen = true
	} else if v, ok := inv.Tags.First("context"); ok {
		length, hasExplicitLen = parseContextLength(v, defaultContext)
	} else {
		length = defaultContext
	}
	if hasExplicitLen {
		if _, err := p.kv.HSet(ctx, featKey, "length", strconv.Itoa(length)); err != nil {
			slog.WarnContext(ctx, "save context length failed", "qq", inv.QQ, "err", err)
		}
	} else {
		featLen, _, err := p.kv.HGet(ctx, featKey, "length")
		if err != nil {
			return nil, err
		}
		length, _ = parseContextLength(featLen, defaultContext)
	}

	if length <= 0 {
		return out, nil
	}

	rawItems, err := p.kv.LRange(ctx, store.ContextKey(inv.QQ, inv.Group), -int64(length), -1)
	if err != nil {
		return nil, err
	}
	for _, item := range rawItems {
		var turn []model.Message
		if err := json.Unmarshal([]byte(item), &turn); err != nil {
			slog.WarnContext(ctx, "skip corrupt context entry", "qq", inv.QQ, "group", inv.Group, "err", err)
			continue
		}
		out = append(out, turn...)
	}
	return out, nil
}

func (p *Pipeline) loadInstructions(
	ctx context.Context,
	tags *dsl.TagSet,
	extraTags []string,
	consumedTags []string,
) (instructions []string, err error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.load_instructions")
	defer func() {
		span.SetAttributes(attribute.Int("rachibot.instructions_count", len(instructions)))
		telemetry.EndSpan(span, err)
	}()

	activeTags, keys := planInstructionTags(tags, extraTags, consumedTags)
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
			return nil, model.ErrMissing(fmt.Sprintf("未找到提示词标签 #%s，可用 /xset #%s <提示词内容> 设置", tag, tag))
		}
		instructions = append(instructions, vals[i])
	}
	return instructions, nil
}

func textResp(s string) model.Response {
	return model.TextResponse{Text: s}
}
