package pipeline

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"net/http"
	"net/http/httptest"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/command"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/memos"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/provider"
	"github.com/xqm32/rachibot/internal/store"
	"go.opentelemetry.io/otel"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	"go.opentelemetry.io/otel/sdk/trace/tracetest"
)

type fakeKV struct {
	mu               sync.Mutex
	kv               map[string]string
	lists            map[string][]string
	hashes           map[string]map[string]string
	hGetAllCalls     atomic.Int64
	recordUsageCalls atomic.Int64
}

func newFakeKV() *fakeKV {
	return &fakeKV{
		kv:     make(map[string]string),
		lists:  make(map[string][]string),
		hashes: make(map[string]map[string]string),
	}
}

func (f *fakeKV) Get(_ context.Context, key store.ScalarKey) (string, bool, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	v, ok := f.kv[key.String()]
	return v, ok, nil
}

func (f *fakeKV) Set(_ context.Context, key store.ScalarKey, value string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.kv[key.String()] = value
	return nil
}

func (f *fakeKV) SetEX(_ context.Context, key store.ScalarKey, value string, _ time.Duration) error {
	return f.Set(context.Background(), key, value)
}

func (f *fakeKV) Expire(_ context.Context, _ store.RedisKey, _ time.Duration) error {
	return nil
}

func (f *fakeKV) TTL(_ context.Context, _ store.RedisKey) (time.Duration, error) {
	return -1, nil
}

func (f *fakeKV) Scan(_ context.Context, match string, _ int64) ([]string, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	prefix, hasStar := strings.CutSuffix(match, "*")
	var out []string
	for k := range f.kv {
		if !hasStar && k == match || hasStar && strings.HasPrefix(k, prefix) {
			out = append(out, k)
		}
	}
	for k := range f.lists {
		if !hasStar && k == match || hasStar && strings.HasPrefix(k, prefix) {
			out = append(out, k)
		}
	}
	for k := range f.hashes {
		if !hasStar && k == match || hasStar && strings.HasPrefix(k, prefix) {
			out = append(out, k)
		}
	}
	slices.Sort(out)
	return out, nil
}

func (f *fakeKV) UpdateScalar(
	_ context.Context,
	key store.ScalarKey,
	_ time.Duration,
	fn func(cur string, exists bool) (string, store.ScalarOp, error),
) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	raw := key.String()
	cur, ok := f.kv[raw]
	next, op, err := fn(cur, ok)
	if err != nil {
		return err
	}
	switch op {
	case store.OpKeep:
	case store.OpWrite:
		f.kv[raw] = next
	case store.OpDelete:
		delete(f.kv, raw)
	}
	return nil
}

func (f *fakeKV) Del(_ context.Context, key store.RedisKey) (int64, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	raw := key.String()
	var n int64
	if _, ok := f.kv[raw]; ok {
		delete(f.kv, raw)
		n++
	}
	if _, ok := f.lists[raw]; ok {
		delete(f.lists, raw)
		n++
	}
	if _, ok := f.hashes[raw]; ok {
		delete(f.hashes, raw)
		n++
	}
	return n, nil
}

func (f *fakeKV) LRange(_ context.Context, key store.ListKey, start, stop int64) ([]string, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	list := f.lists[key.String()]
	n := int64(len(list))
	if n == 0 {
		return nil, nil
	}
	if start < 0 {
		start = n + start
	}
	if stop < 0 {
		stop = n + stop
	}
	if start < 0 {
		start = 0
	}
	if stop >= n {
		stop = n - 1
	}
	if start > stop {
		return nil, nil
	}
	out := make([]string, stop-start+1)
	copy(out, list[start:stop+1])
	return out, nil
}

func (f *fakeKV) HGet(_ context.Context, key store.HashKey, field string) (string, bool, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	h, ok := f.hashes[key.String()]
	if !ok {
		return "", false, nil
	}
	v, ok := h[field]
	return v, ok, nil
}

func (f *fakeKV) HSet(_ context.Context, key store.HashKey, field, value string) (int64, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	raw := key.String()
	if f.hashes[raw] == nil {
		f.hashes[raw] = make(map[string]string)
	}
	var added int64
	if _, exists := f.hashes[raw][field]; !exists {
		added = 1
	}
	f.hashes[raw][field] = value
	return added, nil
}

func (f *fakeKV) HGetAll(_ context.Context, key store.HashKey) (map[string]string, error) {
	f.hGetAllCalls.Add(1)
	f.mu.Lock()
	defer f.mu.Unlock()
	out := make(map[string]string)
	maps.Copy(out, f.hashes[key.String()])
	return out, nil
}

func (f *fakeKV) HDel(_ context.Context, key store.HashKey, fields ...string) (int64, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	h := f.hashes[key.String()]
	var n int64
	for _, field := range fields {
		if _, ok := h[field]; ok {
			delete(h, field)
			n++
		}
	}
	return n, nil
}

func (f *fakeKV) HIncrBy(_ context.Context, key store.HashKey, field string, incr int64) (int64, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	raw := key.String()
	if f.hashes[raw] == nil {
		f.hashes[raw] = make(map[string]string)
	}
	cur, _ := strconv.ParseInt(f.hashes[raw][field], 10, 64)
	next := cur + incr
	f.hashes[raw][field] = strconv.FormatInt(next, 10)
	return next, nil
}

func (f *fakeKV) RecordUsage(_ context.Context, key store.HashKey, lastJSON string, inTok, outTok int64, _ time.Duration) error {
	f.recordUsageCalls.Add(1)
	f.mu.Lock()
	defer f.mu.Unlock()
	raw := key.String()
	if f.hashes[raw] == nil {
		f.hashes[raw] = make(map[string]string)
	}
	f.hashes[raw]["last"] = lastJSON
	inc := func(field string, delta int64) {
		cur, _ := strconv.ParseInt(f.hashes[raw][field], 10, 64)
		f.hashes[raw][field] = strconv.FormatInt(cur+delta, 10)
	}
	inc("total_calls", 1)
	if inTok > 0 {
		inc("total_in", inTok)
	}
	if outTok > 0 {
		inc("total_out", outTok)
	}
	return nil
}

func (f *fakeKV) MGet(_ context.Context, keys ...store.ScalarKey) ([]string, []bool, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	vals := make([]string, len(keys))
	found := make([]bool, len(keys))
	for i, k := range keys {
		vals[i], found[i] = f.kv[k.String()]
	}
	return vals, found, nil
}

func (f *fakeKV) AppendCappedList(_ context.Context, key store.ListKey, maxLen int64, _ time.Duration, values ...string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	raw := key.String()
	f.lists[raw] = append(f.lists[raw], values...)
	if maxLen > 0 && int64(len(f.lists[raw])) > maxLen {
		f.lists[raw] = f.lists[raw][int64(len(f.lists[raw]))-maxLen:]
	}
	return nil
}

func (f *fakeKV) ReplaceCappedList(_ context.Context, key store.ListKey, maxLen int64, _ time.Duration, values ...string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	raw := key.String()
	delete(f.lists, raw)
	if len(values) == 0 {
		return nil
	}
	f.lists[raw] = append([]string(nil), values...)
	if maxLen > 0 && int64(len(f.lists[raw])) > maxLen {
		f.lists[raw] = f.lists[raw][int64(len(f.lists[raw]))-maxLen:]
	}
	return nil
}

type fakeGemini struct {
	mu      sync.Mutex
	calls   atomic.Int32
	delay   time.Duration
	lastReq provider.GeminiRequest
	reply   string
	images  []model.ImageFile
	err     error
}

func (p *fakeGemini) Generate(ctx context.Context, req provider.GeminiRequest) (provider.GenerateResult, error) {
	p.calls.Add(1)
	p.mu.Lock()
	p.lastReq = req
	p.mu.Unlock()
	if p.err != nil {
		return provider.GenerateResult{}, p.err
	}
	if p.delay > 0 {
		select {
		case <-time.After(p.delay):
		case <-ctx.Done():
			return provider.GenerateResult{}, ctx.Err()
		}
	}
	var outMsgs []model.Message
	if p.reply != "" {
		outMsgs = []model.Message{{Role: model.RoleAssistant, Parts: []model.Part{model.TextPart{Text: p.reply}}}}
	}
	return provider.GenerateResult{
		Text:     p.reply,
		Images:   p.images,
		ModelID:  "gemini:" + req.Target.Model,
		Usage:    provider.Usage{TotalTokens: 42},
		Messages: outMsgs,
	}, nil
}

type fakeOpenRouter struct {
	delay   time.Duration
	lastReq provider.OpenRouterRequest
	reply   string
}

func (p *fakeOpenRouter) Generate(ctx context.Context, req provider.OpenRouterRequest) (provider.GenerateResult, error) {
	p.lastReq = req
	if p.delay > 0 {
		select {
		case <-time.After(p.delay):
		case <-ctx.Done():
			return provider.GenerateResult{}, ctx.Err()
		}
	}
	return provider.GenerateResult{
		Text:    p.reply,
		ModelID: "openrouter:" + req.Target.Model,
		Usage:   provider.Usage{TotalTokens: 42},
		Messages: []model.Message{
			{Role: model.RoleAssistant, Parts: []model.Part{model.TextPart{Text: p.reply}}},
		},
	}, nil
}

type fakeOpenCode struct {
	lastReq provider.OpenCodeRequest
	reply   string
}

func (p *fakeOpenCode) Generate(_ context.Context, req provider.OpenCodeRequest) (provider.GenerateResult, error) {
	p.lastReq = req
	return provider.GenerateResult{
		Text:    p.reply,
		ModelID: "opencode:" + req.Target.Model,
		Usage:   provider.Usage{TotalTokens: 42},
		Messages: []model.Message{
			{Role: model.RoleAssistant, Parts: []model.Part{model.TextPart{Text: p.reply}}},
		},
	}, nil
}

