// Package pipeline orchestrates the request lifecycle from parsing to response delivery.
package pipeline

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"maps"
	"net/url"
	"strconv"
	"strings"
	"sync/atomic"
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

var roleEmoji = map[string]string{
	"system":    "⚙️",
	"user":      "🤔",
	"assistant": "🤖",
	"tool":      "🔧",
}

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
	BaseContext context.Context
	Deps        *command.Deps
	KV          store.KVStore
	MainS3      ObjectStore
	Memos       MemoStore
	Gemini      provider.Provider
	OpenRouter  provider.Provider
	Decider     provider.Decider
	OpenCode    provider.Provider
	Tracer      trace.Tracer
	RaceTimeout time.Duration
	BGTimeout   time.Duration
	MaxBGJobs   int
}

// Pipeline orchestrates the Pipes-and-Filters lifecycle of an incoming command/prompt request.
type Pipeline struct {
	deps        *command.Deps
	kv          store.KVStore
	mainS3      ObjectStore
	memos       MemoStore
	gemini      provider.Provider
	openRouter  provider.Provider
	decider     provider.Decider
	openCode    provider.Provider
	tracer      trace.Tracer
	raceTimeout time.Duration
	pool        *bg.Pool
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
	}
}

// Wait blocks until all detached background generation tasks have finished.
func (p *Pipeline) Wait() {
	p.pool.Wait()
}

// respondInput is an immutable snapshot passed across the goroutine boundary.
type respondInput struct {
	QQ       string
	Group    string
	RawMsg   string
	RawRef   string
	WantMemo bool
	Image    *provider.ImageOptions
}

type memoFuture struct {
	done chan struct{}
	name string
}

func (m *memoFuture) wait(ctx context.Context) string {
	if m == nil {
		return ""
	}
	select {
	case <-m.done:
		return m.name
	case <-ctx.Done():
		return ""
	}
}

