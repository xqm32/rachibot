package pipeline

import (
	"context"
	"encoding/json"
	"errors"
	"maps"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/command"
	"github.com/xqm32/rachibot/internal/memos"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/provider"
	"go.opentelemetry.io/otel"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	"go.opentelemetry.io/otel/sdk/trace/tracetest"
)

type fakeKV struct {
	mu     sync.Mutex
	kv     map[string]string
	lists  map[string][]string
	hashes map[string]map[string]string
}

func newFakeKV() *fakeKV {
	return &fakeKV{
		kv:     make(map[string]string),
		lists:  make(map[string][]string),
		hashes: make(map[string]map[string]string),
	}
}

func (f *fakeKV) Exists(_ context.Context, key string) (bool, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	_, ok := f.kv[key]
	return ok, nil
}

func (f *fakeKV) Get(_ context.Context, key string) (string, bool, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	v, ok := f.kv[key]
	return v, ok, nil
}

func (f *fakeKV) Set(_ context.Context, key, value string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.kv[key] = value
	return nil
}

func (f *fakeKV) SetEX(_ context.Context, key, value string, _ time.Duration) error {
	return f.Set(context.Background(), key, value)
}

func (f *fakeKV) Expire(_ context.Context, _ string, _ time.Duration) error {
	return nil
}

func (f *fakeKV) Del(_ context.Context, key string) (int64, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	var n int64
	if _, ok := f.kv[key]; ok {
		delete(f.kv, key)
		n++
	}
	if _, ok := f.lists[key]; ok {
		delete(f.lists, key)
		n++
	}
	if _, ok := f.hashes[key]; ok {
		delete(f.hashes, key)
		n++
	}
	return n, nil
}

func (f *fakeKV) RPush(_ context.Context, key string, values ...string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.lists[key] = append(f.lists[key], values...)
	return nil
}

func (f *fakeKV) LRange(_ context.Context, key string, start, stop int64) ([]string, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	list := f.lists[key]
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

func (f *fakeKV) LTrim(_ context.Context, key string, start, stop int64) error {
	sub, _ := f.LRange(context.Background(), key, start, stop)
	f.mu.Lock()
	defer f.mu.Unlock()
	f.lists[key] = sub
	return nil
}

func (f *fakeKV) HGet(_ context.Context, key, field string) (string, bool, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	h, ok := f.hashes[key]
	if !ok {
		return "", false, nil
	}
	v, ok := h[field]
	return v, ok, nil
}

func (f *fakeKV) HSet(_ context.Context, key, field, value string) (int64, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.hashes[key] == nil {
		f.hashes[key] = make(map[string]string)
	}
	var added int64
	if _, exists := f.hashes[key][field]; !exists {
		added = 1
	}
	f.hashes[key][field] = value
	return added, nil
}

func (f *fakeKV) HGetAll(_ context.Context, key string) (map[string]string, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	out := make(map[string]string)
	maps.Copy(out, f.hashes[key])
	return out, nil
}

func (f *fakeKV) MGet(_ context.Context, keys ...string) ([]string, []bool, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	vals := make([]string, len(keys))
	found := make([]bool, len(keys))
	for i, k := range keys {
		vals[i], found[i] = f.kv[k]
	}
	return vals, found, nil
}

func (f *fakeKV) AppendCappedList(ctx context.Context, key string, maxLen int64, _ time.Duration, values ...string) error {
	if err := f.RPush(ctx, key, values...); err != nil {
		return err
	}
	if maxLen > 0 {
		return f.LTrim(ctx, key, -maxLen, -1)
	}
	return nil
}

type fakeProvider struct {
	name    string
	delay   time.Duration
	lastReq provider.GenerateRequest
	reply   string
	images  []model.ImageFile
}

func (p *fakeProvider) Generate(ctx context.Context, req provider.GenerateRequest) (provider.GenerateResult, error) {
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
		Images:  p.images,
		ModelID: p.name + ":" + req.Model,
		Usage:   map[string]any{"total": 42},
		Messages: []model.Message{
			{Role: "assistant", Parts: []model.Part{{Type: "text", Text: p.reply}}},
		},
	}, nil
}

