package store

import (
	"bytes"
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/xqm32/rachibot/internal/config"
	"github.com/xqm32/rachibot/internal/model"
)

func TestKeyBuilders(t *testing.T) {
	if got := Key("foo").String(); got != "rb:v2:kv:foo" {
		t.Fatalf("Key = %q", got)
	}
	if got := KeyHistory("foo").String(); got != "rb:v2:audit:kv:foo" {
		t.Fatalf("KeyHistory = %q", got)
	}
	if got := AliasKey("g").String(); got != "rb:v2:alias:g" {
		t.Fatalf("AliasKey = %q", got)
	}
	if got := AliasKey("//").String(); got != "rb:v2:alias:default" {
		t.Fatalf("AliasKey(\"//\") = %q", got)
	}
	if got := AliasKey("").String(); got != "rb:v2:alias:default" {
		t.Fatalf("AliasKey(\"\") = %q", got)
	}
	if got := TagKey("concise").String(); got != "rb:v2:prompt:concise" {
		t.Fatalf("TagKey = %q", got)
	}
	if got := CfgKey("$urls").String(); got != "rb:v2:cfg:urls" {
		t.Fatalf("CfgKey = %q", got)
	}
	if got := PrefKey("u1", "g1").String(); got != "rb:v2:pref:u1:g1" {
		t.Fatalf("PrefKey = %q", got)
	}
	if got := PrefGlobalKey("u1").String(); got != "rb:v2:pref:u1:global" {
		t.Fatalf("PrefGlobalKey = %q", got)
	}
	if got := ContextKey("u1", "g1").String(); got != "rb:v2:ctx:u1:g1" {
		t.Fatalf("ContextKey = %q", got)
	}
	if got := UsageKey("u1", "g1").String(); got != "rb:v2:usage:u1:g1" {
		t.Fatalf("UsageKey = %q", got)
	}
	if got := LogsKey("g1").String(); got != "rb:v2:logs:g1" {
		t.Fatalf("LogsKey = %q", got)
	}
	if got := WatchKey("u1").String(); got != "rb:v2:watch:u1" {
		t.Fatalf("WatchKey = %q", got)
	}
	if got := VoteKey("g1").String(); got != "rb:v2:vote:g1" {
		t.Fatalf("VoteKey = %q", got)
	}
	if got := QuoteKey("g1").String(); got != "rb:v2:quote:g1" {
		t.Fatalf("QuoteKey = %q", got)
	}
	for _, tc := range []struct {
		raw      string
		wantKind ConfigKind
		wantKey  string
	}{
		{"/g", KindAlias, "rb:v2:alias:g"},
		{"//", KindAlias, "rb:v2:alias:default"},
		{"#concise", KindPrompt, "rb:v2:prompt:concise"},
		{"$urls", KindCfg, "rb:v2:cfg:urls"},
		{"plain", KindKV, "rb:v2:kv:plain"},
	} {
		kind, k, _ := ParseConfigKey(tc.raw)
		if kind != tc.wantKind || k.String() != tc.wantKey {
			t.Fatalf("ParseConfigKey(%q) = (%v, %q), want (%v, %q)", tc.raw, kind, k.String(), tc.wantKind, tc.wantKey)
		}
	}
}

func TestJSONScalarHelpers(t *testing.T) {
	if _, _, err := GetJSON[string](t.Context(), nil, KVKey("x")); !errors.Is(err, errNilKV) {
		t.Fatalf("GetJSON(nil kv) err = %v, want errNilKV", err)
	}
	if err := UpdateJSON(t.Context(), nil, KVKey("x"), 0, func(s string, _ bool) (string, ScalarOp, error) {
		return s, OpKeep, nil
	}); !errors.Is(err, errNilKV) {
		t.Fatalf("UpdateJSON(nil kv) err = %v, want errNilKV", err)
	}

	kv := newMemMigrateKV()
	key := KVKey("json_test")
	if err := UpdateJSON(t.Context(), kv, key, 0, func(cur []string, exists bool) ([]string, ScalarOp, error) {
		if exists {
			t.Fatal("expected exists=false on initial write")
		}
		return []string{"a", "b"}, OpWrite, nil
	}); err != nil {
		t.Fatalf("UpdateJSON write failed: %v", err)
	}
	got, ok, err := GetJSON[[]string](t.Context(), kv, key)
	if err != nil || !ok || len(got) != 2 || got[0] != "a" || got[1] != "b" {
		t.Fatalf("GetJSON = (%v, %v, %v)", got, ok, err)
	}
	if err := UpdateJSON(t.Context(), kv, key, 0, func(_ []string, _ bool) ([]string, ScalarOp, error) {
		return nil, OpDelete, nil
	}); err != nil {
		t.Fatalf("UpdateJSON delete failed: %v", err)
	}
	if _, ok, err := GetJSON[[]string](t.Context(), kv, key); err != nil || ok {
		t.Fatalf("expected deleted key after OpDelete, got ok=%v err=%v", ok, err)
	}
}

