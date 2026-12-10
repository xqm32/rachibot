package netguard

import (
	"crypto/tls"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"net/url"
	"strings"
	"testing"
	"time"
)

func TestIsBlockedIP(t *testing.T) {
	tests := []struct {
		ip      string
		blocked bool
	}{
		{"127.0.0.1", true},
		{"::1", true},
		{"0.0.0.0", true},
		{"0.1.2.3", true},
		{"10.0.0.1", true},
		{"172.16.0.1", true},
		{"192.168.1.1", true},
		{"169.254.169.254", true},
		{"::ffff:127.0.0.1", true},
		{"::ffff:169.254.169.254", true},
		{"::ffff:8.8.8.8", false},
		{"100.64.0.1", true},
		{"192.0.0.1", true},
		{"192.0.2.1", true},
		{"198.18.0.1", true},
		{"198.51.100.1", true},
		{"203.0.113.1", true},
		{"240.0.0.1", true},
		{"255.255.255.255", true},
		{"::127.0.0.1", true},
		{"64:ff9b::169.254.169.254", true},
		{"64:ff9b:1::10.0.0.1", true},
		{"100::1", true},
		{"2001::1", true},
		{"2001:db8::1", true},
		{"2002:7f00:1::1", true},
		{"fe80::1", true},
		{"fe80::1%eth0", true},
		{"2606:4700:4700::1111%eth0", true},
		{"fc00::1", true},
		{"ff02::1", true},
		{"8.8.8.8", false},
		{"1.1.1.1", false},
		{"2606:4700:4700::1111", false},
	}
	for _, tc := range tests {
		addr := netip.MustParseAddr(tc.ip)
		if got := IsBlockedIP(addr); got != tc.blocked {
			t.Errorf("IsBlockedIP(%s) = %v, want %v", tc.ip, got, tc.blocked)
		}
	}
	if !IsBlockedIP(netip.Addr{}) {
		t.Fatal("invalid Addr must be blocked")
	}
}

func TestControl(t *testing.T) {
	if err := Control("tcp", "127.0.0.1:80", nil); err == nil {
		t.Fatal("expected Control to block loopback")
	}
	if err := Control("tcp", "0.42.0.1:80", nil); err == nil {
		t.Fatal("expected Control to block 0.0.0.0/8")
	}
	if err := Control("tcp", "[2606:4700:4700::1111%eth0]:443", nil); err == nil {
		t.Fatal("expected Control to block zoned IPv6 address")
	}
	if err := Control("tcp", "[2002:7f00:1::1]:443", nil); err == nil {
		t.Fatal("expected Control to block 6to4 address")
	}
	if err := Control("tcp", "8.8.8.8:443", nil); err != nil {
		t.Fatalf("expected Control to allow 8.8.8.8:443, got %v", err)
	}
}

func TestValidatePublicURLAndSafeCheckRedirect(t *testing.T) {
	if err := ValidatePublicURL(nil); err == nil {
		t.Fatal("expected nil URL error")
	}
	badURLs := []string{
		"ftp://example.com/file",
		"javascript:alert(1)",
		"https://user:pass@example.com/",
		"https:///path",
		"http://169.254.169.254/latest/meta-data/",
		"http://127.0.0.1:8080/",
	}
	for _, raw := range badURLs {
		u, err := url.Parse(raw)
		if err != nil {
			t.Fatalf("url.Parse(%q): %v", raw, err)
		}
		if err := ValidatePublicURL(u); err == nil {
			t.Errorf("ValidatePublicURL(%q) = nil, want error", raw)
		}
	}

	okURL, _ := url.Parse("https://example.com/path")
	if err := ValidatePublicURL(okURL); err != nil {
		t.Fatalf("ValidatePublicURL(valid) = %v", err)
	}

	okReq, _ := http.NewRequestWithContext(t.Context(), http.MethodGet, "https://example.com/next", nil)
	if err := SafeCheckRedirect(okReq, make([]*http.Request, 9)); err != nil {
		t.Fatalf("SafeCheckRedirect at 9 redirects = %v", err)
	}
	if err := SafeCheckRedirect(okReq, make([]*http.Request, 10)); err == nil || !strings.Contains(err.Error(), "10 redirects") {
		t.Fatalf("SafeCheckRedirect at 10 redirects = %v, want max redirects error", err)
	}
	if err := SafeCheckRedirect(nil, nil); err == nil {
		t.Fatal("expected nil request error")
	}
}

func TestNewSafePublicHTTPClientBlocksInitialCredentialsAndLoopback(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_, _ = w.Write([]byte("secret"))
	}))
	defer srv.Close()

	client := NewSafePublicHTTPClient(5 * time.Second)
	unwrapper, ok := client.Transport.(interface{ Unwrap() http.RoundTripper })
	if !ok {
		t.Fatalf("expected safePublicTransport wrapper, got %T", client.Transport)
	}
	baseTr, ok := unwrapper.Unwrap().(*http.Transport)
	if !ok {
		t.Fatalf("expected *http.Transport underneath, got %T", unwrapper.Unwrap())
	}
	if baseTr.Proxy != nil {
		t.Fatal("expected safe transport to disable proxy")
	}
	if baseTr.ResponseHeaderTimeout != 15*time.Second {
		t.Fatalf("ResponseHeaderTimeout = %v, want 15s", baseTr.ResponseHeaderTimeout)
	}
	if baseTr.TLSClientConfig == nil || baseTr.TLSClientConfig.MinVersion != tls.VersionTLS12 {
		t.Fatalf("TLSClientConfig = %+v, want TLS 1.2+", baseTr.TLSClientConfig)
	}

	// Initial-hop credentialed URL must be rejected before dialing.
	credReq, err := http.NewRequestWithContext(t.Context(), http.MethodGet, "https://user:pass@example.com/", nil)
	if err != nil {
		t.Fatal(err)
	}
	resp, err := client.Do(credReq)
	if err == nil {
		_ = resp.Body.Close()
		t.Fatal("expected error for initial-hop credentialed URL")
	}
	if !strings.Contains(err.Error(), "credentials") {
		t.Fatalf("expected credentials error, got %v", err)
	}

	// Loopback server must be blocked by ValidatePublicURL / Control.
	loopReq, err := http.NewRequestWithContext(t.Context(), http.MethodGet, srv.URL, nil)
	if err != nil {
		t.Fatal(err)
	}
	resp, err = client.Do(loopReq)
	if err == nil {
		_ = resp.Body.Close()
		t.Fatal("expected SSRF block for loopback server")
	}
	if !strings.Contains(err.Error(), "ssrf blocked") {
		t.Fatalf("expected ssrf blocked error, got %v", err)
	}
}