// Handle processes req through:
// Parse -> #tag->/#tag -> ShortCircuit -> Context/Clear -> Enrichers -> ResolveChain -> Context/Instructions -> Provider -> PostProcess.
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
		return model.Response{}, "error", "", err
	}
	span.SetAttributes(
		attribute.String("rachibot.route", inv.Name),
		attribute.Int("rachibot.tags_count", len(inv.Tags.Keys())),
		attribute.Bool("rachibot.has_image", strings.TrimSpace(inv.Image) != ""),
		attribute.Bool("rachibot.has_ref", inv.Ref != ""),
		attribute.Bool("rachibot.context_enabled", inv.Context),
		attribute.Bool("rachibot.escaped", inv.Escaped),
	)

	if err := p.applyTagRoute(ctx, &inv); err != nil {
		return model.Response{}, "error", "", err
	}

	if resp, handled, err := command.RunShortCircuit(ctx, p.deps, &inv); err != nil || handled {
		return resp, "short_circuit", "", err
	}

	if !inv.Escaped {
		switch inv.Msg {
		case "clear":
			n, err := p.kv.Del(ctx, store.ContextKey(inv.QQ, inv.Group))
			if err != nil {
				return model.Response{}, "error", "", err
			}
			return textResp(strconv.FormatInt(n, 10)), "builtin", "", nil
		case "context":
			inv.Context = true
			convContext, err := p.loadContext(ctx, &inv)
			if err != nil {
				return model.Response{}, "error", "", err
			}
			if inv.Tags.Has("raw") {
				return model.Response{JSON: convContext}, "builtin", "", nil
			}
			return textResp(formatContextSummary(convContext)), "builtin", "", nil
		}
	}

	enrichedParts, shortResp, err := command.RunEnrichers(ctx, p.deps, &inv)
	if err != nil {
		return model.Response{}, "error", "", err
	}
	if shortResp != nil {
		return *shortResp, "enricher_short", "", nil
	}

	name, err := p.resolveChain(ctx, &inv)
	if err != nil {
		return model.Response{}, "error", "", err
	}
	spec := provider.ParseModelSpec(name)
	imageOpts := extractImageOptions(spec, &inv)

	if !inv.Escaped && (inv.Tags.HasBare("name") || inv.Msg == "name") {
		return textResp(name), "builtin", spec.Prefix, nil
	}
	if !inv.Escaped && (inv.Tags.HasBare("chain") || inv.Msg == "chain") {
		return textResp(formatChain(inv.Chain)), "builtin", spec.Prefix, nil
	}

	convContext, err := p.loadContext(ctx, &inv)
	if err != nil {
		return model.Response{}, "error", spec.Prefix, err
	}

	instructions, err := p.loadInstructions(ctx, &inv)
	if err != nil {
		return model.Response{}, "error", spec.Prefix, err
	}

	// Build user message parts: enriched + image + ref + msg
	userParts := make([]model.Part, 0, len(enrichedParts)+3)
	userParts = append(userParts, enrichedParts...)
	if img := strings.TrimSpace(inv.Image); isSupportedImageURL(img) {
		userParts = append(userParts, model.Part{
			Type:      "file",
			MediaType: "image",
			URL:       img,
		})
	}
	ref := inv.Ref
	if ref != "" {
		if prefix, ok, err := p.kv.Get(ctx, store.Key("$prefix")); err == nil && ok && prefix != "" && strings.HasPrefix(ref, prefix) {
			ref = strings.TrimSpace(strings.TrimPrefix(ref, prefix))
		}
		userParts = append(userParts, model.Part{
			Type: "text",
			Text: fmt.Sprintf("<quote>\n%s\n</quote>", ref),
		})
	}
	if inv.Msg != "" {
		userParts = append(userParts, model.Part{
			Type: "text",
			Text: inv.Msg,
		})
	}

	var messages []model.Message
	if len(userParts) > 0 {
		messages = append(messages, model.Message{
			Role:  "user",
			Parts: userParts,
		})
	}
	if len(messages) == 0 {
		return textResp(formatChain(inv.Chain)), "builtin", spec.Prefix, nil
	}

	allMessages := append(append([]model.Message(nil), convContext...), messages...)
	input := respondInput{
		QQ:       inv.QQ,
		Group:    inv.Group,
		RawMsg:   inv.Msg,
		RawRef:   ref,
		WantMemo: inv.Tags.Has("memo"),
		Image:    imageOpts,
	}

	var memoFut *memoFuture
	if p.memos != nil && p.memos.Configured() {
		memoFut = &memoFuture{done: make(chan struct{})}
	}

	type outcome struct {
		resp model.Response
		err  error
	}
	ch := make(chan outcome, 1)
	var detached atomic.Bool

	attrs := []attribute.KeyValue{
		attribute.String("rachibot.provider", spec.Prefix),
		attribute.String("rachibot.model", spec.Model),
	}
	err = p.pool.SpawnWithPanic(
		ctx,
		p.tracer,
		"pipeline.respond",
		attrs,
		func(bgCtx context.Context) {
			if memoFut != nil {
				go func() {
					defer close(memoFut.done)
					if created, createErr := p.memos.Create(bgCtx, "少女祈祷中..."); createErr == nil {
						memoFut.name = created
						bgSpan := trace.SpanFromContext(bgCtx)
						bgSpan.SetAttributes(attribute.String("rachibot.memo", created))
						bgSpan.AddEvent("memo.created", trace.WithAttributes(attribute.String("rachibot.memo", created)))
					} else {
						slog.WarnContext(bgCtx, "create placeholder memo failed", "err", createErr)
					}
				}()
				defer func() { <-memoFut.done }()
			}

			resp, genErr := p.respond(bgCtx, spec, instructions, allMessages, messages, input, memoFut)
			if genErr != nil && detached.Load() {
				slog.ErrorContext(bgCtx, "detached respond failed", "memo", memoFut.wait(bgCtx), "err", genErr)
			}
			telemetry.EndSpan(trace.SpanFromContext(bgCtx), genErr)
			ch <- outcome{resp: resp, err: genErr}
		},
		func(bgCtx context.Context, r any) {
			panicErr := fmt.Errorf("pipeline panic: %v", r)
			telemetry.EndSpan(trace.SpanFromContext(bgCtx), panicErr)
			if detached.Load() {
				slog.ErrorContext(bgCtx, "detached respond panic", "panic", r)
			}
			ch <- outcome{err: panicErr}
		},
	)
	if err != nil {
		return model.Response{}, "error", spec.Prefix, err
	}

	timer := time.NewTimer(p.raceTimeout)
	defer timer.Stop()

	handleSpan := trace.SpanFromContext(ctx)
	select {
	case out := <-ch:
		handleSpan.SetAttributes(attribute.Bool("rachibot.detached", false))
		return out.resp, "ai", spec.Prefix, out.err
	case <-timer.C:
		detached.Store(true)
		handleSpan.SetAttributes(attribute.Bool("rachibot.detached", true))
		handleSpan.AddEvent("race.timeout_detached")
		if p.memos != nil {
			memoName := memoFut.wait(ctx)
			return textResp(p.memos.MemoURL(memoName)), "ai_detached", spec.Prefix, nil
		}
		return textResp(""), "ai_detached", spec.Prefix, nil
	case <-ctx.Done():
		detached.Store(true)
		handleSpan.SetAttributes(attribute.Bool("rachibot.detached", true))
		return model.Response{}, "error", spec.Prefix, ctx.Err()
	}
}