func TestUnconfiguredS3Store(t *testing.T) {
	s3 := NewS3Store(config.S3Config{})
	if _, err := s3.List(t.Context(), "p/"); !errors.Is(err, ErrS3NotConfigured) || !errors.Is(err, model.ErrUnavailable) {
		t.Fatalf("List err = %v, want ErrS3NotConfigured + ErrUnavailable", err)
	}
	if _, err := s3.Exists(t.Context(), "k"); !errors.Is(err, ErrS3NotConfigured) {
		t.Fatalf("Exists err = %v, want ErrS3NotConfigured", err)
	}
	var dst any
	if err := s3.GetJSON(t.Context(), "k", &dst); !errors.Is(err, ErrS3NotConfigured) {
		t.Fatalf("GetJSON err = %v, want ErrS3NotConfigured", err)
	}
	if err := s3.Put(t.Context(), "k", []byte("x"), "text/plain"); !errors.Is(err, ErrS3NotConfigured) {
		t.Fatalf("Put err = %v, want ErrS3NotConfigured", err)
	}
	if _, err := s3.PresignGet(t.Context(), "k", 0); !errors.Is(err, ErrS3NotConfigured) {
		t.Fatalf("PresignGet err = %v, want ErrS3NotConfigured", err)
	}
}

func TestNewRedisStoreInvalidURL(t *testing.T) {
	if _, err := NewRedisStore("not-a-redis-url://bad"); err == nil {
		t.Fatal("expected error for invalid Redis URL")
	}
}

func TestParseRedisOptionsFamily(t *testing.T) {
	opts, err := parseRedisOptions("redis://default:secret@redis.internal:6379?family=0")
	if err != nil {
		t.Fatalf("parseRedisOptions family=0 failed: %v", err)
	}
	if opts.Addr != "redis.internal:6379" || opts.Network != "tcp" || opts.Password != "secret" {
		t.Fatalf("unexpected opts for family=0: addr=%q net=%q pass=%q", opts.Addr, opts.Network, opts.Password)
	}

	opts4, err := parseRedisOptions("redis://localhost:6379?family=4")
	if err != nil {
		t.Fatalf("parseRedisOptions family=4 failed: %v", err)
	}
	if opts4.Network != "tcp4" {
		t.Fatalf("Network = %q, want tcp4", opts4.Network)
	}

	opts6, err := parseRedisOptions("redis://localhost:6379?family=6")
	if err != nil {
		t.Fatalf("parseRedisOptions family=6 failed: %v", err)
	}
	if opts6.Network != "tcp6" {
		t.Fatalf("Network = %q, want tcp6", opts6.Network)
	}

	if _, err := parseRedisOptions("redis://localhost:6379?family=9"); err == nil {
		t.Fatal("expected error for invalid family=9")
	}
}

func TestS3StoreExists(t *testing.T) {
	var status atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodHead {
			w.WriteHeader(http.StatusMethodNotAllowed)
			return
		}
		w.WriteHeader(int(status.Load()))
	}))
	defer srv.Close()

	s3 := NewS3StoreWithHTTPClient(config.S3Config{
		AccessKeyID:     "test-ak",
		SecretAccessKey: "test-sk",
		Bucket:          "test-bucket",
		Endpoint:        srv.URL,
		Region:          "us-east-1",
	}, srv.Client())

	status.Store(http.StatusOK)
	ok, err := s3.Exists(t.Context(), "cache/help/abc")
	if err != nil || !ok {
		t.Fatalf("200 Exists = (%v, %v), want (true, nil)", ok, err)
	}

	status.Store(http.StatusNotFound)
	ok, err = s3.Exists(t.Context(), "cache/help/missing")
	if err != nil || ok {
		t.Fatalf("404 Exists = (%v, %v), want (false, nil)", ok, err)
	}

	status.Store(http.StatusInternalServerError)
	ok, err = s3.Exists(t.Context(), "cache/help/err")
	if err == nil || ok {
		t.Fatalf("500 Exists = (%v, %v), want (false, err)", ok, err)
	}
}

func TestResolveAliasChainSlashMapsToDefault(t *testing.T) {
	kv := newMemMigrateKV()
	kv.kv[AliasKey("g").String()] = "/"
	kv.kv[AliasKey("default").String()] = "gemini/gemini-2.5-flash"

	name, chain, err := ResolveAliasChain(t.Context(), kv, []string{"g"}, 42)
	if err != nil {
		t.Fatalf("ResolveAliasChain failed: %v", err)
	}
	if name != "gemini/gemini-2.5-flash" {
		t.Fatalf("name = %q, want gemini/gemini-2.5-flash", name)
	}
	if want := "/g -> /default -> /gemini/gemini-2.5-flash"; FormatAliasChain(chain) != want {
		t.Fatalf("chain = %q, want %q", FormatAliasChain(chain), want)
	}
}

