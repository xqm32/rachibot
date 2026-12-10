package command

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
)

type memKV struct {
	mu     sync.Mutex
	kv     map[string]string
	lists  map[string][]string
	hashes map[string]map[string]string
}

func newMemKV() *memKV {
	return &memKV{
		kv:     make(map[string]string),
		lists:  make(map[string][]string),
		hashes: make(map[string]map[string]string),
	}
}

func (m *memKV) Get(_ context.Context, key store.ScalarKey) (string, bool, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	v, ok := m.kv[key.String()]
	return v, ok, nil
}
func (m *memKV) MGet(_ context.Context, keys ...store.ScalarKey) ([]string, []bool, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	vals := make([]string, len(keys))
	found := make([]bool, len(keys))
	for i, k := range keys {
		vals[i], found[i] = m.kv[k.String()]
	}
	return vals, found, nil
}
func (m *memKV) Set(_ context.Context, key store.ScalarKey, value string) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.kv[key.String()] = value
	return nil
}
func (m *memKV) SetEX(_ context.Context, key store.ScalarKey, value string, _ time.Duration) error {
	return m.Set(context.Background(), key, value)
}
func (m *memKV) Expire(_ context.Context, _ store.RedisKey, _ time.Duration) error {
	return nil
}
func (m *memKV) UpdateScalar(
	_ context.Context,
	key store.ScalarKey,
	_ time.Duration,
	fn func(cur string, exists bool) (string, store.ScalarOp, error),
) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	raw := key.String()
	cur, ok := m.kv[raw]
	next, op, err := fn(cur, ok)
	if err != nil {
		return err
	}
	switch op {
	case store.OpKeep:
	case store.OpWrite:
		m.kv[raw] = next
	case store.OpDelete:
		delete(m.kv, raw)
	}
	return nil
}
func (m *memKV) Del(_ context.Context, key store.RedisKey) (int64, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	raw := key.String()
	delete(m.kv, raw)
	delete(m.lists, raw)
	delete(m.hashes, raw)
	return 1, nil
}
func (m *memKV) AppendCappedList(_ context.Context, key store.ListKey, maxLen int64, _ time.Duration, values ...string) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	raw := key.String()
	m.lists[raw] = append(m.lists[raw], values...)
	if maxLen > 0 && int64(len(m.lists[raw])) > maxLen {
		m.lists[raw] = m.lists[raw][int64(len(m.lists[raw]))-maxLen:]
	}
	return nil
}
func (m *memKV) ReplaceCappedList(_ context.Context, key store.ListKey, maxLen int64, _ time.Duration, values ...string) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	raw := key.String()
	delete(m.lists, raw)
	if len(values) == 0 {
		return nil
	}
	m.lists[raw] = append([]string(nil), values...)
	if maxLen > 0 && int64(len(m.lists[raw])) > maxLen {
		m.lists[raw] = m.lists[raw][int64(len(m.lists[raw]))-maxLen:]
	}
	return nil
}
func (m *memKV) LRange(_ context.Context, key store.ListKey, _, _ int64) ([]string, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	out := make([]string, len(m.lists[key.String()]))
	copy(out, m.lists[key.String()])
	return out, nil
}
func (m *memKV) TTL(_ context.Context, _ store.RedisKey) (time.Duration, error) {
	return -1, nil
}
func (m *memKV) Scan(_ context.Context, match string, _ int64) ([]string, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	prefix, hasStar := strings.CutSuffix(match, "*")
	var out []string
	for k := range m.kv {
		if !hasStar && k == match || hasStar && strings.HasPrefix(k, prefix) {
			out = append(out, k)
		}
	}
	for k := range m.lists {
		if !hasStar && k == match || hasStar && strings.HasPrefix(k, prefix) {
			out = append(out, k)
		}
	}
	for k := range m.hashes {
		if !hasStar && k == match || hasStar && strings.HasPrefix(k, prefix) {
			out = append(out, k)
		}
	}
	return out, nil
}
func (m *memKV) HGet(_ context.Context, key store.HashKey, field string) (string, bool, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	v, ok := m.hashes[key.String()][field]
	return v, ok, nil
}
func (m *memKV) HSet(_ context.Context, key store.HashKey, field, value string) (int64, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	raw := key.String()
	if m.hashes[raw] == nil {
		m.hashes[raw] = make(map[string]string)
	}
	m.hashes[raw][field] = value
	return 1, nil
}
func (m *memKV) HGetAll(_ context.Context, key store.HashKey) (map[string]string, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	out := make(map[string]string, len(m.hashes[key.String()]))
	maps.Copy(out, m.hashes[key.String()])
	return out, nil
}
func (m *memKV) HDel(_ context.Context, key store.HashKey, fields ...string) (int64, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	h := m.hashes[key.String()]
	var n int64
	for _, f := range fields {
		if _, ok := h[f]; ok {
			delete(h, f)
			n++
		}
	}
	return n, nil
}
func (m *memKV) HIncrBy(_ context.Context, key store.HashKey, field string, incr int64) (int64, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	raw := key.String()
	if m.hashes[raw] == nil {
		m.hashes[raw] = make(map[string]string)
	}
	cur, _ := strconv.ParseInt(m.hashes[raw][field], 10, 64)
	next := cur + incr
	m.hashes[raw][field] = strconv.FormatInt(next, 10)
	return next, nil
}
func (m *memKV) RecordUsage(_ context.Context, key store.HashKey, lastJSON string, inTok, outTok int64, _ time.Duration) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	raw := key.String()
	if m.hashes[raw] == nil {
		m.hashes[raw] = make(map[string]string)
	}
	m.hashes[raw]["last"] = lastJSON
	inc := func(field string, delta int64) {
		cur, _ := strconv.ParseInt(m.hashes[raw][field], 10, 64)
		m.hashes[raw][field] = strconv.FormatInt(cur+delta, 10)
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

type fakeORMeta struct{}

func (fakeORMeta) ListModels(context.Context) ([]model.CatalogEntry, error) {
	return []model.CatalogEntry{
		{ID: "google/gemini-2.5-pro", PromptPrice: "0.00000125", CompletionPrice: "0.00001"},
		{ID: "openai/gpt-5", PromptPrice: "0.000002", CompletionPrice: "0.000008"},
	}, nil
}

func (fakeORMeta) GetCredits(context.Context) (float64, float64, error) {
	return 25.5, 5.25, nil
}

func TestShortCircuitCommands(t *testing.T) {
	ctx := context.Background()
	kv := newMemKV()
	d := &Deps{
		KV:         kv,
		OpenRouter: fakeORMeta{},
		BalanceFn:  func() (string, error) { return "123.45", nil },
	}

	run := func(req model.Request) (model.Response, bool, error) {
		inv, err := dsl.Parse(req)
		if err != nil {
			t.Fatalf("Parse error: %v", err)
		}
		return RunShortCircuit(ctx, d, inv)
	}

	// tags & labels (including empty state)
	r, ok, err := run(model.Request{Msg: "#a#k:1#k:2 labels"})
	if err != nil || !ok || model.ResponseText(r) != "a\nk: 1, 2" {
		t.Fatalf("labels = (%+v, %v, %v)", r, ok, err)
	}
	r, ok, err = run(model.Request{Msg: "#a#k:1 tags"})
	if err != nil || !ok || model.ResponseText(r) != "a, k" {
		t.Fatalf("tags = (%+v, %v, %v)", r, ok, err)
	}
	r, ok, err = run(model.Request{Msg: "tags"})
	if err != nil || !ok || !strings.Contains(model.ResponseText(r), "未携带任何标签") {
		t.Fatalf("empty tags = (%+v, %v, %v)", r, ok, err)
	}
	r, ok, err = run(model.Request{Msg: "labels"})
	if err != nil || !ok || !strings.Contains(model.ResponseText(r), "未携带任何标签") {
		t.Fatalf("empty labels = (%+v, %v, %v)", r, ok, err)
	}

	// set English prose guard must not hijack natural English sentences
	for _, prose := range []string{"set a timer for 5 minutes", "set up a local server", "set it to 10"} {
		if _, handled, err := run(model.Request{QQ: "u1", Msg: prose}); err != nil || handled {
			t.Fatalf("natural English %q should not match set: handled=%v err=%v", prose, handled, err)
		}
	}

	// set, get, get history
	if _, _, err := run(model.Request{QQ: "u1", Msg: "set foo bar"}); err != nil {
		t.Fatal(err)
	}
	r, ok, err = run(model.Request{Msg: "get foo"})
	if err != nil || !ok || model.ResponseText(r) != "bar" {
		t.Fatalf("get = (%+v, %v, %v)", r, ok, err)
	}
	r, ok, err = run(model.Request{Msg: "get history foo"})
	if err != nil || !ok || !strings.Contains(model.ResponseText(r), "✍️ u1") {
		t.Fatalf("get history = (%+v, %v, %v)", r, ok, err)
	}

	// explicit args take priority over Ref; empty args fall back to Ref
	if _, _, err := run(model.Request{QQ: "u1", Msg: "set foo explicit", Ref: "from-ref"}); err != nil {
		t.Fatal(err)
	}
	r, ok, err = run(model.Request{Msg: "get foo", Ref: "missing-ref-key"})
	if err != nil || !ok || model.ResponseText(r) != "explicit" {
		t.Fatalf("get explicit priority = (%+v, %v, %v)", r, ok, err)
	}
	r, ok, err = run(model.Request{Msg: "get", Ref: "foo"})
	if err != nil || !ok || model.ResponseText(r) != "explicit" {
		t.Fatalf("get ref fallback = (%+v, %v, %v)", r, ok, err)
	}
	r, ok, err = run(model.Request{Msg: "get history foo", Ref: "missing-ref-key"})
	if err != nil || !ok || !strings.Contains(model.ResponseText(r), "explicit") {
		t.Fatalf("get history explicit priority = (%+v, %v, %v)", r, ok, err)
	}

	// list models & credits & aliyun balance
	r, ok, err = run(model.Request{Msg: "#price list models gemini"})
	if err != nil || !ok || !strings.Contains(model.ResponseText(r), "google/gemini-2.5-pro") || !strings.Contains(model.ResponseText(r), "$1.25/M") {
		t.Fatalf("list models = (%+v, %v, %v)", r, ok, err)
	}
	r, ok, err = run(model.Request{Msg: "credits"})
	if err != nil || !ok || !strings.Contains(model.ResponseText(r), "$20.25") {
		t.Fatalf("credits = (%+v, %v, %v)", r, ok, err)
	}
	r, ok, err = run(model.Request{Msg: "ly"})
	if err != nil || !ok || model.ResponseText(r) != "123.45" {
		t.Fatalf("ly = (%+v, %v, %v)", r, ok, err)
	}

	// echo variants
	r, ok, err = run(model.Request{Msg: "#ref echo ignored", Ref: "quoted"})
	if err != nil || !ok || model.ResponseText(r) != "quoted" {
		t.Fatalf("echo #ref = (%+v, %v, %v)", r, ok, err)
	}

	// features enable/disable/reset
	r, _, err = run(model.Request{QQ: "u1", Group: "g1", Msg: "enable context"})
	if err != nil || model.ResponseText(r) != "✅ 已开启 context" {
		t.Fatalf("enable context = (%+v, %v)", r, err)
	}
	if _, _, err := run(model.Request{QQ: "u1", Group: "g1", Msg: "enable unknown_flag"}); err == nil {
		t.Fatal("expected unknown feature name to fail")
	}
	r, _, err = run(model.Request{QQ: "u1", Group: "g1", Msg: "features"})
	if err != nil || model.ResponseText(r) != "context: true" {
		t.Fatalf("features = (%+v, %v)", r, err)
	}

	// rooms using httptest
	roomSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_, _ = w.Write([]byte(`[{"id":7,"players":[{"name":"Alice"},{"name":"Bob"}]}]`))
	}))
	defer roomSrv.Close()
	d.HTTPClient = roomSrv.Client()
	d.PublicHTTPClient = roomSrv.Client()
	_ = kv.Set(ctx, store.Key("$urls"), "S1: "+roomSrv.URL)
	_ = kv.Set(ctx, store.Key("#announcement"), "🈚️")
	r, ok, err = run(model.Request{Msg: "rooms"})
	if err != nil || !ok || !strings.Contains(model.ResponseText(r), "0007 👉 Alice 🆚 Bob") {
		t.Fatalf("rooms = (%+v, %v, %v)", r, ok, err)
	}
}

