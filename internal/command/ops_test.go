package command

import (
	"context"
	"crypto/tls"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
)

func TestParseTLSTarget(t *testing.T) {
	cases := []struct {
		in       string
		wantHost string
		wantAddr string
		wantOK   bool
	}{
		{"example.com", "example.com", "example.com:443", true},
		{"https://example.com:8443/path", "example.com", "example.com:8443", true},
		{"example.com:9443", "example.com", "example.com:9443", true},
		{"", "", "", false},
	}
	for _, tc := range cases {
		h, a, ok := parseTLSTarget(tc.in)
		if ok != tc.wantOK || h != tc.wantHost || a != tc.wantAddr {
			t.Errorf("parseTLSTarget(%q) = (%q, %q, %v), want (%q, %q, %v)", tc.in, h, a, ok, tc.wantHost, tc.wantAddr, tc.wantOK)
		}
	}
}

func TestHandleTLSAndPkg(t *testing.T) {
	fixedNow := time.Date(2026, 6, 1, 12, 0, 0, 0, time.UTC)

	origDial := tlsDialFn
	tlsDialFn = func(_ context.Context, host, _ string) (tlsCertInfo, error) {
		return tlsCertInfo{
			Host:        host,
			Subject:     host,
			Issuer:      "Let's Encrypt R11",
			SANs:        []string{host, "*." + host},
			NotBefore:   fixedNow.Add(-10 * 24 * time.Hour),
			NotAfter:    fixedNow.Add(80 * 24 * time.Hour),
			TLSVersion:  tls.VersionTLS13,
			CipherSuite: tls.TLS_AES_128_GCM_SHA256,
		}, nil
	}
	defer func() { tlsDialFn = origDial }()

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case strings.HasPrefix(r.URL.Path, "/npm/"):
			_, _ = w.Write([]byte(`{"name":"zod","description":"TypeScript schema validation","license":"MIT","dist-tags":{"latest":"3.24.0"},"time":{"3.24.0":"2026-05-01T00:00:00Z"},"homepage":"https://zod.dev"}`))
		case strings.HasPrefix(r.URL.Path, "/pypi/"):
			_, _ = w.Write([]byte(`{"info":{"name":"httpx","version":"0.28.1","summary":"A next generation HTTP client","license":"BSD-3-Clause","package_url":"https://pypi.org/project/httpx/"}}`))
		case strings.HasPrefix(r.URL.Path, "/crates/"):
			_, _ = w.Write([]byte(`{"crate":{"name":"tokio","max_stable_version":"1.44.0","description":"An event-driven, non-blocking I/O platform","updated_at":"2026-05-10T00:00:00Z","repository":"https://github.com/tokio-rs/tokio"}}`))
		case strings.HasPrefix(r.URL.Path, "/goproxy/"):
			_, _ = w.Write([]byte(`{"Version":"v1.6.0","Time":"2026-04-20T00:00:00Z"}`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	origNPM, origPyPI, origCrate, origGo := npmRegistryBaseURL, pypiBaseURL, cratesAPIBaseURL, goProxyBaseURL
	npmRegistryBaseURL = srv.URL + "/npm"
	pypiBaseURL = srv.URL + "/pypi"
	cratesAPIBaseURL = srv.URL + "/crates"
	goProxyBaseURL = srv.URL + "/goproxy"
	defer func() {
		npmRegistryBaseURL, pypiBaseURL, cratesAPIBaseURL, goProxyBaseURL = origNPM, origPyPI, origCrate, origGo
	}()

	d := &Deps{
		KV:         newMemKV(),
		HTTPClient: srv.Client(),
		Clock:      func() time.Time { return fixedNow },
	}

	tlsOut, err := handleTLS(t.Context(), d, dsl.Invocation{}, "example.com")
	if err != nil {
		t.Fatal(err)
	}
	tlsText := model.ResponseText(tlsOut)
	if !strings.Contains(tlsText, "Let's Encrypt R11") || !strings.Contains(tlsText, "剩余 80 天") || !strings.Contains(tlsText, "TLS 1.3") {
		t.Fatalf("unexpected TLS output:\n%s", tlsText)
	}

	for _, tc := range []struct {
		arg  string
		want string
	}{
		{"npm zod", "[npm] zod @ 3.24.0"},
		{"pypi httpx", "[PyPI] httpx @ 0.28.1"},
		{"crate tokio", "[crates.io] tokio @ 1.44.0"},
		{"go github.com/BurntSushi/toml", "[Go] github.com/BurntSushi/toml @ v1.6.0"},
	} {
		out, err := handlePkg(t.Context(), d, dsl.Invocation{}, tc.arg)
		if err != nil {
			t.Fatalf("handlePkg(%q) failed: %v", tc.arg, err)
		}
		if !strings.Contains(model.ResponseText(out), tc.want) {
			t.Fatalf("handlePkg(%q) = %q, want %q", tc.arg, model.ResponseText(out), tc.want)
		}
	}
}