func (p *Pipeline) applyTagRoute(ctx context.Context, inv *dsl.Invocation) error {
	if inv.Chain[0] != "" {
		return nil
	}
	var candidateTags, keys []string
	for _, tag := range inv.Tags.BareKeys() {
		if tag == "" {
			continue
		}
		candidateTags = append(candidateTags, tag)
		keys = append(keys, store.AliasKey("#"+tag))
	}
	if len(keys) == 0 {
		return nil
	}
	_, found, err := p.kv.MGet(ctx, keys...)
	if err != nil {
		return err
	}
	for i, ok := range found {
		if ok {
			inv.Chain[0] = "#" + candidateTags[i]
			trace.SpanFromContext(ctx).SetAttributes(attribute.String("rachibot.tag_route", inv.Chain[0]))
			break
		}
	}
	return nil
}

func (p *Pipeline) resolveChain(ctx context.Context, inv *dsl.Invocation) (name string, err error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.resolve_chain")
	defer func() {
		span.SetAttributes(
			attribute.Int("rachibot.chain_depth", len(inv.Chain)),
			attribute.String("rachibot.resolved_model", name),
		)
		telemetry.EndSpan(span, err)
	}()

	if len(inv.Chain) == 0 {
		return "", model.ErrBadInput("no model specified")
	}
	name = inv.Chain[len(inv.Chain)-1]
	for !strings.Contains(name, "/") {
		if len(inv.Chain) > 42 {
			return "", model.ErrBadInput("too deep key chain")
		}
		val, ok, err := p.kv.Get(ctx, store.AliasKey(name))
		if err != nil {
			return "", err
		}
		if !ok {
			return "", model.ErrMissing(fmt.Sprintf("key chain %s not found", formatChain(inv.Chain)))
		}
		name = strings.TrimPrefix(strings.TrimSpace(val), "/")
		inv.Chain = append(inv.Chain, name)
	}
	return name, nil
}

func (p *Pipeline) respond(
	ctx context.Context,
	spec provider.ModelSpec,
	instructions []string,
	allMessages []model.Message,
	turnMessages []model.Message,
	input respondInput,
	memoFut *memoFuture,
) (model.Response, error) {
	res, err := p.generate(ctx, spec, instructions, allMessages, input)
	if err != nil {
		if memoName := memoFut.wait(ctx); memoName != "" {
			p.patchMemoBestEffort(ctx, memoName, "❌ "+model.UserErrorMessage(err))
		}
		return model.Response{}, err
	}

	memoName := memoFut.wait(ctx)
	return p.postProcess(ctx, res, turnMessages, input, memoName)
}