func TestWordBoundariesAndModelSkip(t *testing.T) {
	ctx := context.Background()
	d := &Deps{KV: newMemKV()}

	// Word boundaries: normal English words starting with command names must not match.
	for _, msg := range []string{
		"setup a Go server",
		"getting started with Redis",
		"login page broken",
		"memory leak analysis",
		"compiler error",
		"echoing",
		"enablement",
		"disabled",
	} {
		inv, err := dsl.Parse(model.Request{Msg: msg})
		if err != nil {
			t.Fatalf("Parse(%q): %v", msg, err)
		}
		if _, handled, err := RunShortCircuit(ctx, d, inv); err != nil || handled {
			t.Fatalf("RunShortCircuit(%q) = (handled=%v, err=%v), want (false, nil)", msg, handled, err)
		}
	}

	// Explicit /model skips pure utility short-circuit commands.
	for _, msg := range []string{"/g ping", "/g set a b", "/g rooms", "/g credits"} {
		inv, err := dsl.Parse(model.Request{Msg: msg})
		if err != nil {
			t.Fatalf("Parse(%q): %v", msg, err)
		}
		if _, handled, err := RunShortCircuit(ctx, d, inv); err != nil || handled {
			t.Fatalf("RunShortCircuit(%q) = (handled=%v, err=%v), want (false, nil)", msg, handled, err)
		}
	}

	// Stage 2 enrichers also respect word boundaries (helpful, lollipop).
	for _, msg := range []string{"/g helpful tips", "/g lollipop"} {
		inv, err := dsl.Parse(model.Request{Msg: msg})
		if err != nil {
			t.Fatalf("Parse(%q): %v", msg, err)
		}
		outcome, err := RunEnrichers(ctx, d, inv)
		if err != nil {
			t.Fatalf("RunEnrichers(%q) error = %v", msg, err)
		}
		cont, ok := outcome.(ContinueOutcome)
		if !ok || len(cont.Delta.Parts) != 0 {
			t.Fatalf("RunEnrichers(%q) = %#v, want empty ContinueOutcome", msg, outcome)
		}
	}
}

