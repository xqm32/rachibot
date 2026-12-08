package command

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
)

type memKV struct {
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

func (m *memKV) Exists(_ context.Context, key string) (bool, error) {
	_, ok := m.kv[key]
	return ok, nil
}
func (m *memKV) Get(_ context.Context, key string) (string, bool, error) {
	v, ok := m.kv[key]
	return v, ok, nil
}
func (m *memKV) Set(_ context.Context, key, value string) error {
	m.kv[key] = value
	return nil
}
func (m *memKV) SetEX(_ context.Context, key, value string, _ time.Duration) error {
	m.kv[key] = value
	return nil
}
func (m *memKV) Expire(_ context.Context, _ string, _ time.Duration) error { return nil }
func (m *memKV) Del(_ context.Context, key string) (int64, error) {
	delete(m.kv, key)
	delete(m.lists, key)
	delete(m.hashes, key)
	return 1, nil
}
func (m *memKV) RPush(_ context.Context, key string, values ...string) error {
	m.lists[key] = append(m.lists[key], values...)
	return nil
}
func (m *memKV) LRange(_ context.Context, key string, _, _ int64) ([]string, error) {
	return m.lists[key], nil
}
func (m *memKV) LTrim(_ context.Context, _ string, _, _ int64) error { return nil }
func (m *memKV) HGet(_ context.Context, key, field string) (string, bool, error) {
	v, ok := m.hashes[key][field]
	return v, ok, nil
}
func (m *memKV) HSet(_ context.Context, key, field, value string) (int64, error) {
	if m.hashes[key] == nil {
		m.hashes[key] = make(map[string]string)
	}
	m.hashes[key][field] = value
	return 1, nil
}
func (m *memKV) HGetAll(_ context.Context, key string) (map[string]string, error) {
	return m.hashes[key], nil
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
		return RunShortCircuit(ctx, d, &inv)
	}

	// tags & labels
	r, ok, err := run(model.Request{Msg: "#a#k:1#k:2 labels"})
	if err != nil || !ok || r.Body != "a\nk: 1, 2" {
		t.Fatalf("labels = (%+v, %v, %v)", r, ok, err)
	}
	r, ok, err = run(model.Request{Msg: "#a#k:1 tags"})
	if err != nil || !ok || r.Body != "a, k" {
		t.Fatalf("tags = (%+v, %v, %v)", r, ok, err)
	}

	// set, get, get history
	if _, _, err := run(model.Request{QQ: "u1", Msg: "set foo bar"}); err != nil {
		t.Fatal(err)
	}
	r, ok, err = run(model.Request{Msg: "get foo"})
	if err != nil || !ok || r.Body != "bar" {
		t.Fatalf("get = (%+v, %v, %v)", r, ok, err)
	}
	r, ok, err = run(model.Request{Msg: "get history foo"})
	if err != nil || !ok || !strings.Contains(r.Body, "✍️ u1") {
		t.Fatalf("get history = (%+v, %v, %v)", r, ok, err)
	}

	// list models & credits & aliyun balance
	r, ok, err = run(model.Request{Msg: "#price list models gemini"})
	if err != nil || !ok || !strings.Contains(r.Body, "google/gemini-2.5-pro") || !strings.Contains(r.Body, "$1.25/M") {
		t.Fatalf("list models = (%+v, %v, %v)", r, ok, err)
	}
	r, ok, err = run(model.Request{Msg: "credits"})
	if err != nil || !ok || !strings.Contains(r.Body, "$20.25") {
		t.Fatalf("credits = (%+v, %v, %v)", r, ok, err)
	}
	r, ok, err = run(model.Request{Msg: "ly"})
	if err != nil || !ok || r.Body != "123.45" {
		t.Fatalf("ly = (%+v, %v, %v)", r, ok, err)
	}

	// echo variants
	r, ok, err = run(model.Request{Msg: "#ref echo ignored", Ref: "quoted"})
	if err != nil || !ok || r.Body != "quoted" {
		t.Fatalf("echo #ref = (%+v, %v, %v)", r, ok, err)
	}

	// features enable/disable/reset
	if _, _, err := run(model.Request{QQ: "u1", Msg: "enable context"}); err != nil {
		t.Fatal(err)
	}
	r, _, err = run(model.Request{QQ: "u1", Msg: "features"})
	if err != nil || r.Body != "context: true" {
		t.Fatalf("features = (%+v, %v)", r, err)
	}

	// rooms using httptest
	roomSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_, _ = w.Write([]byte(`[{"id":7,"players":[{"name":"Alice"},{"name":"Bob"}]}]`))
	}))
	defer roomSrv.Close()
	d.HTTPClient = roomSrv.Client()
	kv.kv["key:$urls"] = "S1: " + roomSrv.URL
	kv.kv["key:#announcement"] = "🈚️"
	r, ok, err = run(model.Request{Msg: "r"})
	if err != nil || !ok || !strings.Contains(r.Body, "0007 👉 Alice 🆚 Bob") {
		t.Fatalf("rooms = (%+v, %v, %v)", r, ok, err)
	}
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
	if _, handled, err := RunShortCircuit(t.Context(), d, &inv); err != nil || !handled {
		t.Fatalf("set = (handled=%v, err=%v)", handled, err)
	}

	histInv, err := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "get history greeting"})
	if err != nil {
		t.Fatal(err)
	}
	r, handled, err := RunShortCircuit(t.Context(), d, &histInv)
	if err != nil || !handled {
		t.Fatalf("get history = (handled=%v, err=%v)", handled, err)
	}
	const wantTS = "⏱️ 2026-03-15 12:05:06"
	if !strings.Contains(r.Body, wantTS) {
		t.Fatalf("get history body = %q, want timestamp %q", r.Body, wantTS)
	}
}