func (p *Pipeline) patchMemoBestEffort(ctx context.Context, memoName, content string) bool {
	if p.memos == nil || !p.memos.Configured() || memoName == "" {
		return false
	}
	if err := retryWithBackoff(ctx, 3, 200*time.Millisecond, func() error {
		return p.memos.PatchContent(ctx, memoName, content)
	}); err != nil {
		slog.ErrorContext(ctx, "patch memo failed", "memo", memoName, "err", err)
		return false
	}
	return true
}

func (p *Pipeline) postProcess(
	ctx context.Context,
	res provider.GenerateResult,
	turnMessages []model.Message,
	input respondInput,
	memoName string,
) (out model.Response, err error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.post_process")
	var imagesUploaded int
	var memoPatched bool
	defer func() {
		span.SetAttributes(
			attribute.Int("rachibot.images_uploaded", imagesUploaded),
			attribute.Bool("rachibot.memo_patched", memoPatched),
		)
		telemetry.EndSpan(span, err)
	}()

	usagePayload := map[string]any{"modelId": res.ModelID}
	maps.Copy(usagePayload, res.Usage)
	if usageJSON, err := json.Marshal(usagePayload); err == nil {
		if err := p.kv.Set(ctx, store.UsageKey(input.QQ, input.Group), string(usageJSON)); err != nil {
			slog.WarnContext(ctx, "save usage failed", "qq", input.QQ, "group", input.Group, "err", err)
		}
	}

	turnToSave := sanitizeHistoryMessages(append(append([]model.Message(nil), turnMessages...), res.Messages...))
	if ctxJSON, err := json.Marshal(turnToSave); err == nil {
		ctxKey := store.ContextKey(input.QQ, input.Group)
		if err := p.kv.AppendCappedList(ctx, ctxKey, 42, time.Hour, string(ctxJSON)); err != nil {
			slog.WarnContext(ctx, "save context pipeline failed", "qq", input.QQ, "group", input.Group, "err", err)
		}
	}

	if len(res.Images) > 0 && p.mainS3 != nil {
		urls := make([]string, 0, len(res.Images))
		for _, img := range res.Images {
			ext := imageExt(img.MediaType)
			id, err := model.UUIDv7()
			if err != nil {
				return model.Response{}, err
			}
			key := id + "." + ext
			if err := p.mainS3.Put(ctx, key, img.Data, img.MediaType); err != nil {
				return model.Response{}, err
			}
			presigned, err := p.mainS3.PresignGet(ctx, key, time.Hour)
			if err != nil {
				return model.Response{}, err
			}
			urls = append(urls, presigned)
		}
		joined := strings.Join(urls, "\n")
		imagesUploaded = len(urls)
		memoBody := joined
		if res.Text != "" {
			memoBody = joined + "\n\n" + res.Text
		}
		memoPatched = p.patchMemoBestEffort(ctx, memoName, memoBody)
		return model.Response{
			Body:   joined,
			Images: len(urls),
		}, nil
	}

	memoPatched = p.patchMemoBestEffort(ctx, memoName, res.Text)

	if input.WantMemo && p.memos != nil {
		memoURL := p.memos.MemoURL(memoName)
		if memoURL != "" {
			return textResp("📝 " + memoURL + "\n\n" + res.Text), nil
		}
	}

	return textResp(res.Text), nil
}