func TestMemoArgPriorityOverRef(t *testing.T) {
	var created string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodPost && r.URL.Path == "/api/memos" {
			_, _ = w.Write([]byte(`{"name":"memos/1"}`))
			return
		}
		w.WriteHeader(http.StatusNotFound)
	}))
	defer srv.Close()

	d := &Deps{
		KV:         newMemKV(),
		HTTPClient: srv.Client(),
		Memos:      stubMemoClient{baseURL: srv.URL, onCreate: func(c string) { created = c }},
	}

	inv, _ := dsl.Parse(model.Request{Msg: "memo explicit text", Ref: "quoted text"})
	if _, ok, err := RunShortCircuit(t.Context(), d, inv); err != nil || !ok || created != "explicit text" {
		t.Fatalf("memo explicit = (created=%q, ok=%v, err=%v)", created, ok, err)
	}

	inv, _ = dsl.Parse(model.Request{Msg: "memo", Ref: "quoted text"})
	if _, ok, err := RunShortCircuit(t.Context(), d, inv); err != nil || !ok || created != "quoted text" {
		t.Fatalf("memo ref fallback = (created=%q, ok=%v, err=%v)", created, ok, err)
	}
}

type stubMemoClient struct {
	baseURL  string
	onCreate func(string)
	onGet    func(string) (string, error)
}

func (s stubMemoClient) BaseURL() string            { return s.baseURL }
func (s stubMemoClient) Configured() bool           { return s.baseURL != "" }
func (s stubMemoClient) MemoURL(name string) string { return s.baseURL + "/" + name }
func (s stubMemoClient) Create(_ context.Context, content string) (string, error) {
	if s.onCreate != nil {
		s.onCreate(content)
	}
	return "memos/1", nil
}
func (s stubMemoClient) GetContent(_ context.Context, name string) (string, error) {
	if s.onGet != nil {
		return s.onGet(name)
	}
	return "", nil
}

func TestMemoPollCommand(t *testing.T) {
	ctx := t.Context()

	t.Run("unconfigured or nil Memos returns ErrUnavailable", func(t *testing.T) {
		inv, _ := dsl.Parse(model.Request{Msg: "m", Ref: "https://memos.example.com/memos/123"})
		if _, handled, err := RunShortCircuit(ctx, &Deps{KV: newMemKV()}, inv); !handled || !errors.Is(err, model.ErrUnavailable) {
			t.Fatalf("nil Memos = (handled=%v, err=%v), want ErrUnavailable", handled, err)
		}
	})

	t.Run("missing or invalid Memos Ref returns ErrInvalidInput", func(t *testing.T) {
		d := &Deps{
			KV:    newMemKV(),
			Memos: stubMemoClient{baseURL: "https://memos.example.com"},
		}
		for _, ref := range []string{"", "https://other.example.com/memos/123", "https://memos.example.com/notes/1"} {
			inv, _ := dsl.Parse(model.Request{Msg: "m", Ref: ref})
			if _, handled, err := RunShortCircuit(ctx, d, inv); !handled || !errors.Is(err, model.ErrInvalidInput) {
				t.Fatalf("ref=%q = (handled=%v, err=%v), want ErrInvalidInput", ref, handled, err)
			}
		}
	})

	t.Run("m polls Memos content and #now m returns pending immediately", func(t *testing.T) {
		var gotName string
		d := &Deps{
			KV: newMemKV(),
			Memos: stubMemoClient{
				baseURL: "https://memos.example.com",
				onGet: func(name string) (string, error) {
					gotName = name
					return "final answer", nil
				},
			},
		}
		inv, _ := dsl.Parse(model.Request{Msg: "m", Ref: "https://memos.example.com/memos/abc123"})
		resp, handled, err := RunShortCircuit(ctx, d, inv)
		if err != nil || !handled || gotName != "memos/abc123" || model.ResponseText(resp) != "final answer" {
			t.Fatalf("m = (resp=%q, handled=%v, err=%v, name=%q)", model.ResponseText(resp), handled, err, gotName)
		}

		dNow := &Deps{
			KV: newMemKV(),
			Memos: stubMemoClient{
				baseURL: "https://memos.example.com",
				onGet: func(string) (string, error) {
					return "少女祈祷中...", nil
				},
			},
		}
		nowInv, _ := dsl.Parse(model.Request{Msg: "#now m", Ref: "https://memos.example.com/memos/abc123"})
		resp, handled, err = RunShortCircuit(ctx, dNow, nowInv)
		if err != nil || !handled || model.ResponseText(resp) != "少女祈祷中..." {
			t.Fatalf("#now m = (resp=%q, handled=%v, err=%v)", model.ResponseText(resp), handled, err)
		}
	})
}