type fakeS3 struct {
	mu    sync.Mutex
	saved map[string]string
}

func (s *fakeS3) Exists(_ context.Context, key string) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	_, ok := s.saved[key]
	return ok, nil
}

func (s *fakeS3) Put(_ context.Context, key string, data []byte, contentType string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.saved == nil {
		s.saved = make(map[string]string)
	}
	s.saved[key] = contentType + ":" + string(data)
	return nil
}

func (s *fakeS3) PresignGet(_ context.Context, key string, _ time.Duration) (string, error) {
	return "https://s3.example.test/" + key, nil
}

type fakeDecider struct {
	lastModel string
	lastState string
	lastYAML  string
}

func (d *fakeDecider) Decide(_ context.Context, target provider.JevTarget, state, questionsYAML, _ string) (provider.GenerateResult, error) {
	d.lastModel = target.Model
	d.lastState = state
	d.lastYAML = questionsYAML
	return provider.GenerateResult{
		Text:    "ok: true\n",
		ModelID: target.Model,
		Usage:   provider.Usage{InputTokens: 1},
	}, nil
}

func TestPipelineCommandsAndRouting(t *testing.T) {
	kv := newFakeKV()
	gem := &fakeGemini{reply: "gem-reply"}
	or := &fakeOpenRouter{reply: "or-reply"}
	oc := &fakeOpenCode{reply: "oc-reply"}
	dec := &fakeDecider{}

	p := New(Options{
		Deps:       &command.Deps{KV: kv},
		KV:         kv,
		Gemini:     gem,
		OpenRouter: or,
		OpenCode:   oc,
		Decider:    dec,
	})
	ctx := context.Background()

	// ping
	r, err := p.Handle(ctx, model.Request{Msg: "ping"})
	if err != nil || model.ResponseText(r) != "pong" {
		t.Fatalf("ping = (%+v, %v)", r, err)
	}

	// #tag model route skips Stage 1 short-circuit (so `#code ping` asks the model instead of returning pong)
	_ = kv.Set(ctx, store.AliasKey("#code"), "gemini/gemini-2.5-flash")
	_ = kv.Set(ctx, store.TagKey("code"), "you are a coding assistant")
	r, err = p.Handle(ctx, model.Request{QQ: "u1", Group: "g-tag", Msg: "#code ping"})
	if err != nil || model.ResponseText(r) != "gem-reply" {
		t.Fatalf("#code ping = (%+v, %v), want gem-reply", r, err)
	}

	// set/get & alias chain resolution (including leading-slash tolerance)
	if _, err := p.Handle(ctx, model.Request{QQ: "u1", Msg: "set /neon gemini/gemini-4-neon$xhigh"}); err != nil {
		t.Fatal(err)
	}
	if _, err := p.Handle(ctx, model.Request{QQ: "u1", Msg: "set /g /neon"}); err != nil {
		t.Fatal(err)
	}
	r, err = p.Handle(ctx, model.Request{QQ: "u1", Msg: "/g chain"})
	if err != nil || model.ResponseText(r) != "/g -> /neon -> /gemini/gemini-4-neon$xhigh" {
		t.Fatalf("chain = (%q, %v)", model.ResponseText(r), err)
	}

	// #tag instruction & gemini routing
	if _, err := p.Handle(ctx, model.Request{QQ: "u1", Msg: "set #concise be brief"}); err != nil {
		t.Fatal(err)
	}
	r, err = p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "/g#concise hello"})
	if err != nil || model.ResponseText(r) != "gem-reply" {
		t.Fatalf("gemini = (%+v, %v)", r, err)
	}
	if gem.lastReq.Target.Model != "gemini-4-neon" || gem.lastReq.Target.Variant != "xhigh" {
		t.Fatalf("gem req = %+v", gem.lastReq)
	}
	if len(gem.lastReq.Instructions) != 1 || gem.lastReq.Instructions[0] != "be brief" {
		t.Fatalf("instructions = %v", gem.lastReq.Instructions)
	}

	// multi-tag writing order [a, b] and #k:v labels ignored by loadInstructions
	if _, err := p.Handle(ctx, model.Request{QQ: "u1", Msg: "set #first inst-1"}); err != nil {
		t.Fatal(err)
	}
	if _, err := p.Handle(ctx, model.Request{QQ: "u1", Msg: "set #second inst-2"}); err != nil {
		t.Fatal(err)
	}
	r, err = p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "/g#first#second#param:unused hello"})
	if err != nil || model.ResponseText(r) != "gem-reply" {
		t.Fatalf("multi-tag = (%+v, %v)", r, err)
	}
	if len(gem.lastReq.Instructions) != 2 || gem.lastReq.Instructions[0] != "inst-1" || gem.lastReq.Instructions[1] != "inst-2" {
		t.Fatalf("instructions order = %v, want [inst-1 inst-2]", gem.lastReq.Instructions)
	}

	// image data URL and binary InlineFilePart passed through to Gemini
	const dataImg = "data:image/png;base64,iVBORw0KGgo="
	r, err = p.Handle(ctx, model.Request{QQ: "u1", Group: "g-img", Msg: "/g describe", Image: dataImg})
	if err != nil || model.ResponseText(r) != "gem-reply" {
		t.Fatalf("gemini data image = (%+v, %v)", r, err)
	}
	var gotImageURL string
	for _, msg := range gem.lastReq.Messages {
		for _, part := range msg.Parts {
			if fp, ok := part.(model.FilePart); ok {
				gotImageURL = fp.URL
			}
		}
	}
	if gotImageURL != dataImg {
		t.Fatalf("gemini image part URL = %q, want %q", gotImageURL, dataImg)
	}

	r, err = p.Handle(ctx, model.Request{QQ: "u1", Group: "g-bin", Msg: "/g describe", ImageData: []byte("png"), ImageMIME: "image/png"})
	if err != nil || model.ResponseText(r) != "gem-reply" {
		t.Fatalf("gemini binary image = (%+v, %v)", r, err)
	}
	if _, ok := gem.lastReq.Messages[0].Parts[0].(model.InlineFilePart); !ok {
		t.Fatalf("expected InlineFilePart for binary upload, got %T", gem.lastReq.Messages[0].Parts[0])
	}

	// context & usage & clear (including bare clear/context without default / alias)
	_, err = p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "/g> follow up"})
	if err != nil || len(gem.lastReq.Messages) != 5 {
		t.Fatalf("context messages len = %d, err = %v", len(gem.lastReq.Messages), err)
	}
	r, err = p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "usage"})
	if err != nil || !strings.Contains(model.ResponseText(r), "modelId: gemini:gemini-4-neon") {
		t.Fatalf("usage = (%q, %v)", model.ResponseText(r), err)
	}
	if r, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "context"}); err != nil || !strings.Contains(model.ResponseText(r), "🤔") {
		t.Fatalf("bare context = (%+v, %v)", r, err)
	}
	if _, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "clear"}); err != nil {
		t.Fatal(err)
	}

	// explicit /model skips utility short-circuits & preserves markdown/html/quotes
	for _, msg := range []string{"/g ping", "/g 404", "/g # Heading", "/g <div>hi</div>", "/g > quote", "/g# clear"} {
		r, err = p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: msg})
		if err != nil || model.ResponseText(r) != "gem-reply" {
			t.Fatalf("Handle(%q) = (%+v, %v), want gem-reply", msg, r, err)
		}
	}

	// #tag -> /#tag override + jev decider
	if _, err := p.Handle(ctx, model.Request{QQ: "u1", Msg: "set /#judge jev/openai/gpt-5"}); err != nil {
		t.Fatal(err)
	}
	if _, err := p.Handle(ctx, model.Request{QQ: "u1", Msg: "set #judge q1: {type: noul}"}); err != nil {
		t.Fatal(err)
	}
	r, err = p.Handle(ctx, model.Request{QQ: "u1", Msg: "#judge evaluate me"})
	if err != nil || model.ResponseText(r) != "ok: true\n" || dec.lastModel != "openai/gpt-5" {
		t.Fatalf("jev = (%+v, %v, dec=%+v)", r, err, dec)
	}

	// opencode routing
	r, err = p.Handle(ctx, model.Request{QQ: "u1", Ref: "ctx", Msg: "/opencode/anthropic/claude/high do it"})
	if err != nil || model.ResponseText(r) != "oc-reply" || oc.lastReq.RawRef != "ctx" || oc.lastReq.RawMsg != "do it" {
		t.Fatalf("opencode = (%+v, %v, req=%+v)", r, err, oc.lastReq)
	}

	// agent routing
	r, err = p.Handle(ctx, model.Request{QQ: "u1", Msg: "/agent/openai/gpt-5@openai$high search"})
	if err != nil || !or.lastReq.Target.AgentMode || or.lastReq.Target.Provider != "openai" {
		t.Fatalf("agent = (%+v, %v, req=%+v)", r, err, or.lastReq)
	}

	// cycle guard (fast O(cycle) exit + >42 depth guard)
	_ = kv.Set(ctx, store.AliasKey("loop"), "loop")
	_, err = p.Handle(ctx, model.Request{Msg: "/loop hi"})
	if !errors.Is(err, model.ErrInvalidInput) || !strings.Contains(err.Error(), "循环引用") {
		t.Fatalf("expected ErrInvalidInput cyclic error, got %v", err)
	}

	_ = kv.Set(ctx, store.AliasKey("cyca"), "cycb")
	_ = kv.Set(ctx, store.AliasKey("cycb"), "cyca")
	_, err = p.Handle(ctx, model.Request{Msg: "/cyca hi"})
	if !errors.Is(err, model.ErrInvalidInput) || !strings.Contains(err.Error(), "循环引用") {
		t.Fatalf("expected 2-node cyclic error, got %v", err)
	}

	for i := range 43 {
		_ = kv.Set(ctx, store.AliasKey(fmt.Sprintf("d%d", i)), fmt.Sprintf("d%d", i+1))
	}
	_ = kv.Set(ctx, store.AliasKey("d43"), "openai/gpt-5")
	_, err = p.Handle(ctx, model.Request{Msg: "/d0 hi"})
	if !errors.Is(err, model.ErrInvalidInput) || !strings.Contains(err.Error(), "层级过深") {
		t.Fatalf("expected too deep key chain error, got %v", err)
	}
}