type fakeS3 struct {
	mu    sync.Mutex
	saved map[string]string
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

func (d *fakeDecider) Decide(_ context.Context, modelID, state, questionsYAML, _ string) (provider.GenerateResult, error) {
	d.lastModel = modelID
	d.lastState = state
	d.lastYAML = questionsYAML
	return provider.GenerateResult{
		Text:    "ok: true\n",
		ModelID: modelID,
		Usage:   map[string]any{"decisions": 1},
	}, nil
}

func TestPipelineCommandsAndRouting(t *testing.T) {
	kv := newFakeKV()
	gem := &fakeProvider{name: "gemini", reply: "gem-reply"}
	or := &fakeProvider{name: "openrouter", reply: "or-reply"}
	oc := &fakeProvider{name: "opencode", reply: "oc-reply"}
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

	// ping & echo & http.cat
	r, err := p.Handle(ctx, model.Request{Msg: "ping"})
	if err != nil || r.Body != "pong" {
		t.Fatalf("ping = (%+v, %v)", r, err)
	}
	r, err = p.Handle(ctx, model.Request{Msg: "404"})
	if err != nil || r.Body != "https://http.cat/404.jpg" {
		t.Fatalf("404 = (%+v, %v)", r, err)
	}

	// set/get & alias chain resolution (including leading-slash tolerance)
	if _, err := p.Handle(ctx, model.Request{QQ: "u1", Msg: "set /neon gemini/gemini-4-neon$xhigh"}); err != nil {
		t.Fatal(err)
	}
	if _, err := p.Handle(ctx, model.Request{QQ: "u1", Msg: "set /g /neon"}); err != nil {
		t.Fatal(err)
	}
	r, err = p.Handle(ctx, model.Request{QQ: "u1", Msg: "/g chain"})
	if err != nil || r.Body != "/g -> /neon -> /gemini/gemini-4-neon$xhigh" {
		t.Fatalf("chain = (%q, %v)", r.Body, err)
	}

	// #tag instruction & gemini routing
	if _, err := p.Handle(ctx, model.Request{QQ: "u1", Msg: "set #concise be brief"}); err != nil {
		t.Fatal(err)
	}
	r, err = p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "/g#concise hello"})
	if err != nil || r.Body != "gem-reply" {
		t.Fatalf("gemini = (%+v, %v)", r, err)
	}
	if gem.lastReq.Model != "gemini-4-neon" || gem.lastReq.Variant != "xhigh" {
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
	if err != nil || r.Body != "gem-reply" {
		t.Fatalf("multi-tag = (%+v, %v)", r, err)
	}
	if len(gem.lastReq.Instructions) != 2 || gem.lastReq.Instructions[0] != "inst-1" || gem.lastReq.Instructions[1] != "inst-2" {
		t.Fatalf("instructions order = %v, want [inst-1 inst-2]", gem.lastReq.Instructions)
	}

	// image data URL passed through to Gemini
	const dataImg = "data:image/png;base64,iVBORw0KGgo="
	r, err = p.Handle(ctx, model.Request{QQ: "u1", Group: "g-img", Msg: "/g describe", Image: dataImg})
	if err != nil || r.Body != "gem-reply" {
		t.Fatalf("gemini data image = (%+v, %v)", r, err)
	}
	var gotImageURL string
	for _, msg := range gem.lastReq.Messages {
		for _, part := range msg.Parts {
			if part.Type == "file" {
				gotImageURL = part.URL
			}
		}
	}
	if gotImageURL != dataImg {
		t.Fatalf("gemini image part URL = %q, want %q", gotImageURL, dataImg)
	}

	// context & usage & clear (including bare clear/context without default / alias)
	r, err = p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "/g> follow up"})
	if err != nil || len(gem.lastReq.Messages) != 5 {
		t.Fatalf("context messages len = %d, err = %v", len(gem.lastReq.Messages), err)
	}
	r, err = p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "usage"})
	if err != nil || !strings.Contains(r.Body, "modelId: gemini:gemini-4-neon") {
		t.Fatalf("usage = (%q, %v)", r.Body, err)
	}
	if r, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "context"}); err != nil || !strings.Contains(r.Body, "🤔") {
		t.Fatalf("bare context = (%+v, %v)", r, err)
	}
	if _, err := p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: "clear"}); err != nil {
		t.Fatal(err)
	}

	// explicit /model skips utility short-circuits & preserves markdown/html/quotes
	for _, msg := range []string{"/g ping", "/g 404", "/g # Heading", "/g <div>hi</div>", "/g > quote", "/g# clear"} {
		r, err = p.Handle(ctx, model.Request{QQ: "u1", Group: "g1", Msg: msg})
		if err != nil || r.Body != "gem-reply" {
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
	if err != nil || r.Body != "ok: true\n" || dec.lastModel != "openai/gpt-5" {
		t.Fatalf("jev = (%+v, %v, dec=%+v)", r, err, dec)
	}

	// opencode routing
	r, err = p.Handle(ctx, model.Request{QQ: "u1", Ref: "ctx", Msg: "/opencode/anthropic/claude/high do it"})
	if err != nil || r.Body != "oc-reply" || oc.lastReq.RawRef != "ctx" || oc.lastReq.RawMsg != "do it" {
		t.Fatalf("opencode = (%+v, %v, req=%+v)", r, err, oc.lastReq)
	}

	// agent routing
	r, err = p.Handle(ctx, model.Request{QQ: "u1", Msg: "/agent/openai/gpt-5@openai$high search"})
	if err != nil || !or.lastReq.AgentMode || or.lastReq.Provider != "openai" {
		t.Fatalf("agent = (%+v, %v, req=%+v)", r, err, or.lastReq)
	}

	// cycle guard (>42)
	_ = kv.Set(ctx, "key:/loop", "loop")
	_, err = p.Handle(ctx, model.Request{Msg: "/loop hi"})
	if !errors.Is(err, model.ErrInvalidInput) {
		t.Fatalf("expected ErrInvalidInput cycle error, got %v", err)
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

	slowOR := &fakeProvider{
		name:  "openrouter",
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
	// Cancel caller HTTP context right after 15ms timeout fallback returns to verify detachment.
	cancel()

	wantURL := memosSrv.URL + "/memos/slow1"
	if resp.Body != wantURL {
		t.Fatalf("fallback Body = %q, want %q", resp.Body, wantURL)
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

type panicProvider struct{}

func (panicProvider) Name() string { return "panic" }
func (panicProvider) Generate(context.Context, provider.GenerateRequest) (provider.GenerateResult, error) {
	panic("boom")
}

func TestPipelinePanicRecovery(t *testing.T) {
	kv := newFakeKV()
	p := New(Options{
		Deps:       &command.Deps{KV: kv},
		KV:         kv,
		OpenRouter: panicProvider{},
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
		OpenRouter: &fakeProvider{name: "or", reply: "traced ok"},
		Tracer:     tp.Tracer("rachibot/pipeline"),
	})
	resp, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "/openai/gpt-5 hi"})
	if err != nil || resp.Body != "traced ok" {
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
		"pipeline.load_instructions",
		"pipeline.respond",
		"pipeline.post_process",
	} {
		if !gotNames[want] {
			t.Fatalf("missing expected span %q; got %v", want, gotNames)
		}
	}
}

func TestSanitizeHistoryAndRetryWithBackoff(t *testing.T) {
	bigDataURL := "data:image/png;base64," + strings.Repeat("A", maxHistoryDataURLLen+10)
	msgs := []model.Message{
		{
			Role: "user",
			Parts: []model.Part{
				{Type: "file", MediaType: "image", URL: bigDataURL},
				{Type: "file", MediaType: "image", URL: "https://example.com/a.png"},
				{Type: "text", Text: "hi"},
			},
		},
	}
	got := sanitizeHistoryMessages(msgs)
	if got[0].Parts[0].Type != "text" || got[0].Parts[0].Text != "[image omitted from history]" {
		t.Fatalf("oversized data URL not sanitized: %+v", got[0].Parts[0])
	}
	if got[0].Parts[1].URL != "https://example.com/a.png" || got[0].Parts[2].Text != "hi" {
		t.Fatalf("other parts modified unexpectedly: %+v", got[0].Parts)
	}

	attempts := 0
	err := retryWithBackoff(t.Context(), 3, time.Millisecond, func() error {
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

func TestPipelineDomainErrors(t *testing.T) {
	kv := newFakeKV()
	p := New(Options{
		Deps: &command.Deps{KV: kv},
		KV:   kv,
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
}

func TestPipelineGeminiImageLabelsAndMultiUpload(t *testing.T) {
	kv := newFakeKV()
	s3 := &fakeS3{}
	var mu sync.Mutex
	var patchedMemo string
	memosSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/api/memos":
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"name":"memos/img1"}`))
		case r.Method == http.MethodPatch && r.URL.Path == "/api/memos/img1":
			var body struct {
				Content string `json:"content"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			mu.Lock()
			patchedMemo = body.Content
			mu.Unlock()
			w.WriteHeader(http.StatusOK)
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer memosSrv.Close()

	gem := &fakeProvider{
		name:  "gemini",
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
	if gem.lastReq.Image == nil ||
		gem.lastReq.Image.AspectRatio != "16:9" ||
		gem.lastReq.Image.ImageSize != "2K" ||
		gem.lastReq.Image.Background != "transparent" ||
		gem.lastReq.Image.Task != "svg" ||
		!gem.lastReq.Image.Search {
		t.Fatalf("unexpected ImageOptions forwarded to Gemini: %+v", gem.lastReq.Image)
	}
	if resp.Images != 2 {
		t.Fatalf("resp.Images = %d, want 2", resp.Images)
	}
	urls := strings.Split(resp.Body, "\n")
	if len(urls) != 2 || !strings.HasSuffix(urls[0], ".png") || !strings.HasSuffix(urls[1], ".svg") {
		t.Fatalf("unexpected image URLs: %q", resp.Body)
	}
	mu.Lock()
	defer mu.Unlock()
	if !strings.Contains(patchedMemo, urls[0]) || !strings.Contains(patchedMemo, "generated two layers") {
		t.Fatalf("unexpected memo patch: %q", patchedMemo)
	}
}

type failingProvider struct{ err error }

func (f failingProvider) Generate(context.Context, provider.GenerateRequest) (provider.GenerateResult, error) {
	return provider.GenerateResult{}, f.err
}

func TestPipelineGenerationErrorPatchesMemo(t *testing.T) {
	kv := newFakeKV()
	var mu sync.Mutex
	var patchedContent string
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
		OpenRouter: failingProvider{err: errors.New("upstream rate limit")},
	})

	_, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "g1", Msg: "/openai/gpt-5 fail me"})
	if err == nil || !strings.Contains(err.Error(), "upstream rate limit") {
		t.Fatalf("Handle err = %v, want upstream rate limit", err)
	}
	p.Wait()

	mu.Lock()
	defer mu.Unlock()
	if patchedContent != "❌ upstream rate limit" {
		t.Fatalf("patchedContent = %q, want %q", patchedContent, "❌ upstream rate limit")
	}
}