func TestResolveAliasChainNormalizationAndRootError(t *testing.T) {
	ctx := t.Context()

	// Unset root alias renders "/" instead of blank string.
	emptyKV := newMemMigrateKV()
	_, _, err := ResolveAliasChain(ctx, emptyKV, []string{""}, 42)
	if !errors.Is(err, model.ErrNotFound) {
		t.Fatalf("unset root alias err = %v, want ErrNotFound", err)
	}
	if !strings.Contains(err.Error(), "别名 /（") {
		t.Fatalf("unset root alias error should render '/' instead of blank: %q", err.Error())
	}

	// Self-referential root alias ("/" -> "/") detects cycle immediately.
	cycleKV := newMemMigrateKV()
	cycleKV.kv[AliasKey("default").String()] = "/"
	if _, _, err := ResolveAliasChain(ctx, cycleKV, []string{""}, 42); !errors.Is(err, model.ErrInvalidInput) {
		t.Fatalf("root alias cycle err = %v, want ErrInvalidInput", err)
	}

	// Double-slash "//foo" normalizes via TrimLeft instead of exiting as bogus "/foo" provider/model.
	normKV := newMemMigrateKV()
	normKV.kv[AliasKey("g").String()] = "//foo"
	normKV.kv[AliasKey("foo").String()] = "gemini/gemini-2.5-flash"
	name, chain, err := ResolveAliasChain(ctx, normKV, []string{"g"}, 42)
	if err != nil || name != "gemini/gemini-2.5-flash" {
		t.Fatalf("double-slash alias = (%q, %v, %v), want gemini/gemini-2.5-flash", name, chain, err)
	}

	// Whitespace-only alias value fails with ErrInvalidInput rather than mapping to "default".
	blankKV := newMemMigrateKV()
	blankKV.kv[AliasKey("g").String()] = "   "
	if _, _, err := ResolveAliasChain(ctx, blankKV, []string{"g"}, 42); !errors.Is(err, model.ErrInvalidInput) {
		t.Fatalf("blank alias value err = %v, want ErrInvalidInput", err)
	}
}

func TestS3StoreGetJSONLimitAndListTruncationWarning(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodGet && strings.Contains(r.URL.Path, "big.json"):
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"data":"`))
			_, _ = w.Write(bytes.Repeat([]byte("a"), maxS3JSONBytes+128))
			_, _ = w.Write([]byte(`"}`))
		case r.Method == http.MethodGet && r.URL.Query().Get("list-type") == "2":
			w.Header().Set("Content-Type", "application/xml")
			var b strings.Builder
			b.WriteString(`<?xml version="1.0" encoding="UTF-8"?><ListBucketResult><Name>test-bucket</Name><IsTruncated>true</IsTruncated><NextContinuationToken>next</NextContinuationToken>`)
			for i := range maxListObjects {
				fmt.Fprintf(&b, "<Contents><Key>logs/%04d</Key><Size>1</Size></Contents>", i)
			}
			b.WriteString(`</ListBucketResult>`)
			_, _ = w.Write([]byte(b.String()))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	s3 := NewS3StoreWithHTTPClient(config.S3Config{
		AccessKeyID:     "test-ak",
		SecretAccessKey: "test-sk",
		Bucket:          "test-bucket",
		Endpoint:        srv.URL,
		Region:          "us-east-1",
	}, srv.Client())

	var dst map[string]string
	err := s3.GetJSON(t.Context(), "big.json", &dst)
	if !errors.Is(err, model.ErrUnprocessable) || !strings.Contains(err.Error(), "exceeds") {
		t.Fatalf("oversized GetJSON err = %v, want explicit size-limit DomainError", err)
	}

	var logBuf bytes.Buffer
	prevLogger := slog.Default()
	slog.SetDefault(slog.New(slog.NewTextHandler(&logBuf, &slog.HandlerOptions{Level: slog.LevelWarn})))
	defer slog.SetDefault(prevLogger)

	items, err := s3.List(t.Context(), "logs/")
	if err != nil {
		t.Fatalf("List failed: %v", err)
	}
	if len(items) != maxListObjects {
		t.Fatalf("List len = %d, want %d", len(items), maxListObjects)
	}
	if !strings.Contains(logBuf.String(), "s3 list truncated") {
		t.Fatalf("expected structured truncation warning in logs, got %q", logBuf.String())
	}
}