func TestPipelineTimeoutFallbackDetachedMemo(t *testing.T) {
	kv := newFakeKV()
	var mu sync.Mutex
	var patchedContent string
	doneCh := make(chan struct{})

	memosSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/api/memos":
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"name":"memos/slow1"}`))
		case r.Method == http.MethodPatch && r.URL.Path == "/api/memos/slow1":
			var body struct {
				Content string `json:"content"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			mu.Lock()
			patchedContent = body.Content
			mu.Unlock()
			close(doneCh)
			w.WriteHeader(http.StatusOK)
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer memosSrv.Close()

	slowOR := &fakeOpenRouter{
		delay: 60 * time.Millisecond,
		reply: "finished in background",
	}
	memosClient := memos.NewClient(memosSrv.URL, "tok", memosSrv.Client())

	p := New(Options{
		Deps:        &command.Deps{KV: kv, Memos: memosClient},
		KV:          kv,
		Memos:       memosClient,
		OpenRouter:  slowOR,
		RaceTimeout: 15 * time.Millisecond,
		BGTimeout:   2 * time.Second,
	})

	reqCtx, cancel := context.WithCancel(context.Background())
	defer cancel()

	resp, err := p.Handle(reqCtx, model.Request{QQ: "u1", Group: "g1", Msg: "/openai/gpt-5 slow prompt"})
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	cancel()

	wantURL := memosSrv.URL + "/memos/slow1"
	if model.ResponseText(resp) != wantURL {
		t.Fatalf("fallback Body = %q, want %q", model.ResponseText(resp), wantURL)
	}

	select {
	case <-doneCh:
	case <-time.After(time.Second):
		t.Fatal("timed out waiting for detached memo PATCH")
	}
	p.Wait()

	mu.Lock()
	defer mu.Unlock()
	if patchedContent != "finished in background" {
		t.Fatalf("patchedContent = %q, want %q", patchedContent, "finished in background")
	}
}

type panicOpenRouter struct{}

func (panicOpenRouter) Generate(context.Context, provider.OpenRouterRequest) (provider.GenerateResult, error) {
	panic("boom")
}

func TestPipelinePanicRecovery(t *testing.T) {
	kv := newFakeKV()
	p := New(Options{
		Deps:       &command.Deps{KV: kv},
		KV:         kv,
		OpenRouter: panicOpenRouter{},
		MaxBGJobs:  1,
	})
	_, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "/openai/gpt-5 trigger panic"})
	if err == nil || !strings.Contains(err.Error(), "pipeline panic: boom") {
		t.Fatalf("expected panic error, got %v", err)
	}
	p.Wait()
}

func TestPipelineEmitsSpans(t *testing.T) {
	exp := tracetest.NewInMemoryExporter()
	tp := sdktrace.NewTracerProvider(sdktrace.WithSyncer(exp))
	prevTP := otel.GetTracerProvider()
	otel.SetTracerProvider(tp)
	defer func() {
		otel.SetTracerProvider(prevTP)
		_ = tp.Shutdown(context.Background())
	}()

	kv := newFakeKV()
	p := New(Options{
		Deps:       &command.Deps{KV: kv},
		KV:         kv,
		OpenRouter: &fakeOpenRouter{reply: "traced ok"},
		Tracer:     tp.Tracer("rachibot/pipeline"),
	})
	resp, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "/openai/gpt-5 hi"})
	if err != nil || model.ResponseText(resp) != "traced ok" {
		t.Fatalf("Handle = (%+v, %v)", resp, err)
	}
	p.Wait()

	gotNames := make(map[string]bool)
	for _, s := range exp.GetSpans() {
		gotNames[s.Name] = true
	}
	for _, want := range []string{
		"pipeline.handle",
		"pipeline.resolve_chain",
		"pipeline.load_context",
		"pipeline.respond",
		"pipeline.post_process",
	} {
		if !gotNames[want] {
			t.Fatalf("missing expected span %q; got %v", want, gotNames)
		}
	}
}

func TestSanitizeHistoryAndRetryWithBackoff(t *testing.T) {
	bigDataURL := "data:image/png;base64," + strings.Repeat("A", (64<<10)+10)
	msgs := []model.Message{
		{
			Role: model.RoleUser,
			Parts: []model.Part{
				model.FilePart{MediaType: "image", URL: bigDataURL},
				model.FilePart{MediaType: "image", URL: "https://example.com/a.png"},
				model.InlineFilePart{MediaType: "image/png", Data: []byte("raw")},
				model.TextPart{Text: "hi"},
			},
		},
	}
	got := sanitizeHistoryMessages(msgs)
	if tp, ok := got[0].Parts[0].(model.TextPart); !ok || tp.Text != "[attachment omitted from history]" {
		t.Fatalf("oversized data URL not sanitized: %+v", got[0].Parts[0])
	}
	if tp, ok := got[0].Parts[1].(model.TextPart); !ok || tp.Text != "[attachment omitted from history]" {
		t.Fatalf("historical remote FilePart must be omitted to prevent OOM/expiry lock: %+v", got[0].Parts[1])
	}
	if tp, ok := got[0].Parts[2].(model.TextPart); !ok || tp.Text != "[attachment omitted from history]" {
		t.Fatalf("inline binary not sanitized: %+v", got[0].Parts[2])
	}
	if tp, ok := got[0].Parts[3].(model.TextPart); !ok || tp.Text != "hi" {
		t.Fatalf("text part modified unexpectedly: %+v", got[0].Parts[3])
	}

	attempts := 0
	err := retryWithBackoff(t.Context(), time.Millisecond, func() error {
		attempts++
		if attempts < 3 {
			return errors.New("transient")
		}
		return nil
	})
	if err != nil || attempts != 3 {
		t.Fatalf("retryWithBackoff = (%v, attempts=%d), want nil, 3", err, attempts)
	}
}

func TestPipelineDomainErrorsAndRateLimit(t *testing.T) {
	kv := newFakeKV()
	p := New(Options{
		Deps:            &command.Deps{KV: kv},
		KV:              kv,
		RateLimitPerMin: 12, // burst = 3
	})

	_, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "/g<abc> hello"})
	if !errors.Is(err, model.ErrInvalidInput) {
		t.Fatalf("invalid syntax error = %v, want errors.Is(_, ErrInvalidInput)", err)
	}

	_, err = p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "/unknownalias hi"})
	if !errors.Is(err, model.ErrNotFound) {
		t.Fatalf("missing alias error = %v, want errors.Is(_, ErrNotFound)", err)
	}

	_, err = p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "/openai/gpt-5 hi"})
	if !errors.Is(err, model.ErrUnavailable) {
		t.Fatalf("unconfigured provider error = %v, want errors.Is(_, ErrUnavailable)", err)
	}

	// 4th request for same user triggers per-user rate limit.
	_, err = p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "ping"})
	if !errors.Is(err, model.ErrForbidden) {
		t.Fatalf("expected rate limit ErrForbidden, got %v", err)
	}
}

func TestPipelineGeminiImageLabelsAndMultiUpload(t *testing.T) {
	kv := newFakeKV()
	s3 := &fakeS3{}
	var mu sync.Mutex
	var createdMemo string
	memosSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/api/memos":
			var body struct {
				Content string `json:"content"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			mu.Lock()
			createdMemo = body.Content
			mu.Unlock()
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"name":"memos/img1"}`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer memosSrv.Close()

	gem := &fakeGemini{
		reply: "generated two layers",
		images: []model.ImageFile{
			{MediaType: "image/png", Data: []byte("png-data")},
			{MediaType: "image/svg+xml", Data: []byte("<svg/>")},
		},
	}
	p := New(Options{
		Deps:   &command.Deps{KV: kv},
		KV:     kv,
		MainS3: s3,
		Memos:  memos.NewClient(memosSrv.URL, "tok", memosSrv.Client()),
		Gemini: gem,
	})

	resp, err := p.Handle(t.Context(), model.Request{
		QQ:    "u1",
		Group: "g1",
		Msg:   "/gemini/gemini-nano-banana-3#ratio:16:9#size:2K#bg:transparent#task:svg#search draw a banana",
	})
	if err != nil {
		t.Fatalf("Handle error: %v", err)
	}
	p.Wait()
	if gem.lastReq.Image == nil ||
		gem.lastReq.Image.AspectRatio != "16:9" ||
		gem.lastReq.Image.ImageSize != "2K" ||
		gem.lastReq.Image.Background != "transparent" ||
		gem.lastReq.Image.Task != "svg" ||
		!gem.lastReq.Image.Search {
		t.Fatalf("unexpected ImageOptions forwarded to Gemini: %+v", gem.lastReq.Image)
	}
	imgResp, ok := resp.(model.ImagesResponse)
	if !ok || len(imgResp.URLs) != 2 || imgResp.Text != "generated two layers" {
		t.Fatalf("unexpected response type/urls/text: %#v", resp)
	}
	if !strings.HasSuffix(imgResp.URLs[0], ".png") || !strings.HasSuffix(imgResp.URLs[1], ".svg") {
		t.Fatalf("unexpected image URLs: %q", imgResp.URLs)
	}
	mu.Lock()
	defer mu.Unlock()
	if !strings.Contains(createdMemo, imgResp.URLs[0]) || !strings.Contains(createdMemo, "generated two layers") {
		t.Fatalf("unexpected async archive memo: %q", createdMemo)
	}
}

type failingOpenRouter struct {
	delay time.Duration
	err   error
}

func (f failingOpenRouter) Generate(ctx context.Context, _ provider.OpenRouterRequest) (provider.GenerateResult, error) {
	if f.delay > 0 {
		select {
		case <-time.After(f.delay):
		case <-ctx.Done():
			return provider.GenerateResult{}, ctx.Err()
		}
	}
	return provider.GenerateResult{}, f.err
}

func TestPipelineFastErrorSkipsMemo(t *testing.T) {
	kv := newFakeKV()
	var memoPosts atomic.Int32
	memosSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		memoPosts.Add(1)
		w.WriteHeader(http.StatusOK)
	}))
	defer memosSrv.Close()

	p := New(Options{
		Deps:       &command.Deps{KV: kv},
		KV:         kv,
		Memos:      memos.NewClient(memosSrv.URL, "tok", memosSrv.Client()),
		OpenRouter: failingOpenRouter{err: errors.New("upstream rate limit")},
	})

	_, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "/openai/gpt-5 fail me"})
	if err == nil || !strings.Contains(err.Error(), "upstream rate limit") {
		t.Fatalf("Handle err = %v, want upstream rate limit", err)
	}
	p.Wait()
	if memoPosts.Load() != 0 {
		t.Fatalf("fast error created %d memos, want 0", memoPosts.Load())
	}
}