func TestClockInjection(t *testing.T) {
	kv := newMemKV()
	fixed := time.Date(2026, time.March, 15, 4, 5, 6, 0, time.UTC) // 12:05:06 in Asia/Shanghai
	d := &Deps{
		KV:    kv,
		Clock: func() time.Time { return fixed },
	}

	inv, err := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "set greeting hello"})
	if err != nil {
		t.Fatal(err)
	}
	if _, handled, err := RunShortCircuit(t.Context(), d, inv); err != nil || !handled {
		t.Fatalf("set = (handled=%v, err=%v)", handled, err)
	}

	histInv, err := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "get history greeting"})
	if err != nil {
		t.Fatal(err)
	}
	r, handled, err := RunShortCircuit(t.Context(), d, histInv)
	if err != nil || !handled {
		t.Fatalf("get history = (handled=%v, err=%v)", handled, err)
	}
	const wantTS = "⏱️ 2026-03-15 12:05:06"
	if !strings.Contains(model.ResponseText(r), wantTS) {
		t.Fatalf("get history body = %q, want timestamp %q", model.ResponseText(r), wantTS)
	}
}

func TestPromptDeltaMonoidLaws(t *testing.T) {
	msgA, msgB, msgC := "m1", "m2", "m3"
	pp1 := fakePostProcessor{tag: "1"}
	pp2 := fakePostProcessor{tag: "2"}
	pp3 := fakePostProcessor{tag: "3"}
	a := PromptDelta{
		Parts:         []model.Part{model.TextPart{Text: "p1"}},
		ExtraTags:     dsl.TagSetFromBare("t1"),
		ConsumedTags:  []string{"c1"},
		RouteOverride: "r1",
		MsgOverride:   &msgA,
		PostProcess:   pp1,
	}
	b := PromptDelta{
		Parts:         []model.Part{model.TextPart{Text: "p2"}},
		ExtraTags:     dsl.TagSetFromBare("t2"),
		RouteOverride: "r2",
		MsgOverride:   &msgB,
		PostProcess:   pp2,
	}
	c := PromptDelta{
		Parts:        []model.Part{model.TextPart{Text: "p3"}},
		ConsumedTags: []string{"c2"},
		MsgOverride:  &msgC,
		PostProcess:  pp3,
	}
	var id PromptDelta

	if !reflect.DeepEqual(id.Merge(a), a) || !reflect.DeepEqual(a.Merge(id), a) {
		t.Fatalf("PromptDelta identity law failed")
	}
	lhs := a.Merge(b).Merge(c)
	rhs := a.Merge(b.Merge(c))
	if !reflect.DeepEqual(lhs, rhs) {
		t.Fatalf("PromptDelta associativity failed:\n lhs=%#v\n rhs=%#v", lhs, rhs)
	}
	if lhs.RouteOverride != "r1" || lhs.effectiveMsg("orig") != "m3" {
		t.Fatalf("unexpected monoid fold semantics: %#v", lhs)
	}
	appliedL, err := lhs.PostProcess.Apply(t.Context(), "x", "m")
	if err != nil || appliedL != "x->1->2->3" {
		t.Fatalf("composed PostProcessor lossless law failed: (%q, %v)", appliedL, err)
	}
}

type fakePostProcessor struct{ tag string }

func (f fakePostProcessor) Apply(_ context.Context, rawText, _ string) (string, error) {
	return rawText + "->" + f.tag, nil
}

func TestNilMemosGuards(t *testing.T) {
	d := &Deps{KV: newMemKV()}

	memoInv, err := dsl.Parse(model.Request{Msg: "memo hello"})
	if err != nil {
		t.Fatal(err)
	}
	if _, handled, err := RunShortCircuit(t.Context(), d, memoInv); !handled || !errors.Is(err, model.ErrUnavailable) {
		t.Fatalf("memo with nil Memos = (handled=%v, err=%v), want ErrUnavailable", handled, err)
	}

	pollInv, err := dsl.Parse(model.Request{Msg: "memo", Ref: "https://memos.example.com/memos/123"})
	if err != nil {
		t.Fatal(err)
	}
	if _, handled, err := RunShortCircuit(t.Context(), d, pollInv); !handled || !errors.Is(err, model.ErrUnavailable) {
		t.Fatalf("memo poll with nil Memos = (handled=%v, err=%v), want ErrUnavailable", handled, err)
	}
}

func TestFetchLinksParameterizedPDFContentType(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "application/pdf; charset=utf-8")
		_, _ = w.Write([]byte("%PDF-1.4"))
	}))
	defer srv.Close()

	d := &Deps{
		KV:               newMemKV(),
		PublicHTTPClient: srv.Client(),
	}
	inv, err := dsl.Parse(model.Request{QQ: "u1", Msg: "#links " + srv.URL + "/paper"})
	if err != nil {
		t.Fatal(err)
	}
	outcome, err := RunEnrichers(t.Context(), d, inv)
	if err != nil {
		t.Fatalf("RunEnrichers error: %v", err)
	}
	er := outcome.(ContinueOutcome).Delta
	if len(er.Parts) != 1 {
		t.Fatalf("expected 1 part, got %d", len(er.Parts))
	}
	fp, ok := er.Parts[0].(model.FilePart)
	if !ok || fp.MediaType != "application/pdf" || fp.URL != srv.URL+"/paper" {
		t.Fatalf("unexpected link part: %#v", er.Parts[0])
	}
}