func (p *Pipeline) generate(
	ctx context.Context,
	spec provider.ModelSpec,
	instructions []string,
	allMessages []model.Message,
	input respondInput,
) (provider.GenerateResult, error) {
	req := provider.GenerateRequest{
		Model:        spec.Model,
		Provider:     spec.Provider,
		Variant:      spec.Variant,
		AgentMode:    spec.Prefix == "agent",
		User:         input.QQ,
		Instructions: instructions,
		Messages:     allMessages,
		Image:        input.Image,
		RawMsg:       input.RawMsg,
		RawRef:       input.RawRef,
	}

	switch spec.Prefix {
	case "gemini":
		if p.gemini == nil {
			return provider.GenerateResult{}, model.ErrServiceUnavailable("gemini provider is not configured")
		}
		return p.gemini.Generate(ctx, req)

	case "opencode":
		if p.openCode == nil {
			return provider.GenerateResult{}, model.ErrServiceUnavailable("opencode provider is not configured")
		}
		return p.openCode.Generate(ctx, req)

	case "jev":
		if p.decider == nil {
			return provider.GenerateResult{}, model.ErrServiceUnavailable("jev decider is not configured")
		}
		if len(instructions) == 0 {
			return provider.GenerateResult{}, model.ErrBadInput("no instructions")
		}
		state := input.RawMsg
		if input.RawRef != "" {
			state = input.RawRef
		}
		return p.decider.Decide(ctx, spec.Model, state, instructions[0], input.QQ)

	default: // "agent" | "openrouter"
		if p.openRouter == nil {
			return provider.GenerateResult{}, model.ErrServiceUnavailable("openrouter provider is not configured")
		}
		return p.openRouter.Generate(ctx, req)
	}
}

func (p *Pipeline) loadContext(ctx context.Context, inv *dsl.Invocation) (out []model.Message, err error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.load_context")
	defer func() {
		span.SetAttributes(attribute.Int("rachibot.context_messages", len(out)))
		telemetry.EndSpan(span, err)
	}()

	out = []model.Message{}
	hasExplicitTag := inv.Context || inv.Tags.Has("context")
	featKey := store.FeatureKey(inv.QQ)
	if !hasExplicitTag {
		featCtx, _, err := p.kv.HGet(ctx, featKey, "context")
		if err != nil {
			return nil, err
		}
		if featCtx != "true" {
			return out, nil
		}
	}

	var explicitLen string
	if inv.ContextLength != nil {
		explicitLen = strconv.Itoa(*inv.ContextLength)
	} else if v, ok := inv.Tags.First("context"); ok {
		explicitLen = v
	}
	inv.Tags.Delete("context")

	length := 7
	if explicitLen != "" {
		if parsed, err := strconv.Atoi(explicitLen); err == nil && parsed >= 0 && parsed <= 42 {
			length = parsed
		}
		if _, err := p.kv.HSet(ctx, featKey, "length", strconv.Itoa(length)); err != nil {
			slog.WarnContext(ctx, "save context length failed", "qq", inv.QQ, "err", err)
		}
	} else {
		featLen, _, err := p.kv.HGet(ctx, featKey, "length")
		if err != nil {
			return nil, err
		}
		if featLen != "" {
			if parsed, err := strconv.Atoi(featLen); err == nil && parsed >= 0 && parsed <= 42 {
				length = parsed
			}
		}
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
			continue
		}
		out = append(out, turn...)
	}
	return out, nil
}

func (p *Pipeline) loadInstructions(ctx context.Context, inv *dsl.Invocation) (instructions []string, err error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.load_instructions")
	defer func() {
		span.SetAttributes(attribute.Int("rachibot.instructions_count", len(instructions)))
		telemetry.EndSpan(span, err)
	}()

	var activeTags, keys []string
	for _, tag := range inv.Tags.BareKeys() {
		if tag == "" || tag == "memo" {
			continue
		}
		activeTags = append(activeTags, tag)
		keys = append(keys, store.TagKey(tag))
	}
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
			return nil, model.ErrMissing(fmt.Sprintf("key #%s not found", tag))
		}
		instructions = append(instructions, vals[i])
	}
	return instructions, nil
}

func formatChain(chain []string) string {
	parts := make([]string, len(chain))
	for i, c := range chain {
		parts[i] = "/" + c
	}
	return strings.Join(parts, " -> ")
}

