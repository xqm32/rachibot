package store

import (
	"errors"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"

	"github.com/xqm32/rachibot/internal/config"
	"github.com/xqm32/rachibot/internal/model"
)

func TestKeyBuilders(t *testing.T) {
	if got := Key("foo").String(); got != "key:foo" {
		t.Fatalf("Key = %q", got)
	}
	if got := KeyHistory("foo").String(); got != "key:foo:history" {
		t.Fatalf("KeyHistory = %q", got)
	}
	if got := AliasKey("g").String(); got != "key:/g" {
		t.Fatalf("AliasKey = %q", got)
	}
	if got := TagKey("concise").String(); got != "key:#concise" {
		t.Fatalf("TagKey = %q", got)
	}
	if got := FeatureKey("u1").String(); got != "feature:u1" {
		t.Fatalf("FeatureKey = %q", got)
	}
	if got := ContextKey("u1", "g1").String(); got != "context:u1:g1" {
		t.Fatalf("ContextKey = %q", got)
	}
	if got := UsageKey("u1", "g1").String(); got != "usage:u1:g1:last" {
		t.Fatalf("UsageKey = %q", got)
	}
	if got := LogsKey("g1").String(); got != "logs:g1" {
		t.Fatalf("LogsKey = %q", got)
	}
	if got := WatchKey("u1").String(); got != "watch:u1" {
		t.Fatalf("WatchKey = %q", got)
	}
	if got := VoteKey("g1").String(); got != "vote:g1" {
		t.Fatalf("VoteKey = %q", got)
	}
	if got := QuotesKey("g1").String(); got != "quotes:g1" {
		t.Fatalf("QuotesKey = %q", got)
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