func TestUsageErrorFormat(t *testing.T) {
	errZh := usageErrorLocale(i18n.Zh, "/x set <键名> <内容>", "/x set /g gemini/gemini-2.5-pro", "支持回复消息")
	if !strings.Contains(errZh.Error(), "💡 用法：/x set <键名> <内容>") ||
		!strings.Contains(errZh.Error(), "支持回复消息") ||
		!strings.Contains(errZh.Error(), "示例：/x set /g gemini/gemini-2.5-pro") {
		t.Fatalf("unexpected usageErrorLocale(zh) output:\n%s", errZh.Error())
	}
	errEn := usageErrorLocale(i18n.En, "/x set <key> <value>", "/x set /g gemini/gemini-2.5-pro", "Reply is supported")
	if !strings.Contains(errEn.Error(), "💡 Usage: /x set <key> <value>") ||
		!strings.Contains(errEn.Error(), "Reply is supported") ||
		!strings.Contains(errEn.Error(), "Example: /x set /g gemini/gemini-2.5-pro") {
		t.Fatalf("unexpected usageErrorLocale(en) output:\n%s", errEn.Error())
	}
}

func TestShortCommandIndexDisjointness(t *testing.T) {
	exactOwners := make(map[string]string)
	prefixOwners := make(map[string]string)
	for _, cmd := range defaultShortCommands {
		for _, k := range cmd.ExactKeys {
			if prev, dup := exactOwners[k]; dup {
				t.Fatalf("duplicate exact command key %q across %s and %s", k, prev, cmd.Name)
			}
			exactOwners[k] = cmd.Name
		}
		for _, p := range cmd.PrefixWords {
			if prev, dup := prefixOwners[p]; dup {
				t.Fatalf("duplicate command prefix %q across %s and %s", p, prev, cmd.Name)
			}
			prefixOwners[p] = cmd.Name
		}
	}
	// Multi-word prefix rules must be sorted longest-first in firstWord buckets so "get history" wins over "get".
	getRules := defaultCommandIndex.firstWord["get"]
	if len(getRules) < 2 || getRules[0].prefix != "get history" || getRules[1].prefix != "get" {
		t.Fatalf("unexpected get bucket ordering: %+v", getRules)
	}
}