func TestPipelineDetachedErrorPatchesMemo(t *testing.T) {
	kv := newFakeKV()
	var mu sync.Mutex
	var patchedContent string
	doneCh := make(chan struct{})
	memosSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/api/memos":
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"name":"memos/err1"}`))
		case r.Method == http.MethodPatch && r.URL.Path == "/api/memos/err1":
			var body struct {
				Content string `json:"content"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			mu.Lock()
			patchedContent = body.Content
			mu.Unlock()
			close(doneCh)
			w.WriteHeader(http.StatusOK)
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer memosSrv.Close()

	p := New(Options{
		Deps:        &command.Deps{KV: kv},
		KV:          kv,
		Memos:       memos.NewClient(memosSrv.URL, "tok", memosSrv.Client()),
		OpenRouter:  failingOpenRouter{delay: 50 * time.Millisecond, err: model.ErrServiceUnavailable("upstream rate limit")},
		RaceTimeout: 10 * time.Millisecond,
		BGTimeout:   2 * time.Second,
	})

	resp, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "/openai/gpt-5 slow fail"})
	if err != nil {
		t.Fatalf("detached Handle err = %v, want memo placeholder", err)
	}
	if wantURL := memosSrv.URL + "/memos/err1"; model.ResponseText(resp) != wantURL {
		t.Fatalf("detached resp = %q, want %q", model.ResponseText(resp), wantURL)
	}
	select {
	case <-doneCh:
	case <-time.After(time.Second):
		t.Fatal("timed out waiting for detached error PATCH")
	}
	p.Wait()

	mu.Lock()
	defer mu.Unlock()
	if patchedContent != "❌ upstream rate limit" {
		t.Fatalf("patchedContent = %q, want %q", patchedContent, "❌ upstream rate limit")
	}
}

func TestRetryWithBackoffAndIsRetryableError(t *testing.T) {
	calls := 0
	err := retryWithBackoff(t.Context(), time.Millisecond, func() error {
		calls++
		return model.NewHTTPError(http.StatusNotFound, "not found")
	})
	if err == nil || calls != 1 {
		t.Fatalf("permanent 404 should not retry: calls=%d err=%v", calls, err)
	}

	calls = 0
	err = retryWithBackoff(t.Context(), time.Millisecond, func() error {
		calls++
		if calls < 2 {
			return model.NewHTTPError(http.StatusServiceUnavailable, "busy")
		}
		return nil
	})
	if err != nil || calls != 2 {
		t.Fatalf("transient 503 should retry and recover: calls=%d err=%v", calls, err)
	}
}

func TestRaceHandoffSingleOwnerInvariant(t *testing.T) {
	for range 1000 {
		h := newRaceHandoff()
		start := make(chan struct{})
		var deliveredByWorker, returnedByDetach bool
		var gotResp model.Response
		var wg sync.WaitGroup
		wg.Add(2)

		go func() {
			defer wg.Done()
			<-start
			deliveredByWorker = h.deliver(raceOutcome{resp: model.TextResponse{Text: "done"}})
		}()
		go func() {
			defer wg.Done()
			<-start
			var out raceOutcome
			out, returnedByDetach = h.detach(false)
			gotResp = out.resp
		}()

		close(start)
		wg.Wait()

		if deliveredByWorker {
			// Worker won lock -> Detach MUST receive completed result (never discard).
			if !returnedByDetach || model.ResponseText(gotResp) != "done" {
				t.Fatalf("Deliver won lock but Detach failed to retrieve outcome: returned=%v resp=%#v", returnedByDetach, gotResp)
			}
		} else {
			// Detach won lock -> Deliver MUST return false so detached error logging runs.
			if returnedByDetach {
				t.Fatal("both Deliver and Detach reported exclusive ownership")
			}
		}
	}
}

type blockingMemoClient struct {
	gate chan struct{}
}

func (b blockingMemoClient) Configured() bool        { return true }
func (b blockingMemoClient) MemoURL(n string) string { return "https://memos.test/" + n }
func (b blockingMemoClient) PatchContent(context.Context, string, string) error {
	return nil
}
func (b blockingMemoClient) Create(ctx context.Context, _ string) (string, error) {
	select {
	case <-b.gate:
		return "memos/late", nil
	case <-ctx.Done():
		return "", ctx.Err()
	}
}

func TestEvalAIPlanDetachedErrorAndBoundedHungMemo(t *testing.T) {
	kv := newFakeKV()
	gate := make(chan struct{})

	p := New(Options{
		Deps:        &command.Deps{KV: kv},
		KV:          kv,
		Memos:       blockingMemoClient{gate: gate},
		OpenRouter:  &fakeOpenRouter{delay: 80 * time.Millisecond, reply: "late"},
		RaceTimeout: 10 * time.Millisecond,
	})

	// Request cancels at 30ms while lazy detached memos.Create is blocked on gate:
	// timer fires at 10ms, create blocks until reqCtx cancels at 30ms, generation aborts cleanly, and ErrUnavailable is returned.
	reqCtx, cancel := context.WithTimeout(t.Context(), 30*time.Millisecond)
	defer cancel()

	start := time.Now()
	_, err := p.Handle(reqCtx, model.Request{QQ: "u1", Msg: "/openai/gpt-5 slow"})
	elapsed := time.Since(start)
	close(gate)
	p.Wait()

	if !errors.Is(err, model.ErrUnavailable) {
		t.Fatalf("expected ErrUnavailable when hung memo aborts detach, got err=%v", err)
	}
	if elapsed > 200*time.Millisecond {
		t.Fatalf("hung memo stalled detach for %v", elapsed)
	}
}

