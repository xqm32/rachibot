// Package pipeline orchestrates the request lifecycle from parsing to response delivery.
package pipeline

import (
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"net/url"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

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

// KVStore defines the minimal KV operations required by Pipeline.
type KVStore interface {
	Exists(ctx context.Context, key string) (bool, error)
	Get(ctx context.Context, key string) (string, bool, error)
	Set(ctx context.Context, key, value string) error
	Expire(ctx context.Context, key string, ttl time.Duration) error
	Del(ctx context.Context, key string) (int64, error)
	RPush(ctx context.Context, key string, values ...string) error
	LRange(ctx context.Context, key string, start, stop int64) ([]string, error)
	LTrim(ctx context.Context, key string, start, stop int64) error
	HGet(ctx context.Context, key, field string) (string, bool, error)
	HSet(ctx context.Context, key, field, value string) (int64, error)
}

// ObjectStore defines the object storage operations required for generated images.
type ObjectStore interface {
	Put(ctx context.Context, key string, data []byte, contentType string) error
	PresignGet(ctx context.Context, key string, expiry time.Duration) (string, error)
}

// MemoStore defines the Memos operations required for 90s fallback tracking.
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
	KV          KVStore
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
	baseCtx     context.Context
	deps        *command.Deps
	kv          KVStore
	mainS3      ObjectStore
	memos       MemoStore
	gemini      provider.Provider
	openRouter  provider.Provider
	decider     provider.Decider
	openCode    provider.Provider
	tracer      trace.Tracer
	raceTimeout time.Duration
	bgTimeout   time.Duration
	bgSem       chan struct{}
	wg          sync.WaitGroup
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
	bg := opts.BGTimeout
	if bg <= 0 {
		bg = defaultBGTimeout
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
		bgTimeout:   bg,
		bgSem:       make(chan struct{}, maxBG),
	}
}

// Wait blocks until all detached background generation tasks have finished.
func (p *Pipeline) Wait() {
	p.wg.Wait()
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

// Handle processes req through:
// Parse -> #tag->/#tag -> ShortCircuit -> Enrichers -> ResolveChain -> Context/Instructions -> Provider -> PostProcess.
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

	return p.handle(ctx, req)
}

func (p *Pipeline) handle(ctx context.Context, req model.Request) (model.Response, error) {
	inv, err := dsl.Parse(req)
	if err != nil {
		return model.Response{}, err
	}

	// #<tags> -> /#<tags>
	if inv.Chain[0] == "" {
		for _, tag := range inv.Tags.Values() {
			key := "#" + tag
			exists, err := p.kv.Exists(ctx, store.AliasKey(key))
			if err != nil {
				return model.Response{}, err
			}
			if exists {
				inv.Chain[0] = key
				break
			}
		}
	}

	if resp, handled, err := command.RunShortCircuit(ctx, p.deps, &inv); err != nil || handled {
		return resp, err
	}

	enrichedParts, shortResp, err := command.RunEnrichers(ctx, p.deps, &inv)
	if err != nil {
		return model.Response{}, err
	}
	if shortResp != nil {
		return *shortResp, nil
	}

	name, err := p.resolveChain(ctx, &inv)
	if err != nil {
		return model.Response{}, err
	}
	spec := provider.ParseModelSpec(name)
	imageOpts := extractImageOptions(spec, &inv)

	if inv.Tags.Has("name") || inv.Msg == "name" {
		return textResp(name), nil
	}
	if inv.Tags.Has("chain") || inv.Msg == "chain" {
		return textResp(formatChain(inv.Chain)), nil
	}

	convContext, err := p.loadContext(ctx, &inv)
	if err != nil {
		return model.Response{}, err
	}
	if inv.Msg == "context" {
		if inv.Tags.Has("raw") {
			return model.Response{JSON: convContext, ContentType: "application/json; charset=utf-8"}, nil
		}
		return textResp(formatContextSummary(convContext)), nil
	}
	if inv.Msg == "clear" {
		n, err := p.kv.Del(ctx, store.ContextKey(inv.QQ, inv.Group))
		if err != nil {
			return model.Response{}, err
		}
		return textResp(strconv.FormatInt(n, 10)), nil
	}

	instructions, err := p.loadInstructions(ctx, &inv)
	if err != nil {
		return model.Response{}, err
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
		return textResp(formatChain(inv.Chain)), nil
	}

	select {
	case p.bgSem <- struct{}{}:
	case <-ctx.Done():
		return model.Response{}, ctx.Err()
	}

	var memoName string
	if p.memos != nil && p.memos.Configured() {
		if created, err := p.memos.Create(ctx, "少女祈祷中..."); err == nil {
			memoName = created
		}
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

	type outcome struct {
		resp model.Response
		err  error
	}
	ch := make(chan outcome, 1)
	var detached atomic.Bool

	bgCtx, cancel := context.WithTimeout(p.baseCtx, p.bgTimeout)
	p.wg.Add(1)
	go func() {
		defer func() { <-p.bgSem }()
		defer p.wg.Done()
		defer cancel()
		bgCtx, bgSpan := p.tracer.Start(bgCtx, "pipeline.respond",
			trace.WithLinks(trace.LinkFromContext(ctx)),
			trace.WithAttributes(
				attribute.String("rachibot.provider", spec.Prefix),
				attribute.String("rachibot.model", spec.Model),
				attribute.String("rachibot.memo", memoName),
			),
		)
		defer bgSpan.End()
		defer func() {
			if r := recover(); r != nil {
				err := fmt.Errorf("pipeline panic: %v", r)
				telemetry.EndSpan(bgSpan, err)
				if detached.Load() {
					slog.ErrorContext(bgCtx, "detached respond panic", "memo", memoName, "panic", r)
				}
				ch <- outcome{err: err}
			}
		}()

		resp, err := p.respond(bgCtx, spec, instructions, allMessages, messages, input, memoName)
		if err != nil && detached.Load() {
			slog.ErrorContext(bgCtx, "detached respond failed", "memo", memoName, "err", err)
		}
		telemetry.EndSpan(bgSpan, err)
		ch <- outcome{resp: resp, err: err}
	}()

	timer := time.NewTimer(p.raceTimeout)
	defer timer.Stop()

	handleSpan := trace.SpanFromContext(ctx)
	select {
	case out := <-ch:
		handleSpan.SetAttributes(attribute.Bool("rachibot.detached", false))
		return out.resp, out.err
	case <-timer.C:
		detached.Store(true)
		handleSpan.SetAttributes(attribute.Bool("rachibot.detached", true))
		if p.memos != nil {
			return textResp(p.memos.MemoURL(memoName)), nil
		}
		return textResp(""), nil
	case <-ctx.Done():
		detached.Store(true)
		handleSpan.SetAttributes(attribute.Bool("rachibot.detached", true))
		return model.Response{}, ctx.Err()
	}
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
		name = val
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
	memoName string,
) (model.Response, error) {
	res, err := p.generate(ctx, spec, instructions, allMessages, input)
	if err != nil {
		return model.Response{}, err
	}

	return p.postProcess(ctx, res, turnMessages, input, memoName)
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
	for k, v := range res.Usage {
		usagePayload[k] = v
	}
	if usageJSON, err := json.Marshal(usagePayload); err == nil {
		if err := p.kv.Set(ctx, store.UsageKey(input.QQ, input.Group), string(usageJSON)); err != nil {
			slog.WarnContext(ctx, "save usage failed", "qq", input.QQ, "group", input.Group, "err", err)
		}
	}

	turnToSave := sanitizeHistoryMessages(append(append([]model.Message(nil), turnMessages...), res.Messages...))
	if ctxJSON, err := json.Marshal(turnToSave); err == nil {
		ctxKey := store.ContextKey(input.QQ, input.Group)
		if appender, ok := p.kv.(interface {
			AppendCappedList(context.Context, string, int64, time.Duration, ...string) error
		}); ok {
			if err := appender.AppendCappedList(ctx, ctxKey, 42, time.Hour, string(ctxJSON)); err != nil {
				slog.WarnContext(ctx, "save context pipeline failed", "qq", input.QQ, "group", input.Group, "err", err)
			}
		} else {
			if err := p.kv.RPush(ctx, ctxKey, string(ctxJSON)); err != nil {
				slog.WarnContext(ctx, "save context rpush failed", "qq", input.QQ, "group", input.Group, "err", err)
			} else {
				if err := p.kv.LTrim(ctx, ctxKey, -42, -1); err != nil {
					slog.WarnContext(ctx, "save context ltrim failed", "qq", input.QQ, "group", input.Group, "err", err)
				}
				if err := p.kv.Expire(ctx, ctxKey, time.Hour); err != nil {
					slog.WarnContext(ctx, "save context expire failed", "qq", input.QQ, "group", input.Group, "err", err)
				}
			}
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
		if p.memos != nil && p.memos.Configured() && memoName != "" {
			memoBody := joined
			if res.Text != "" {
				memoBody = joined + "\n\n" + res.Text
			}
			if err := retryWithBackoff(ctx, 3, 200*time.Millisecond, func() error {
				return p.memos.PatchContent(ctx, memoName, memoBody)
			}); err != nil {
				slog.ErrorContext(ctx, "patch memo failed", "memo", memoName, "err", err)
			} else {
				memoPatched = true
			}
		}
		return model.Response{
			Body:        joined,
			ContentType: "text/plain; charset=utf-8",
			Images:      len(urls),
		}, nil
	}

	if p.memos != nil && p.memos.Configured() && memoName != "" {
		if err := retryWithBackoff(ctx, 3, 200*time.Millisecond, func() error {
			return p.memos.PatchContent(ctx, memoName, res.Text)
		}); err != nil {
			slog.ErrorContext(ctx, "patch memo failed", "memo", memoName, "err", err)
		} else {
			memoPatched = true
		}
	}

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
	featKey := store.FeatureKey(inv.QQ)
	featCtx, _, err := p.kv.HGet(ctx, featKey, "context")
	if err != nil {
		return nil, err
	}
	if featCtx != "true" && !inv.Tags.Has("context") {
		return out, nil
	}

	featLen, _, err := p.kv.HGet(ctx, featKey, "length")
	if err != nil {
		return nil, err
	}
	var lenStr string
	if vals := inv.Labels["context"]; len(vals) > 0 {
		lenStr = vals[0]
	} else {
		lenStr = featLen
	}
	inv.Tags.Delete("context")

	length := 7
	if lenStr != "" {
		if parsed, err := strconv.Atoi(lenStr); err == nil && parsed >= 0 && parsed <= 42 {
			length = parsed
		}
		if _, err := p.kv.HSet(ctx, featKey, "length", strconv.Itoa(length)); err != nil {
			slog.WarnContext(ctx, "save context length failed", "qq", inv.QQ, "err", err)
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
	for _, tag := range inv.Tags.Values() {
		if tag == "" || tag == "memo" {
			continue
		}
		activeTags = append(activeTags, tag)
		keys = append(keys, store.TagKey(tag))
	}
	if len(keys) == 0 {
		return nil, nil
	}

	instructions = make([]string, 0, len(keys))
	if mg, ok := p.kv.(interface {
		MGet(context.Context, ...string) ([]string, []bool, error)
	}); ok {
		vals, found, err := mg.MGet(ctx, keys...)
		if err != nil {
			return nil, err
		}
		for i, tag := range activeTags {
			if !found[i] {
				return nil, model.ErrMissing(fmt.Sprintf("key #%s not found", tag))
			}
			instructions = append(instructions, vals[i])
		}
	} else {
		for i, key := range keys {
			val, ok, err := p.kv.Get(ctx, key)
			if err != nil {
				return nil, err
			}
			if !ok {
				return nil, model.ErrMissing(fmt.Sprintf("key #%s not found", activeTags[i]))
			}
			instructions = append(instructions, val)
		}
	}
	// Match JS unshift ordering without O(n^2) slice prepends.
	slices.Reverse(instructions)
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
	return model.Response{Body: s, ContentType: "text/plain; charset=utf-8"}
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
	if inv.Tags.Has("search") {
		opts.Search = true
		inv.Tags.Delete("search")
		hasAny = true
	}
	for _, t := range targets {
		for _, k := range t.keys {
			vals := inv.Labels[k]
			if len(vals) == 0 {
				continue
			}
			v := strings.TrimSpace(vals[0])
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