func TestCuratedCommandRegressions(t *testing.T) {
	t.Run("nil KV guards and fetchLinks nil Deps", func(t *testing.T) {
		ctx := t.Context()
		inv := dsl.Invocation{QQ: "u1", Group: "g1"}
		for _, fn := range []func() error{
			func() error { _, err := handleSet(ctx, nil, inv, "k v"); return err },
			func() error { _, err := handleGet(ctx, nil, inv, "k"); return err },
			func() error { _, err := handleGetHistory(ctx, nil, inv, "k"); return err },
			func() error { _, err := handleToggleFeature(ctx, nil, inv, "context", true); return err },
			func() error { _, err := handleFeatures(ctx, nil, inv); return err },
			func() error { _, err := handleRooms(ctx, nil, inv); return err },
			func() error { _, err := handleUsage(ctx, nil, inv); return err },
			func() error {
				_, err := handleLogs(ctx, &Deps{LogsS3: &fakeLogsS3{}}, inv, "prod")
				return err
			},
			func() error {
				_, err := handleLog(ctx, &Deps{LogsS3: &fakeLogsS3{}}, inv, "1")
				return err
			},
		} {
			if err := fn(); !errors.Is(err, model.ErrUnavailable) {
				t.Fatalf("expected ErrUnavailable for nil KV, got %v", err)
			}
		}

		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			switch r.URL.Path {
			case "/ok":
				_, _ = w.Write([]byte("hello page"))
			default:
				w.WriteHeader(http.StatusBadGateway)
			}
		}))
		defer srv.Close()

		// fetchLinks with nil Deps must not panic, and nil KV skips KV prefs cleanly.
		_, nilDepsErr := fetchLinks(ctx, nil, inv, []string{srv.URL + "/ok"})
		if nilDepsErr == nil || !strings.Contains(nilDepsErr.Error(), "ssrf blocked") {
			t.Fatalf("fetchLinks(nil Deps) err = %v, want ssrf blocked (without panic)", nilDepsErr)
		}
		parts, err := fetchLinks(ctx, &Deps{PublicHTTPClient: srv.Client()}, inv, []string{srv.URL + "/ok"})
		if err != nil || len(parts) != 1 {
			t.Fatalf("fetchLinks(nil KV) = (%+v, %v)", parts, err)
		}
		// fetchLinks >=400 returns ErrUnavailable without leaking raw URL in UserErrorMessage.
		_, err = fetchLinks(ctx, &Deps{PublicHTTPClient: srv.Client()}, inv, []string{srv.URL + "/secret-token-path"})
		if !errors.Is(err, model.ErrUnavailable) {
			t.Fatalf("fetchLinks 502 err = %v, want ErrUnavailable", err)
		}
		if msg := model.UserErrorMessage(err); strings.Contains(msg, "secret-token-path") {
			t.Fatalf("fetchLinks leaked raw URL in user message: %q", msg)
		}
	})

	t.Run("handleUsage with null last JSON and #raw", func(t *testing.T) {
		kv := newMemKV()
		_, _ = kv.HSet(t.Context(), store.UsageKey("u1", "g1"), "last", "null")
		_, _ = kv.HSet(t.Context(), store.UsageKey("u1", "g1"), "total_calls", "3")
		resp, err := handleUsage(t.Context(), &Deps{KV: kv}, dsl.Invocation{
			QQ:    "u1",
			Group: "g1",
			Tags:  dsl.TagSetFromBare("raw"),
		})
		if err != nil {
			t.Fatalf("handleUsage(null #raw) failed: %v", err)
		}
		if !strings.Contains(model.ResponseText(resp), `"totalCalls":"3"`) {
			t.Fatalf("unexpected usage #raw response: %s", model.ResponseText(resp))
		}
	})

	t.Run("handleLogs in DM scopes LogsKey per QQ", func(t *testing.T) {
		kv := newMemKV()
		s3 := &fakeLogsS3{
			objs: []store.ObjectInfo{{Key: "prod/logs/2026-06-01/1.json", Size: 100, LastModified: time.Now()}},
			docs: map[string]string{"prod/logs/2026-06-01/1.json": `{"m":{"roomId":7,"players":[{"name":"A"}]}}`},
		}
		d := &Deps{KV: kv, LogsS3: s3}
		if _, err := handleLogs(t.Context(), d, dsl.Invocation{QQ: "alice"}, "prod"); err != nil {
			t.Fatalf("handleLogs DM alice failed: %v", err)
		}
		if _, ok, _ := kv.Get(t.Context(), store.LogsKey("alice")); !ok {
			t.Fatal("expected DM logs cached under alice scope")
		}
		if _, err := handleLog(t.Context(), d, dsl.Invocation{QQ: "bob"}, "1"); !errors.Is(err, model.ErrNotFound) {
			t.Fatalf("bob DM log should not see alice DM logs, got err=%v", err)
		}
	})

	t.Run("handleLogs validates env and caps #all", func(t *testing.T) {
		kv := newMemKV()
		objs := make([]store.ObjectInfo, 60)
		docs := make(map[string]string, 60)
		now := time.Now()
		for i := range objs {
			key := fmt.Sprintf("prod/logs/2026-06-01/%02d.json", i+1)
			objs[i] = store.ObjectInfo{Key: key, Size: 100, LastModified: now.Add(-time.Duration(i) * time.Minute)}
			docs[key] = fmt.Sprintf(`{"m":{"roomId":%d,"players":[{"name":"P1"}]}}`, i+1)
		}
		d := &Deps{KV: kv, LogsS3: &fakeLogsS3{objs: objs, docs: docs}}

		for _, badEnv := range []string{"../secret", "prod/foo", "..", strings.Repeat("a", 65)} {
			if _, err := handleLogs(t.Context(), d, dsl.Invocation{QQ: "u1"}, badEnv); !errors.Is(err, model.ErrInvalidInput) {
				t.Fatalf("handleLogs(%q) err = %v, want ErrInvalidInput", badEnv, err)
			}
		}

		resp, err := handleLogs(t.Context(), d, dsl.Invocation{
			QQ:   "u1",
			Tags: dsl.TagSetFromBare("all"),
		}, "prod")
		if err != nil {
			t.Fatalf("handleLogs #all failed: %v", err)
		}
		// 50 entries separated by "\n\n" -> 50 blocks.
		if got := strings.Count(model.ResponseText(resp), " 👉 "); got != 50 {
			t.Fatalf("handleLogs #all returned %d entries, want cap 50", got)
		}

		// Invalid #when:<date> returns ErrInvalidInput.
		if _, err := handleLogs(t.Context(), d, dsl.Invocation{
			QQ:   "u1",
			Tags: dsl.NewTagSetBuilder().AddLabel("when", "not-a-date").Build(),
		}, "prod"); !errors.Is(err, model.ErrInvalidInput) {
			t.Fatalf("expected ErrInvalidInput for invalid #when, got %v", err)
		}
	})

	t.Run("handleUsage preserves integers >= 1M without scientific notation", func(t *testing.T) {
		kv := newMemKV()
		_, _ = kv.HSet(t.Context(), store.UsageKey("u1", "g1"), "last", `{"prompt_tokens":1500000,"completion_tokens":250000}`)
		resp, err := handleUsage(t.Context(), &Deps{KV: kv}, dsl.Invocation{QQ: "u1", Group: "g1"})
		if err != nil {
			t.Fatalf("handleUsage failed: %v", err)
		}
		txt := model.ResponseText(resp)
		if !strings.Contains(txt, "prompt_tokens: 1500000") || strings.Contains(txt, "e+06") {
			t.Fatalf("unexpected handleUsage formatting:\n%s", txt)
		}
	})

	t.Run("nil Deps guards and case-insensitive list models", func(t *testing.T) {
		ctx := t.Context()
		if _, err := handleMemo(ctx, nil, dsl.Invocation{}, "hi"); !errors.Is(err, model.ErrUnavailable) {
			t.Fatalf("handleMemo(nil) err = %v, want ErrUnavailable", err)
		}
		if _, err := handleListModels(ctx, nil, dsl.Invocation{}, ""); !errors.Is(err, model.ErrUnavailable) {
			t.Fatalf("handleListModels(nil) err = %v, want ErrUnavailable", err)
		}
		if _, err := handleListModels(ctx, nil, dsl.Invocation{Tags: dsl.TagSetFromBare("gemini")}, ""); !errors.Is(err, model.ErrUnavailable) {
			t.Fatalf("handleListModels(nil gemini) err = %v, want ErrUnavailable", err)
		}
		if _, err := handleCredits(ctx, nil, dsl.Invocation{}); !errors.Is(err, model.ErrUnavailable) {
			t.Fatalf("handleCredits(nil) err = %v, want ErrUnavailable", err)
		}

		d := &Deps{OpenRouter: &fakeOpenRouterMeta{
			models: []model.CatalogEntry{
				{ID: "openai/gpt-5", PromptPrice: "0.000001", CompletionPrice: "0.000002"},
				{ID: "anthropic/claude-4", PromptPrice: "0.000003", CompletionPrice: "0.000004"},
			},
		}}
		resp, err := handleListModels(ctx, d, dsl.Invocation{}, "GPT")
		if err != nil || model.ResponseText(resp) != "openai/gpt-5" {
			t.Fatalf("case-insensitive list models = (%q, %v)", model.ResponseText(resp), err)
		}
	})

	t.Run("handleRooms empty state and raw streaming without blank lines", func(t *testing.T) {
		emptyRoomSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			_, _ = w.Write([]byte(`[]`))
		}))
		defer emptyRoomSrv.Close()

		kv := newMemKV()
		_ = kv.Set(t.Context(), store.Key("$urls"), "S1: "+emptyRoomSrv.URL)
		_ = kv.Set(t.Context(), store.Key("#announcement"), "")
		d := &Deps{KV: kv, HTTPClient: emptyRoomSrv.Client(), PublicHTTPClient: emptyRoomSrv.Client()}

		resp, err := handleRooms(t.Context(), d, dsl.Invocation{})
		if err != nil {
			t.Fatalf("handleRooms failed: %v", err)
		}
		if got := model.ResponseText(resp); got != "📭 当前暂无在线房间" {
			t.Fatalf("handleRooms empty = %q, want clean empty message", got)
		}

		rawResp, err := handleRooms(t.Context(), d, dsl.Invocation{Tags: dsl.TagSetFromBare("raw")})
		if err != nil || model.ResponseText(rawResp) != `[["S1",[]]]` {
			t.Fatalf("handleRooms #raw = (%q, %v)", model.ResponseText(rawResp), err)
		}
	})

	t.Run("handleEsportsMatches validates dates", func(t *testing.T) {
		if _, err := handleEsportsMatches(t.Context(), &Deps{}, dsl.Invocation{}, esportsQuery{game: "lol", rest: "not-a-date"}); !errors.Is(err, model.ErrInvalidInput) {
			t.Fatalf("expected ErrInvalidInput for invalid start date, got %v", err)
		}
		if _, err := handleEsportsMatches(t.Context(), &Deps{}, dsl.Invocation{}, esportsQuery{game: "lol", rest: "2026-05-01 bad-end"}); !errors.Is(err, model.ErrInvalidInput) {
			t.Fatalf("expected ErrInvalidInput for invalid end date, got %v", err)
		}
	})
}