func formatContextSummary(msgs []model.Message) string {
	var lines []string
	for _, m := range msgs {
		emoji := roleEmoji[m.Role]
		for _, part := range m.Parts {
			if part.Type != "text" {
				continue
			}
			txt := model.TruncateRunes(strings.TrimSpace(part.Text), 137)
			firstLine, _, _ := strings.Cut(txt, "\n")
			lines = append(lines, emoji+" "+strings.TrimSpace(firstLine))
		}
	}
	return strings.Join(lines, "\n")
}

func textResp(s string) model.Response {
	return model.Response{Body: s}
}

func extractImageOptions(spec provider.ModelSpec, inv *dsl.Invocation) *provider.ImageOptions {
	if spec.Prefix != "gemini" || !provider.IsGeminiImageModel(spec.Model) {
		return nil
	}
	var opts provider.ImageOptions
	targets := []struct {
		keys []string
		dst  *string
	}{
		{keys: []string{"ratio", "aspect"}, dst: &opts.AspectRatio},
		{keys: []string{"size"}, dst: &opts.ImageSize},
		{keys: []string{"bg", "background"}, dst: &opts.Background},
		{keys: []string{"task"}, dst: &opts.Task},
	}
	hasAny := false
	if inv.Tags.HasBare("search") {
		opts.Search = true
		inv.Tags.Delete("search")
		hasAny = true
	}
	for _, t := range targets {
		for _, k := range t.keys {
			raw, ok := inv.Tags.First(k)
			if !ok {
				continue
			}
			v := strings.TrimSpace(raw)
			if v == "" {
				continue
			}
			if *t.dst == "" {
				*t.dst = v
			}
			inv.Tags.Delete(k)
			hasAny = true
		}
	}
	if !hasAny {
		return nil
	}
	return &opts
}

func imageExt(mediaType string) string {
	switch strings.ToLower(strings.TrimSpace(mediaType)) {
	case "image/png":
		return "png"
	case "image/jpeg":
		return "jpg"
	case "image/webp":
		return "webp"
	case "image/gif":
		return "gif"
	case "image/svg+xml":
		return "svg"
	default:
		if parts := strings.Split(mediaType, "/"); len(parts) > 1 && parts[len(parts)-1] != "" {
			ext, _, _ := strings.Cut(parts[len(parts)-1], "+")
			if ext != "" {
				return ext
			}
		}
		return "png"
	}
}

func isSupportedImageURL(raw string) bool {
	if raw == "" {
		return false
	}
	if len(raw) >= 5 && strings.EqualFold(raw[:5], "data:") {
		return strings.Contains(raw, ",")
	}
	u, err := url.Parse(raw)
	return err == nil && (u.Scheme == "http" || u.Scheme == "https") && u.Host != ""
}

const maxHistoryDataURLLen = 64 << 10 // 64 KiB

func sanitizeHistoryMessages(msgs []model.Message) []model.Message {
	sanitized := make([]model.Message, len(msgs))
	for i, m := range msgs {
		parts := make([]model.Part, len(m.Parts))
		for j, pt := range m.Parts {
			if pt.Type == "file" && len(pt.URL) > maxHistoryDataURLLen &&
				len(pt.URL) >= 5 && strings.EqualFold(pt.URL[:5], "data:") {
				parts[j] = model.Part{Type: "text", Text: "[image omitted from history]"}
			} else {
				parts[j] = pt
			}
		}
		sanitized[i] = model.Message{Role: m.Role, Parts: parts}
	}
	return sanitized
}

func retryWithBackoff(ctx context.Context, attempts int, baseDelay time.Duration, fn func() error) error {
	var err error
	delay := baseDelay
	for i := range attempts {
		if err = fn(); err == nil {
			return nil
		}
		if i == attempts-1 || ctx.Err() != nil {
			return err
		}
		t := time.NewTimer(delay)
		select {
		case <-ctx.Done():
			t.Stop()
			return err
		case <-t.C:
		}
		delay *= 2
	}
	return err
}