func TestPipelineWantMemoTagReturnsMemoURL(t *testing.T) {
	kv := newFakeKV()
	var postCalls, patchCalls atomic.Int32
	memosSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/api/memos":
			postCalls.Add(1)
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"name":"memos/tag1"}`))
		case r.Method == http.MethodPatch:
			patchCalls.Add(1)
			w.WriteHeader(http.StatusOK)
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer memosSrv.Close()

	p := New(Options{
		Deps:       &command.Deps{KV: kv},
		KV:         kv,
		Memos:      memos.NewClient(memosSrv.URL, "tok", memosSrv.Client()),
		OpenRouter: &fakeOpenRouter{reply: "memo body"},
	})
	resp, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "/openai/gpt-5#memo write note"})
	if err != nil {
		t.Fatalf("Handle(#memo) failed: %v", err)
	}
	p.Wait()

	want := "📝 " + memosSrv.URL + "/memos/tag1\n\nmemo body"
	if model.ResponseText(resp) != want {
		t.Fatalf("resp = %q, want %q", model.ResponseText(resp), want)
	}
	if postCalls.Load() != 1 || patchCalls.Load() != 0 {
		t.Fatalf("memos calls post=%d patch=%d, want 1 and 0", postCalls.Load(), patchCalls.Load())
	}
}

func TestPipelineTimeoutWithoutMemosReturnsError(t *testing.T) {
	kv := newFakeKV()
	p := New(Options{
		Deps:        &command.Deps{KV: kv},
		KV:          kv,
		OpenRouter:  &fakeOpenRouter{delay: 200 * time.Millisecond, reply: "never"},
		RaceTimeout: 15 * time.Millisecond,
	})

	start := time.Now()
	_, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "/openai/gpt-5 slow"})
	p.Wait()
	if !errors.Is(err, model.ErrUnavailable) {
		t.Fatalf("Handle err = %v, want model.ErrUnavailable", err)
	}
	if time.Since(start) > 150*time.Millisecond {
		t.Fatalf("expected aborted generation to stop quickly, took %v", time.Since(start))
	}
}

type arenaOpenRouter struct {
	mu              sync.Mutex
	calls           atomic.Int32
	lastJudgePrompt string
}

func (a *arenaOpenRouter) Generate(_ context.Context, req provider.OpenRouterRequest) (provider.GenerateResult, error) {
	a.calls.Add(1)
	if req.Target.Model == "bad/fail" {
		return provider.GenerateResult{}, model.ErrServiceUnavailable("contender down")
	}
	if req.Target.Model == "judge/referee" {
		a.mu.Lock()
		if len(req.Messages) > 0 && len(req.Messages[0].Parts) > 0 {
			if tp, ok := req.Messages[0].Parts[0].(model.TextPart); ok {
				a.lastJudgePrompt = tp.Text
			}
		}
		a.mu.Unlock()
		return provider.GenerateResult{
			Text:  "Gemini 胜出，覆盖更完整。",
			Usage: provider.Usage{InputTokens: 30, OutputTokens: 12},
		}, nil
	}
	return provider.GenerateResult{
		Text:  "Answer from " + req.Target.Model,
		Usage: provider.Usage{InputTokens: 20, OutputTokens: 15},
	}, nil
}

type arenaGemini struct{}

func (arenaGemini) Generate(_ context.Context, req provider.GeminiRequest) (provider.GenerateResult, error) {
	return provider.GenerateResult{
		Text:  "Gemini answer via " + req.Target.Model,
		Usage: provider.Usage{InputTokens: 10, OutputTokens: 8, ReasoningTokens: 5},
	}, nil
}

func TestPipelineVersusArenaWithJudge(t *testing.T) {
	kv := newFakeKV()
	ctx := t.Context()
	_ = kv.Set(ctx, store.AliasKey("g"), "gemini/gemini-3-flash")
	_ = kv.Set(ctx, store.AliasKey("c"), "anthropic/claude-sonnet-4")
	_ = kv.Set(ctx, store.AliasKey("fail"), "bad/fail")
	_ = kv.Set(ctx, store.AliasKey("ref"), "judge/referee")
	_ = kv.Set(ctx, store.AliasKey("j"), "jev/openai/gpt-5")

	orMock := &arenaOpenRouter{}
	p := New(Options{
		Deps:       &command.Deps{KV: kv},
		KV:         kv,
		Gemini:     arenaGemini{},
		OpenRouter: orMock,
	})

	resp, err := p.Handle(ctx, model.Request{
		QQ:    "u1",
		Group: "g1",
		Ref:   "Go 1.27 mutex vs channel benchmarks",
		Msg:   "/g#vs:c#vs:fail#judge:ref Which concurrency primitive fits best?",
	})
	if err != nil {
		t.Fatalf("arena Handle failed: %v", err)
	}
	out := model.ResponseText(resp)
	for _, want := range []string{
		"🅰️ gemini/gemini-3-flash",
		"Gemini answer via gemini-3-flash",
		"🅱️ anthropic/claude-sonnet-4",
		"Answer from anthropic/claude-sonnet-4",
		"🅲 bad/fail",
		"❌ contender down",
		"⚖️ 【评审结论 · judge/referee】",
		"Gemini 胜出",
	} {
		if !strings.Contains(out, want) {
			t.Fatalf("missing %q in arena output:\n%s", want, out)
		}
	}

	orMock.mu.Lock()
	judgePrompt := orMock.lastJudgePrompt
	orMock.mu.Unlock()
	if !strings.Contains(judgePrompt, "Go 1.27 mutex vs channel benchmarks") {
		t.Fatalf("expected Ref forwarded in judge prompt, got:\n%s", judgePrompt)
	}

	usageAll, err := kv.HGetAll(ctx, store.UsageKey("u1", "g1"))
	if err != nil {
		t.Fatalf("HGetAll usage failed: %v", err)
	}
	// g (10+8+5) + c (20+15) + judge (30+12) = 60 in, 35 out
	if usageAll["total_in"] != "60" || usageAll["total_out"] != "35" {
		t.Fatalf("aggregated versus usage = %+v, want total_in=60 total_out=35", usageAll)
	}

	// Upfront Jev validation must fail BEFORE calling any contender.
	orMock.calls.Store(0)
	_, err = p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "/g#vs:j hi"})
	if !errors.Is(err, model.ErrInvalidInput) || orMock.calls.Load() != 0 {
		t.Fatalf("expected fast ErrInvalidInput for jev opponent without paid calls, got err=%v calls=%d", err, orMock.calls.Load())
	}
	_, err = p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "/g#vs:c#judge:j hi"})
	if !errors.Is(err, model.ErrInvalidInput) || orMock.calls.Load() != 0 {
		t.Fatalf("expected fast ErrInvalidInput for jev judge without paid calls, got err=%v calls=%d", err, orMock.calls.Load())
	}
}

func TestPipelineContextIsolationAndHistoryNormalization(t *testing.T) {
	kv := newFakeKV()
	ctx := t.Context()
	_ = kv.Set(ctx, store.AliasKey("g"), "gemini/gemini-2.5-flash")
	_ = kv.Set(ctx, store.AliasKey("judge"), "jev/openai/gpt-5")
	_ = kv.Set(ctx, store.TagKey("judge"), "q1: {type: bool}")
	_ = kv.AppendCappedList(ctx, store.ContextKey("u1", "g1"), 42, time.Hour, `[{"role":"user","parts":[{"type":"text","text":"prior q"}]},{"role":"assistant","parts":[{"type":"text","text":"prior a"}]}]`)

	gem := &fakeGemini{reply: "gem-reply"}
	dec := &fakeDecider{}
	p := New(Options{
		Deps:    &command.Deps{KV: kv},
		KV:      kv,
		Gemini:  gem,
		Decider: dec,
	})

	// /g clear and /g context must route to /g instead of running bare context builtins.
	for _, msg := range []string{"/g clear", "/g context"} {
		resp, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: msg})
		if err != nil || model.ResponseText(resp) != "gem-reply" {
			t.Fatalf("Handle(%q) = (%+v, %v), want gem-reply", msg, resp, err)
		}
	}

	// Bare /g> with quote sends quote to AI instead of dumping context.
	resp, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Ref: "quoted question", Msg: "/g>"})
	if err != nil || model.ResponseText(resp) != "gem-reply" {
		t.Fatalf("Handle(/g> with quote) = (%+v, %v)", resp, err)
	}
	if len(gem.lastReq.Messages) < 2 {
		t.Fatalf("expected context + quote turn passed to Gemini, got %d messages", len(gem.lastReq.Messages))
	}

	// Bare > inspects context (without injecting synthetic "context" into Msg).
	resp, err = p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: ">"})
	if err != nil || !strings.Contains(model.ResponseText(resp), "prior q") {
		t.Fatalf("bare > context inspect = (%+v, %v)", resp, err)
	}

	// Invalid plan (/unknown<10>) must NOT mutate PrefKey length; valid /g<10> DOES persist length=10.
	if _, err := p.Handle(ctx, model.Request{QQ: "u2", Group: "g2", Msg: "/unknown<10> hi"}); !errors.Is(err, model.ErrNotFound) {
		t.Fatalf("expected ErrNotFound for unknown alias, got %v", err)
	}
	if _, found, _ := kv.HGet(ctx, store.PrefKey("u2", "g2"), "length"); found {
		t.Fatal("failed plan mutated PrefKey length")
	}
	if _, err := p.Handle(ctx, model.Request{QQ: "u2", Group: "g2", Msg: "/g<10> hi"}); err != nil {
		t.Fatalf("valid /g<10> failed: %v", err)
	}
	if gotLen, found, _ := kv.HGet(ctx, store.PrefKey("u2", "g2"), "length"); !found || gotLen != "10" {
		t.Fatalf("PrefKey length = (%q, %v), want (\"10\", true)", gotLen, found)
	}

	// Provider returning empty Messages (fakeDecider) still stores assistant turn in Redis context.
	if _, err := p.Handle(ctx, model.Request{QQ: "u3", Group: "g3", Msg: "/judge#judge<5> check this"}); err != nil {
		t.Fatalf("jev failed: %v", err)
	}
	rawTurns, _ := kv.LRange(ctx, store.ContextKey("u3", "g3"), 0, -1)
	if len(rawTurns) != 1 || !strings.Contains(rawTurns[0], `"role":"assistant"`) {
		t.Fatalf("expected normalized assistant turn in Redis context, got %v", rawTurns)
	}
}

type todoTestGemini struct {
	mu       sync.Mutex
	requests []provider.GeminiRequest
}

func (g *todoTestGemini) Generate(_ context.Context, req provider.GeminiRequest) (provider.GenerateResult, error) {
	g.mu.Lock()
	g.requests = append(g.requests, req)
	g.mu.Unlock()
	return provider.GenerateResult{
		Text:    `{"reply":"已帮你添加并拆解好任务","actions":[{"op":"add","title":"提交季度总结","priority":"high","due":"2026-12-11","tags":["工作"]}]}`,
		ModelID: req.Target.Model,
	}, nil
}

type todoTestOpenRouter struct {
	mu       sync.Mutex
	requests []provider.OpenRouterRequest
}

func (o *todoTestOpenRouter) Generate(_ context.Context, req provider.OpenRouterRequest) (provider.GenerateResult, error) {
	o.mu.Lock()
	o.requests = append(o.requests, req)
	o.mu.Unlock()
	msg := ""
	if len(req.Messages) > 0 {
		for _, pt := range req.Messages[0].Parts {
			if tp, ok := pt.(model.TextPart); ok {
				msg += tp.Text + "\n"
			}
		}
	}
	if strings.Contains(msg, "今日/近期行动计划") {
		return provider.GenerateResult{
			Text:    "1. 优先处理 #1 提交季度总结。",
			ModelID: req.Target.Model,
		}, nil
	}
	if strings.Contains(msg, "拆解") {
		return provider.GenerateResult{
			Text:    `{"reply":"已拆解 #1 为2个子步骤","actions":[{"op":"add","title":"整理数据"},{"op":"add","title":"发送邮件"}]}`,
			ModelID: req.Target.Model,
		}, nil
	}
	return provider.GenerateResult{
		Text:    `{"reply":"已标记 #1 为已完成","actions":[{"op":"done","id":1}]}`,
		ModelID: req.Target.Model,
	}, nil
}

func TestPipelineTodoAIAndDefaultModel(t *testing.T) {
	kv := newFakeKV()
	ctx := t.Context()
	fixed := time.Date(2026, 12, 10, 10, 0, 0, 0, time.FixedZone("CST", 8*3600))
	_ = kv.Set(ctx, store.AliasKey("g"), "gemini/gemini-2.5-flash")
	_ = kv.Set(ctx, store.AliasKey("c"), "anthropic/claude-sonnet-4")

	gem := &todoTestGemini{}
	or := &todoTestOpenRouter{}
	p := New(Options{
		Deps:       &command.Deps{KV: kv, Clock: func() time.Time { return fixed }},
		KV:         kv,
		Gemini:     gem,
		OpenRouter: or,
	})

	// 1. Before setting a default model, `todo ai` asks user to configure one.
	if _, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "todo ai 明天交季度总结"}); err == nil || !strings.Contains(err.Error(), "set /todo") {
		t.Fatalf("expected unconfigured todo model error, got %v", err)
	}

	// 2. Configure /todo default model -> /g
	resp, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "set /todo g"})
	if err != nil || !strings.Contains(model.ResponseText(resp), "/todo: g") {
		t.Fatalf("set /todo g = (%q, %v)", model.ResponseText(resp), err)
	}

	// 3. Run `todo ai` using default model (Gemini)
	resp, err = p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "todo ai 明天交季度总结"})
	if err != nil {
		t.Fatalf("todo ai failed: %v", err)
	}
	out := model.ResponseText(resp)
	if !strings.Contains(out, "➕ #1 提交季度总结") || !strings.Contains(out, "gemini/gemini-2.5-flash") {
		t.Fatalf("unexpected todo ai response:\n%s", out)
	}

	// 4. Verify persisted via Stage 1 `todo`
	listResp, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "todo"})
	if err != nil || !strings.Contains(model.ResponseText(listResp), "🔴 提交季度总结") {
		t.Fatalf("todo list after AI add = (%q, %v)", model.ResponseText(listResp), err)
	}

	// 5. Switch /todo model to OpenRouter alias /c and run advisory `todo plan`
	if _, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "set /todo c"}); err != nil {
		t.Fatal(err)
	}
	planResp, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "todo plan"})
	if err != nil {
		t.Fatalf("todo plan failed: %v", err)
	}
	if !strings.Contains(model.ResponseText(planResp), "优先处理 #1") || !strings.Contains(model.ResponseText(planResp), "🤖 模型：anthropic/claude-sonnet-4") {
		t.Fatalf("unexpected todo plan response:\n%s", model.ResponseText(planResp))
	}

	// 6. Preview split must NOT mutate stored items
	previewResp, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "#preview todo split 1"})
	if err != nil {
		t.Fatalf("todo split preview failed: %v", err)
	}
	if !strings.Contains(model.ResponseText(previewResp), "👀 预览变更（未保存）") {
		t.Fatalf("unexpected preview split response:\n%s", model.ResponseText(previewResp))
	}
	listAfterPreview, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "todo"})
	if err != nil || !strings.Contains(model.ResponseText(listAfterPreview), "1 未完成 / 0 已完成") {
		t.Fatalf("preview mutated board: %q, %v", model.ResponseText(listAfterPreview), err)
	}

	// 7. Explicit /model override works and applies `done`
	doneResp, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "/c todo ai 把1号标记完成"})
	if err != nil {
		t.Fatalf("explicit model todo ai failed: %v", err)
	}
	if !strings.Contains(model.ResponseText(doneResp), "✅ #1 提交季度总结") || !strings.Contains(model.ResponseText(doneResp), "0 未完成 / 1 已完成") {
		t.Fatalf("unexpected done response:\n%s", model.ResponseText(doneResp))
	}
}

func TestErrorClassificationInvariants(t *testing.T) {
	clientErrs := []error{
		model.ErrBadInput("bad"),
		model.ErrMissing("missing"),
		model.ErrDenied("denied"),
		model.ErrUnprocessableEntity("unprocessable"),
		&model.HTTPError{Code: 400, Message: "bad request"},
		&model.HTTPError{Code: 404, Message: "not found"},
	}
	for _, err := range clientErrs {
		if !isClientError(err) {
			t.Fatalf("expected isClientError(%v) == true", err)
		}
		if isRetryableError(err) {
			t.Fatalf("lattice violation: client error %v must not be retryable", err)
		}
	}
	for _, retryableCode := range []int{408, 429, 500, 502, 503} {
		err := &model.HTTPError{Code: retryableCode, Message: "retryable"}
		if !isRetryableError(err) {
			t.Fatalf("expected HTTP %d to be retryable", retryableCode)
		}
	}
}

func TestRaceHandoffEndpointSemantics(t *testing.T) {
	// Deliver wins -> Detach still returns delivered outcome.
	h1 := newRaceHandoff()
	if !h1.deliver(raceOutcome{resp: model.TextResponse{Text: "ok"}}) {
		t.Fatal("first deliver must succeed")
	}
	if h1.deliver(raceOutcome{resp: model.TextResponse{Text: "dup"}}) {
		t.Fatal("second deliver must fail")
	}
	out, delivered := h1.detach(false)
	if !delivered || model.ResponseText(out.resp) != "ok" {
		t.Fatalf("detach = (%#v, %v), want delivered \"ok\"", out, delivered)
	}

	// Detach wins -> subsequent deliver fails cleanly.
	h2 := newRaceHandoff()
	out, delivered = h2.detach(true)
	if delivered {
		t.Fatalf("detach before deliver unexpectedly delivered: %#v", out)
	}
	if h2.deliver(raceOutcome{resp: model.TextResponse{Text: "late"}}) {
		t.Fatal("deliver after detach must return false")
	}
}

func TestEvalAIPlanFastErrorCancelsHungMemo(t *testing.T) {
	kv := newFakeKV()
	gate := make(chan struct{})

	p := New(Options{
		Deps:        &command.Deps{KV: kv},
		KV:          kv,
		Memos:       blockingMemoClient{gate: gate},
		RaceTimeout: 2 * time.Second,
	})

	start := time.Now()
	_, err := p.Handle(t.Context(), model.Request{QQ: "u1", Msg: "/openai/gpt-5 fast fail"})
	p.Wait()
	elapsed := time.Since(start)
	close(gate)

	if err == nil {
		t.Fatal("expected unconfigured openrouter error")
	}
	if elapsed > 300*time.Millisecond {
		t.Fatalf("fast provider error stalled waiting on hung memo: elapsed=%v", elapsed)
	}
}

func TestPipelineHelpModes(t *testing.T) {
	t.Run("bare help, help text, and #en help short-circuit without calling AI providers", func(t *testing.T) {
		kv := newFakeKV()
		_, _ = kv.HSet(t.Context(), store.PrefKey("u1", "g1"), "context", "true")
		_ = kv.AppendCappedList(t.Context(), store.ContextKey("u1", "g1"), 42, time.Hour, `[{"role":"user","parts":[{"type":"text","text":"prior"}]}]`)
		gem := &fakeGemini{err: errors.New("must not be called")}
		p := New(Options{
			Deps:   &command.Deps{KV: kv},
			KV:     kv,
			Gemini: gem,
		})

		for _, msg := range []string{"help", "help text", "#text help", "help raw"} {
			resp, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: msg})
			if err != nil {
				t.Fatalf("Handle(%q) error: %v", msg, err)
			}
			if txt := model.ResponseText(resp); !strings.Contains(txt, "rachibot 使用指南") {
				t.Fatalf("Handle(%q) missing reference markdown: %q", msg, txt)
			}
		}

		respEn, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "#en help"})
		if err != nil {
			t.Fatalf("Handle(#en help) error: %v", err)
		}
		if txt := model.ResponseText(respEn); !strings.Contains(txt, "rachibot Quick Guide") {
			t.Fatalf("Handle(#en help) missing English guide: %q", txt)
		}
		// Prior context must remain unchanged.
		items, _ := kv.LRange(t.Context(), store.ContextKey("u1", "g1"), 0, -1)
		if len(items) != 1 {
			t.Fatalf("expected context list untouched (len 1), got %d", len(items))
		}
	})

	t.Run("help with question routes to AI text Q&A without mutating context", func(t *testing.T) {
		kv := newFakeKV()
		_ = kv.Set(t.Context(), store.AliasKey("help"), "openai/gpt-5")
		_ = kv.AppendCappedList(t.Context(), store.ContextKey("u1", "g1"), 42, time.Hour, `[{"role":"user","parts":[{"type":"text","text":"prior"}]}]`)
		orMock := &fakeOpenRouter{reply: "openrouter help answer"}
		p := New(Options{
			Deps:       &command.Deps{KV: kv},
			KV:         kv,
			OpenRouter: orMock,
		})

		resp, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "help todo怎么用"})
		if err != nil {
			t.Fatalf("Handle(help question) error: %v", err)
		}
		if model.ResponseText(resp) != "openrouter help answer" {
			t.Fatalf("unexpected response: %#v", resp)
		}
		items, _ := kv.LRange(t.Context(), store.ContextKey("u1", "g1"), 0, -1)
		if len(items) != 1 {
			t.Fatalf("expected context list untouched (len 1), got %d", len(items))
		}
	})
}

func TestPipelineLocaleAndLang(t *testing.T) {
	kv := newFakeKV()
	p := New(Options{
		Deps:   &command.Deps{KV: kv},
		KV:     kv,
		MainS3: &fakeS3{},
	})

	resp, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "clear"})
	if err != nil {
		t.Fatalf("default clear error: %v", err)
	}
	if got := model.ResponseText(resp); !strings.Contains(got, "当前没有需要清空的会话记忆") {
		t.Fatalf("expected zh default response, got %q", got)
	}

	respEnTag, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "#en help text"})
	if err != nil {
		t.Fatalf("#en help text error: %v", err)
	}
	if got := model.ResponseText(respEnTag); !strings.Contains(got, "rachibot Quick Guide") {
		t.Fatalf("expected English guide via #en, got %q", got[:min(len(got), 80)])
	}

	respSet, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "lang en"})
	if err != nil {
		t.Fatalf("lang en error: %v", err)
	}
	if got := model.ResponseText(respSet); !strings.Contains(got, "English") {
		t.Fatalf("expected lang en confirmation, got %q", got)
	}

	respClearEn, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "clear"})
	if err != nil {
		t.Fatalf("clear after lang en error: %v", err)
	}
	if got := model.ResponseText(respClearEn); !strings.Contains(got, "No conversation memory") {
		t.Fatalf("expected persisted English clear response, got %q", got)
	}

	respZhTag, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "#zh clear"})
	if err != nil {
		t.Fatalf("#zh override error: %v", err)
	}
	if got := model.ResponseText(respZhTag); !strings.Contains(got, "当前没有需要清空的会话记忆") {
		t.Fatalf("expected one-off #zh override, got %q", got)
	}

	respReset, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "lang reset"})
	if err != nil {
		t.Fatalf("lang reset error: %v", err)
	}
	if got := model.ResponseText(respReset); !strings.Contains(got, "zh") {
		t.Fatalf("expected lang reset confirmation, got %q", got)
	}
}

func TestParseContextLengthAndTagRouteBuiltinGuards(t *testing.T) {
	if n, ok := parseContextLength("abc", 7); ok || n != 7 {
		t.Fatalf("parseContextLength(abc) = (%d, %v), want (7, false)", n, ok)
	}
	if n, ok := parseContextLength("100", 7); ok || n != 7 {
		t.Fatalf("parseContextLength(100) = (%d, %v), want (7, false)", n, ok)
	}
	if n, ok := parseContextLength("-1", 10); ok || n != 10 {
		t.Fatalf("parseContextLength(-1, 10) = (%d, %v), want (10, false)", n, ok)
	}

	kv := newFakeKV()
	ctx := t.Context()
	_ = kv.Set(ctx, store.AliasKey("g"), "gemini/gemini-2.5-flash")
	_ = kv.Set(ctx, store.AliasKey("#code"), "/g")
	_ = kv.Set(ctx, store.TagKey("code"), "be concise")
	_ = kv.Set(ctx, store.AliasKey(""), "/g")
	_, _ = kv.HSet(ctx, store.PrefKey("u1", "g1"), "length", "12")
	_ = kv.AppendCappedList(ctx, store.ContextKey("u1", "g1"), 42, time.Hour, `[{"role":"user","parts":[{"type":"text","text":"prior turn"}]}]`)

	xkcdSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_, _ = w.Write([]byte(`<html><head><meta property="og:image" content="https://imgs.xkcd.com/comics/test.png" /></head></html>`))
	}))
	defer xkcdSrv.Close()

	gem := &fakeGemini{reply: "code-route-ok"}
	p := New(Options{
		Deps:   &command.Deps{KV: kv, PublicHTTPClient: xkcdSrv.Client()},
		KV:     kv,
		Gemini: gem,
	})
	defer func() {
		p.Close()
		p.Wait()
	}()

	// Invalid persisted length must not overwrite existing saved length=12, and runtime invalid #context:<N> shouldn't overwrite.
	if got, found, _ := kv.HGet(ctx, store.PrefKey("u1", "g1"), "length"); !found || got != "12" {
		t.Fatalf("initial PrefKey length = (%q, %v), want (\"12\", true)", got, found)
	}

	// #code clear and #code context must route to #code instead of running builtins.
	for _, msg := range []string{"#code clear", "#code context"} {
		resp, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: msg})
		if err != nil || model.ResponseText(resp) != "code-route-ok" {
			t.Fatalf("Handle(%q) = (%+v, %v), want code-route-ok", msg, resp, err)
		}
	}
	// #code> must NOT hijack to context inspection; empty userParts prints the #code alias chain.
	respCodeChain, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "#code>"})
	if err != nil || model.ResponseText(respCodeChain) != "/#code -> /g -> /gemini/gemini-2.5-flash" {
		t.Fatalf("Handle(#code>) = (%+v, %v), want #code alias chain", respCodeChain, err)
	}

	// Context must remain intact after #code clear.
	turns, _ := kv.LRange(ctx, store.ContextKey("u1", "g1"), 0, -1)
	if len(turns) < 1 {
		t.Fatalf("expected context preserved after #code clear, got %d turns", len(turns))
	}

	// /x> and /x/g> (empty body) still inspect context.
	for _, msg := range []string{">", "/g>"} {
		resp, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: msg})
		if err != nil || !strings.Contains(model.ResponseText(resp), "prior turn") {
			t.Fatalf("Handle(%q) = (%+v, %v), want context summary", msg, resp, err)
		}
	}

	// Enricher with empty body + > (e.g. #links>) must NOT hijack to context inspect.
	_ = kv.Set(ctx, store.TagKey("xkcd"), "explain xkcd")
	_ = kv.Set(ctx, store.TagKey("links"), "summarize links")
	linkResp, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "#links>", Ref: xkcdSrv.URL})
	if err != nil || model.ResponseText(linkResp) != "code-route-ok" {
		t.Fatalf("Handle(#links> with ref) = (%+v, %v), want AI reply", linkResp, err)
	}
}

func TestPrefLoaderCoalescingAndRecordUsageSingleCall(t *testing.T) {
	ctx := t.Context()
	kv := newFakeKV()
	_ = kv.Set(ctx, store.AliasKey("g"), "gemini/gemini-2.5-flash")
	_, _ = kv.HSet(ctx, store.PrefGlobalKey("u1"), "lang", "en")
	_, _ = kv.HSet(ctx, store.PrefGlobalKey("u1"), "context", "true")
	_, _ = kv.HSet(ctx, store.PrefKey("u1", "g1"), "length", "5")

	p := New(Options{
		Deps:   &command.Deps{KV: kv},
		KV:     kv,
		Gemini: &fakeGemini{reply: "ok"},
	})
	defer func() {
		p.Close()
		p.Wait()
	}()

	beforeHGetAll := kv.hGetAllCalls.Load()
	beforeUsage := kv.recordUsageCalls.Load()

	resp, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "/g hello"})
	if err != nil || model.ResponseText(resp) != "ok" {
		t.Fatalf("Handle = (%+v, %v), want ok", resp, err)
	}

	// resolveLocale + loadContext(context + length) must load global + scoped hashes only once total (2 HGetAll calls).
	if got := kv.hGetAllCalls.Load() - beforeHGetAll; got != 2 {
		t.Fatalf("HGetAll calls during Handle = %d, want 2 (1 global + 1 scoped)", got)
	}
	if got := kv.recordUsageCalls.Load() - beforeUsage; got != 1 {
		t.Fatalf("RecordUsage calls during Handle = %d, want 1", got)
	}
}

func TestPipelineNilKVGuardsAndRawTagAndLocalePrecedence(t *testing.T) {
	p := New(Options{
		OpenRouter: &fakeOpenRouter{reply: "or-no-kv"},
	})
	defer func() {
		p.Close()
		p.Wait()
	}()

	// Direct provider/model works without KV.
	resp, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "/openai/gpt-5#raw hello", Ref: "ref"})
	if err != nil || model.ResponseText(resp) != "or-no-kv" {
		t.Fatalf("direct model without KV = (%+v, %v)", resp, err)
	}

	// Context inspect returns empty without KV, clear returns ErrUnavailable.
	if resp, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: ">"}); err != nil || !strings.Contains(model.ResponseText(resp), "暂无对话记忆") {
		t.Fatalf("context without KV = (%+v, %v)", resp, err)
	}
	if _, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "clear"}); !errors.Is(err, model.ErrUnavailable) {
		t.Fatalf("clear without KV = %v, want ErrUnavailable", err)
	}
	if _, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "/g hi"}); !errors.Is(err, model.ErrUnavailable) {
		t.Fatalf("alias without KV = %v, want ErrUnavailable", err)
	}
	if _, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "/openai/gpt-5#inst hi"}); !errors.Is(err, model.ErrUnavailable) {
		t.Fatalf("instruction tag without KV = %v, want ErrUnavailable", err)
	}

	// peekRawHeaderLocale gives #zh/#en precedence over #lang:*.
	if loc, ok := peekRawHeaderLocale("#zh#lang:en hello"); !ok || loc != i18n.Zh {
		t.Fatalf("peekRawHeaderLocale(#zh#lang:en) = (%v, %v), want (zh, true)", loc, ok)
	}
	if loc, ok := peekRawHeaderLocale("#en#lang:zh hello"); !ok || loc != i18n.En {
		t.Fatalf("peekRawHeaderLocale(#en#lang:zh) = (%v, %v), want (en, true)", loc, ok)
	}
}

func TestPipelineContextTagValidationDeferredPersistAndChainStart(t *testing.T) {
	ctx := t.Context()
	kv := newFakeKV()
	_ = kv.Set(ctx, store.AliasKey("g"), "gemini/gemini-2.5-flash")
	_ = kv.Set(ctx, store.AliasKey("judge"), "jev/openai/gpt-5")
	_ = kv.Set(ctx, store.AliasKey("todo"), "/g")

	gem := &fakeGemini{reply: "ok"}
	p := New(Options{
		Deps:   &command.Deps{KV: kv},
		KV:     kv,
		Gemini: gem,
	})
	defer func() {
		p.Close()
		p.Wait()
	}()

	// Invalid/out-of-range #context:<N> returns ErrInvalidInput instead of defaulting to 7.
	for _, msg := range []string{"/g#context:abc hi", "/g#context:43 hi", "/g#context:-1 hi"} {
		if _, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: msg}); !errors.Is(err, model.ErrInvalidInput) {
			t.Fatalf("Handle(%q) = %v, want ErrInvalidInput", msg, err)
		}
	}

	// Plan validation failure (missing jev YAML rule) must NOT persist PrefKey length.
	if _, err := p.Handle(ctx, model.Request{QQ: "u9", Group: "g9", Msg: "/judge#context:10 hi"}); !errors.Is(err, model.ErrInvalidInput) {
		t.Fatalf("expected jev rule error, got %v", err)
	}
	if _, found, _ := kv.HGet(ctx, store.PrefKey("u9", "g9"), "length"); found {
		t.Fatal("failed jev plan persisted PrefKey length")
	}

	// chainStart with inv.Name=="" and delta.RouteOverride!="" has no spurious "" prefix.
	ctx2, inv, prefs, err := p.parseInvocationWithLocale(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "todo ai 买牛奶"})
	if err != nil {
		t.Fatal(err)
	}
	chainStart, tagRoute, _, _, handled, err := p.resolveRouteOrBuiltin(ctx2, inv, prefs)
	if err != nil || handled {
		t.Fatalf("resolveRouteOrBuiltin = (%v, %v)", handled, err)
	}
	delta, _, _, handled, err := p.applyEnrichers(ctx2, inv, prefs, tagRoute)
	if err != nil || handled || delta.RouteOverride != "todo" {
		t.Fatalf("applyEnrichers = (%+v, %v, %v)", delta, handled, err)
	}
	if delta.RouteOverride != "" && len(chainStart) == 1 && chainStart[0] == "" {
		chainStart = []string{delta.RouteOverride}
	}
	_, chain, err := p.resolveChain(ctx2, chainStart)
	if err != nil {
		t.Fatalf("resolveChain err = %v", err)
	}
	if want := []string{"todo", "g", "gemini/gemini-2.5-flash"}; !slices.Equal(chain, want) {
		t.Fatalf("chain = %v, want %v", chain, want)
	}
}

func TestPipelineLimiterOptionsAndVersusImagesAndEvalInvariants(t *testing.T) {
	ctx := t.Context()
	kv := newFakeKV()
	_ = kv.Set(ctx, store.AliasKey("g"), "gemini/gemini-2.5-flash")
	_ = kv.Set(ctx, store.AliasKey("img"), "gemini/gemini-nano-banana-3")
	_ = kv.Set(ctx, store.AliasKey("c"), "anthropic/claude-sonnet-4")

	t.Run("LimiterMaxInFlight and LimiterMaxWait shed excess concurrency", func(t *testing.T) {
		started := make(chan struct{})
		release := make(chan struct{})
		gem := &blockingOnceGemini{started: started, release: release}
		p := New(Options{
			Deps:               &command.Deps{KV: kv},
			KV:                 kv,
			Gemini:             gem,
			LimiterMaxInFlight: 1,
			LimiterMaxWait:     10 * time.Millisecond,
		})
		defer func() {
			p.Close()
			p.Wait()
		}()

		errCh := make(chan error, 1)
		go func() {
			_, e := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "/g first"})
			errCh <- e
		}()
		<-started

		_, err := p.Handle(ctx, model.Request{QQ: "u2", Group: "g1", Msg: "/g second"})
		close(release)
		if firstErr := <-errCh; firstErr != nil {
			t.Fatalf("first call err = %v", firstErr)
		}
		if !errors.Is(err, model.ErrRateLimited) {
			t.Fatalf("saturated limiter err = %v, want ErrRateLimited", err)
		}
	})

	t.Run("versus forwards opponent ImageOpts, collects Images, and rejects PostProcess", func(t *testing.T) {
		s3 := &fakeS3{}
		gem := &fakeGemini{
			reply:  "",
			images: []model.ImageFile{{MediaType: "image/png", Data: []byte("img-bytes")}},
		}
		or := &fakeOpenRouter{reply: "or-text"}
		p := New(Options{
			Deps:       &command.Deps{KV: kv},
			KV:         kv,
			MainS3:     s3,
			Gemini:     gem,
			OpenRouter: or,
		})
		defer func() {
			p.Close()
			p.Wait()
		}()

		// Versus + PostProcess (todo ai) returns ErrInvalidInput upfront.
		if _, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "/c#vs:g todo ai 整理任务"}); !errors.Is(err, model.ErrInvalidInput) {
			t.Fatalf("versus + PostProcess err = %v, want ErrInvalidInput", err)
		}

		// Versus with Gemini image opponent forwards ImageOpts and surfaces ImagesResponse.
		resp, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "/c#vs:img#ratio:16:9#size:2K draw"})
		if err != nil {
			t.Fatalf("versus with image opponent err = %v", err)
		}
		imgResp, ok := resp.(model.ImagesResponse)
		if !ok || len(imgResp.URLs) != 1 || !strings.Contains(imgResp.Text, "[生成 1 张图片]") {
			t.Fatalf("versus ImagesResponse = %#v", resp)
		}
		if gem.lastReq.Image == nil || gem.lastReq.Image.AspectRatio != "16:9" || gem.lastReq.Image.ImageSize != "2K" {
			t.Fatalf("opponent ImageOpts not forwarded: %+v", gem.lastReq.Image)
		}
	})

	t.Run("S3 failure skips usage/context, image-only skips orphan turn, #memo prepends ImagesResponse.Text", func(t *testing.T) {
		localKV := newFakeKV()
		_ = localKV.Set(ctx, store.AliasKey("img"), "gemini/gemini-nano-banana-3")

		// S3 failure -> no RecordUsage and no ContextKey saved.
		pFailS3 := New(Options{
			Deps:   &command.Deps{KV: localKV},
			KV:     localKV,
			Gemini: &fakeGemini{reply: "", images: []model.ImageFile{{MediaType: "image/png", Data: []byte("png")}}},
		})
		defer func() {
			pFailS3.Close()
			pFailS3.Wait()
		}()
		if _, err := pFailS3.Handle(ctx, model.Request{QQ: "u1", Group: "g-s3", Msg: "/img<5> draw"}); !errors.Is(err, store.ErrS3NotConfigured) {
			t.Fatalf("expected ErrS3NotConfigured, got %v", err)
		}
		if localKV.recordUsageCalls.Load() != 0 {
			t.Fatal("RecordUsage ran despite S3 upload failure")
		}
		if turns, _ := localKV.LRange(ctx, store.ContextKey("u1", "g-s3"), 0, -1); len(turns) != 0 {
			t.Fatalf("context saved despite S3 upload failure: %v", turns)
		}

		// Successful image-only reply with #memo -> no orphan user-only turn saved, #memo link prepended to ImagesResponse.Text.
		s3 := &fakeS3{}
		memosSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"name":"memos/imgmemo"}`))
		}))
		defer memosSrv.Close()

		pOK := New(Options{
			Deps:   &command.Deps{KV: localKV},
			KV:     localKV,
			MainS3: s3,
			Memos:  memos.NewClient(memosSrv.URL, "tok", memosSrv.Client()),
			Gemini: &fakeGemini{reply: "", images: []model.ImageFile{{MediaType: "image/png", Data: []byte("png")}}},
		})
		defer func() {
			pOK.Close()
			pOK.Wait()
		}()
		resp, err := pOK.Handle(ctx, model.Request{QQ: "u1", Group: "g-imgonly", Msg: "/img#memo<5> draw"})
		if err != nil {
			t.Fatalf("Handle image-only #memo err = %v", err)
		}
		imgResp, ok := resp.(model.ImagesResponse)
		if !ok || !strings.HasPrefix(imgResp.Text, "📝 "+memosSrv.URL+"/memos/imgmemo") {
			t.Fatalf("expected #memo prefix in ImagesResponse.Text, got %#v", resp)
		}
		if turns, _ := localKV.LRange(ctx, store.ContextKey("u1", "g-imgonly"), 0, -1); len(turns) != 0 {
			t.Fatalf("expected no orphan user-only turn on image-only reply, got %v", turns)
		}
	})

	t.Run("aborted handoff before postProcessCore commits no side effects", func(t *testing.T) {
		localKV := newFakeKV()
		s3 := &fakeS3{}
		p := New(Options{
			Deps:   &command.Deps{KV: localKV},
			KV:     localKV,
			MainS3: s3,
			Gemini: &fakeGemini{reply: "ok", images: []model.ImageFile{{MediaType: "image/png", Data: []byte("png")}}},
		})
		defer func() {
			p.Close()
			p.Wait()
		}()

		genCtx, cancelGen := context.WithCancel(ctx)
		cancelGen()
		h := newRaceHandoff()
		h.abortGeneration()

		_, _, err := p.respond(genCtx, ctx, h, ResolvedAIPlan{
			QQ:           "u1",
			Group:        "g-abort",
			Target:       provider.GeminiTarget{Raw: "gemini/gemini-2.5-flash", Model: "gemini-2.5-flash"},
			TurnMessages: []model.Message{{Role: model.RoleUser, Parts: []model.Part{model.TextPart{Text: "hi"}}}},
		})
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("aborted respond err = %v, want context.Canceled", err)
		}
		if localKV.recordUsageCalls.Load() != 0 {
			t.Fatal("aborted handoff committed RecordUsage")
		}
		if len(s3.saved) != 0 {
			t.Fatal("aborted handoff uploaded S3 objects")
		}
	})
}

type blockingOnceGemini struct {
	started chan struct{}
	release chan struct{}
	once    sync.Once
}

func (b *blockingOnceGemini) Generate(_ context.Context, req provider.GeminiRequest) (provider.GenerateResult, error) {
	b.once.Do(func() { close(b.started) })
	<-b.release
	return provider.GenerateResult{Text: "ok", ModelID: req.Target.Model}, nil
}