func TestRestoredLegacyAliasesAndCommands(t *testing.T) {
	ctx := t.Context()

	t.Run("http_cat 3-digit codes", func(t *testing.T) {
		inv, _ := dsl.Parse(model.Request{Msg: "404"})
		resp, handled, err := RunShortCircuit(ctx, &Deps{}, inv)
		if err != nil || !handled || model.ResponseText(resp) != "https://http.cat/404.jpg" {
			t.Fatalf("404 = (resp=%q, handled=%v, err=%v)", model.ResponseText(resp), handled, err)
		}
	})

	t.Run("short aliases r, d, w", func(t *testing.T) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			switch r.URL.Path {
			case "/rooms":
				_, _ = w.Write([]byte(`[{"id":7,"players":[{"name":"Alice"}]}]`))
			case "/decks":
				_, _ = w.Write([]byte(`{"retcode":0,"data":{"list":[{"title":"雷神双火","nickname":"N","tags":["激化"],"card_code":"CODE1"}]}}`))
			default:
				w.WriteHeader(http.StatusNotFound)
			}
		}))
		defer srv.Close()

		origDecks := decksAPIURL
		decksAPIURL = srv.URL + "/decks"
		defer func() { decksAPIURL = origDecks }()

		kv := newMemKV()
		_ = kv.Set(ctx, store.Key("$urls"), "S1: "+srv.URL+"/rooms")
		d := &Deps{KV: kv, HTTPClient: srv.Client(), PublicHTTPClient: srv.Client()}

		invR, _ := dsl.Parse(model.Request{Msg: "r"})
		respR, handled, err := RunShortCircuit(ctx, d, invR)
		if err != nil || !handled || !strings.Contains(model.ResponseText(respR), "Alice") {
			t.Fatalf("r = (resp=%q, handled=%v, err=%v)", model.ResponseText(respR), handled, err)
		}

		invD, _ := dsl.Parse(model.Request{Msg: "d"})
		respD, handled, err := RunShortCircuit(ctx, d, invD)
		if err != nil || !handled || !strings.Contains(model.ResponseText(respD), "CODE1") {
			t.Fatalf("d = (resp=%q, handled=%v, err=%v)", model.ResponseText(respD), handled, err)
		}

		invW, _ := dsl.Parse(model.Request{QQ: "u1", Msg: "w list"})
		respW, handled, err := RunShortCircuit(ctx, d, invW)
		if err != nil || !handled || model.ResponseText(respW) == "" {
			t.Fatalf("w list = (resp=%q, handled=%v, err=%v)", model.ResponseText(respW), handled, err)
		}
	})

	t.Run("jwt, tldr, and dev CLI short commands", func(t *testing.T) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			switch r.URL.Path {
			case "/common/tar.md", "/linux/ip.md":
				_, _ = w.Write([]byte("# manual\n> Archiving utility.\n"))
			case "/common/fail500.md":
				w.WriteHeader(http.StatusInternalServerError)
			default:
				w.WriteHeader(http.StatusNotFound)
			}
		}))
		defer srv.Close()

		origTLDR := tldrPagesBaseURL
		tldrPagesBaseURL = srv.URL
		defer func() { tldrPagesBaseURL = origTLDR }()

		fixedNow := time.Date(2026, 6, 1, 12, 0, 0, 0, time.UTC)
		d := &Deps{
			KV:         newMemKV(),
			HTTPClient: srv.Client(),
			Clock:      func() time.Time { return fixedNow },
		}

		for _, msg := range []string{"tldr tar", "tldr linux/ip", "tldr linux ip"} {
			invTLDR, _ := dsl.Parse(model.Request{Msg: msg})
			respTLDR, handled, err := RunShortCircuit(ctx, d, invTLDR)
			if err != nil || !handled || !strings.Contains(model.ResponseText(respTLDR), "Archiving utility") {
				t.Fatalf("%q = (resp=%q, handled=%v, err=%v)", msg, model.ResponseText(respTLDR), handled, err)
			}
		}

		// Non-404 error must fail immediately without falling through to linux/osx.
		inv500, _ := dsl.Parse(model.Request{Msg: "tldr fail500"})
		if _, _, err := RunShortCircuit(ctx, d, inv500); err == nil || errors.Is(err, model.ErrNotFound) {
			t.Fatalf("expected non-404 tldr error, got %v", err)
		}

		// JWT: preserves large integer precision (no 1e+18 float formatting) and omits empty ().
		// Header: {"alg":"HS256"} (eyJhbGciOiJIUzI1NiJ9) / empty header: {} (e30)
		// Payload: {"sub":"u1","big":9007199254740993,"exp":1780358400} -> eyJzdWIiOiJ1MSIsImJpZyI6OTAwNzE5OTI1NDc0MDk5MywiZXhwIjoxNzgwMzU4NDAwfQ
		invJWT, _ := dsl.Parse(model.Request{Msg: "jwt Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1MSIsImJpZyI6OTAwNzE5OTI1NDc0MDk5MywiZXhwIjoxNzgwMzU4NDAwfQ.sig"})
		respJWT, handled, err := RunShortCircuit(ctx, d, invJWT)
		jwtOut := model.ResponseText(respJWT)
		if err != nil || !handled || !strings.Contains(jwtOut, "alg=HS256") || !strings.Contains(jwtOut, "9007199254740993") {
			t.Fatalf("jwt = (resp=%q, handled=%v, err=%v)", jwtOut, handled, err)
		}

		invEmptyMetaJWT, _ := dsl.Parse(model.Request{Msg: "jwt e30.eyJhIjoxfQ.sig"})
		respEmptyMeta, _, err := RunShortCircuit(ctx, d, invEmptyMetaJWT)
		if err != nil || strings.Contains(model.ResponseText(respEmptyMeta), "()") {
			t.Fatalf("empty JWT meta unexpected: (%q, %v)", model.ResponseText(respEmptyMeta), err)
		}

		invBigJWT, _ := dsl.Parse(model.Request{Msg: "jwt " + strings.Repeat("a", maxJWTInputBytes+1)})
		if _, _, err := RunShortCircuit(ctx, d, invBigJWT); !errors.Is(err, model.ErrInvalidInput) {
			t.Fatalf("oversized JWT err = %v, want ErrInvalidInput", err)
		}

		for _, tc := range []struct {
			msg  string
			want string
		}{
			{"cidr 192.168.1.0/24", "254 usable"},
			{"cron @daily", "0 0 * * *"},
			{"b64e hi", "aGk="},
			{"b64d aGk=", "hi"},
			{"#crc32 hash abc", "352441c2"},
			{"uuid v4 2", "-"},
		} {
			inv, _ := dsl.Parse(model.Request{Msg: tc.msg})
			resp, handled, err := RunShortCircuit(ctx, d, inv)
			if err != nil || !handled || !strings.Contains(model.ResponseText(resp), tc.want) {
				t.Fatalf("%q = (resp=%q, handled=%v, err=%v), want %q", tc.msg, model.ResponseText(resp), handled, err, tc.want)
			}
		}
	})

	t.Run("lolm/csm/valm and lol enricher", func(t *testing.T) {
		var seenGIDs []string
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if strings.Contains(r.URL.Path, "/x/esports/matchs/list") {
				seenGIDs = append(seenGIDs, r.URL.Query().Get("gid"))
				_, _ = w.Write([]byte(`{"code":0,"data":{"list":[]}}`))
				return
			}
			w.WriteHeader(http.StatusNotFound)
		}))
		defer srv.Close()

		origEsports := esportsMatchesAPIURL
		esportsMatchesAPIURL = srv.URL + "/x/esports/matchs/list"
		defer func() { esportsMatchesAPIURL = origEsports }()

		d := &Deps{KV: newMemKV(), HTTPClient: srv.Client()}
		for _, msg := range []string{"lolm", "csm", "valm"} {
			inv, _ := dsl.Parse(model.Request{Msg: msg})
			resp, handled, err := RunShortCircuit(ctx, d, inv)
			if err != nil || !handled || model.ResponseText(resp) == "" {
				t.Fatalf("%q = (resp=%q, handled=%v, err=%v)", msg, model.ResponseText(resp), handled, err)
			}
		}
		if strings.Join(seenGIDs, ",") != "2,7,48" {
			t.Fatalf("esports GIDs = %v, want [2 7 48]", seenGIDs)
		}

		// Bare lol enricher requires valid query; confirm lol prefix dispatches to enrichLOL without hitting network.
		invLOL, _ := dsl.Parse(model.Request{Msg: "/g lol BLG 2026-99-99"})
		if _, err := RunEnrichers(ctx, d, invLOL); !errors.Is(err, model.ErrInvalidInput) {
			t.Fatalf("lol invalid date err = %v, want ErrInvalidInput", err)
		}

		mockClient := &http.Client{
			Transport: rtFunc(func(req *http.Request) (*http.Response, error) {
				if strings.Contains(req.URL.Host, "lpl.qq.com") {
					return &http.Response{
						StatusCode: http.StatusOK,
						Body:       io.NopCloser(strings.NewReader(`var GameList={"msg":{"sGameList":{}}};`)),
						Header:     make(http.Header),
					}, nil
				}
				return nil, errors.New("unexpected live request: " + req.URL.String())
			}),
		}
		dMock := &Deps{KV: newMemKV(), HTTPClient: mockClient}
		invLOLOK, _ := dsl.Parse(model.Request{Msg: "/g lol all 2026-05-01"})
		out, err := RunEnrichers(ctx, dMock, invLOLOK)
		if err != nil {
			t.Fatalf("lol enricher err: %v", err)
		}
		if sc, ok := out.(ShortCircuitOutcome); !ok || !strings.Contains(model.ResponseText(sc.Response), "暂无 LOL 赛程") {
			t.Fatalf("lol enricher = %#v, want empty schedule short-circuit", out)
		}
	})

	t.Run("parseMemoRefPath extracts URL from formatted message", func(t *testing.T) {
		name, ok := parseMemoRefPath("📝 https://memos.example.com/memos/abc123\n\n已生成结果", "https://memos.example.com")
		if !ok || name != "memos/abc123" {
			t.Fatalf("parseMemoRefPath formatted = (%q, %v), want (memos/abc123, true)", name, ok)
		}
		if _, ok := parseMemoRefPath("https://memos.example.com/memos/a/b", "https://memos.example.com"); ok {
			t.Fatal("expected multi-segment /memos/a/b to be rejected")
		}
	})
}

type fakeOpenRouterMeta struct {
	models []model.CatalogEntry
}

func (f *fakeOpenRouterMeta) ListModels(context.Context) ([]model.CatalogEntry, error) {
	return f.models, nil
}

func (f *fakeOpenRouterMeta) GetCredits(context.Context) (float64, float64, error) {
	return 10, 2, nil
}

type fakeLogsS3 struct {
	objs []store.ObjectInfo
	docs map[string]string
}

func (f *fakeLogsS3) List(_ context.Context, _ string) ([]store.ObjectInfo, error) {
	return f.objs, nil
}
func (f *fakeLogsS3) Exists(_ context.Context, _ string) (bool, error) { return false, nil }
func (f *fakeLogsS3) GetJSON(_ context.Context, key string, dst any) error {
	raw, ok := f.docs[key]
	if !ok {
		return model.ErrMissing("not found")
	}
	return json.Unmarshal([]byte(raw), dst)
}
func (f *fakeLogsS3) Put(_ context.Context, _ string, _ []byte, _ string) error { return nil }
func (f *fakeLogsS3) PresignGet(_ context.Context, key string, _ time.Duration) (string, error) {
	return "https://s3.example/" + key, nil
}

type rtFunc func(*http.Request) (*http.Response, error)

func (f rtFunc) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }
