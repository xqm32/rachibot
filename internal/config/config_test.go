package config

import (
	"crypto/tls"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"strings"
	"testing"
	"time"
)

func TestLoadDefaultsAndFallbacks(t *testing.T) {
	t.Setenv("PORT", "")
	t.Setenv("LOG_LEVEL", "")
	t.Setenv("REDIS_URL", "")
	t.Setenv("REDIS_PRIVATE_URL", "")
	t.Setenv("VALKEY_URL", "redis://valkey:6379")
	t.Setenv("GOOGLE_GENERATIVE_AI_API_KEY", "")
	t.Setenv("GEMINI_API_KEY", "gem-key")
	t.Setenv("GOOGLE_GENAI_API_VERSION", " v1alpha ")
	t.Setenv("MEMOS_URL", "https://memos.example.com/")
	t.Setenv("OPENCODE_URL", "http://127.0.0.1:4096/")
	t.Setenv("API_TOKEN", "")
	t.Setenv("RACHIBOT_API_TOKEN", "api-secret")
	t.Setenv("TELEGRAM_WEBHOOK_SECRET", "tg-sec")
	t.Setenv("MEMOS_WEBHOOK_SECRET", "memo-sec")
	t.Setenv("RATE_LIMIT_PER_MIN", "30")

	cfg := Load()
	if cfg.Port != "3000" {
		t.Fatalf("Port = %q, want 3000", cfg.Port)
	}
	if cfg.LogLevel != "info" {
		t.Fatalf("LogLevel = %q, want info", cfg.LogLevel)
	}
	if cfg.RedisURL != "redis://valkey:6379" {
		t.Fatalf("RedisURL = %q, want valkey fallback", cfg.RedisURL)
	}
	if cfg.GoogleAPIKey != "gem-key" {
		t.Fatalf("GoogleAPIKey = %q, want gem-key", cfg.GoogleAPIKey)
	}
	if cfg.GoogleGenAIAPIVersion != "v1alpha" {
		t.Fatalf("GoogleGenAIAPIVersion = %q, want v1alpha", cfg.GoogleGenAIAPIVersion)
	}
	if cfg.MemosURL != "https://memos.example.com" {
		t.Fatalf("MemosURL = %q, expected trailing slash trimmed", cfg.MemosURL)
	}
	if cfg.OpenCodeURL != "http://127.0.0.1:4096" {
		t.Fatalf("OpenCodeURL = %q, expected trailing slash trimmed", cfg.OpenCodeURL)
	}
	if cfg.APIToken != "api-secret" || cfg.TelegramWebhookSecret != "tg-sec" || cfg.MemosWebhookSecret != "memo-sec" || cfg.RateLimitPerMin != 30 {
		t.Fatalf("unexpected optional auth/rate-limit config: %+v", cfg)
	}
}

func TestLoadRedisPrivateURLFallback(t *testing.T) {
	t.Setenv("REDIS_URL", "")
	t.Setenv("REDIS_PRIVATE_URL", "redis://default:pw@redis.internal:6379")
	t.Setenv("VALKEY_URL", "redis://valkey:6379")

	cfg := Load()
	if cfg.RedisURL != "redis://default:pw@redis.internal:6379" {
		t.Fatalf("RedisURL = %q, want REDIS_PRIVATE_URL fallback ahead of VALKEY_URL", cfg.RedisURL)
	}
}

func TestS3ConfiguredAndHTTPClient(t *testing.T) {
	if (S3Config{}).Configured() {
		t.Fatal("empty S3Config should not be configured")
	}
	if !(S3Config{Bucket: "b", AccessKeyID: "k", SecretAccessKey: "s"}).Configured() {
		t.Fatal("complete S3Config should be configured")
	}
	c := NewHTTPClient(5 * time.Second)
	if c.Timeout != 5*time.Second {
		t.Fatalf("Timeout = %v, want 5s", c.Timeout)
	}
	if _, ok := c.Transport.(*http.Transport); !ok {
		t.Fatalf("expected *http.Transport, got %T", c.Transport)
	}
}

func TestIsBlockedIP(t *testing.T) {
	cases := []struct {
		ip   string
		want bool
	}{
		{"127.0.0.1", true},
		{"::1", true},
		{"::ffff:127.0.0.1", true},
		{"10.0.0.5", true},
		{"172.16.0.1", true},
		{"192.168.1.1", true},
		{"169.254.169.254", true},
		{"100.64.0.1", true},
		{"fc00::1", true},
		{"0.0.0.0", true},
		{"8.8.8.8", false},
		{"1.1.1.1", false},
		{"2606:4700:4700::1111", false},
	}
	for _, tc := range cases {
		addr, err := netip.ParseAddr(tc.ip)
		if err != nil {
			t.Fatal(err)
		}
		if got := IsBlockedIP(addr); got != tc.want {
			t.Errorf("IsBlockedIP(%s) = %v, want %v", tc.ip, got, tc.want)
		}
	}
	if !IsBlockedIP(netip.Addr{}) {
		t.Error("invalid Addr should be blocked")
	}
}

func TestSafePublicHTTPClientBlocksLoopback(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_, _ = w.Write([]byte("secret metadata"))
	}))
	defer srv.Close()

	client := NewSafePublicHTTPClient(5 * time.Second)
	req, err := http.NewRequestWithContext(t.Context(), http.MethodGet, srv.URL, nil)
	if err != nil {
		t.Fatal(err)
	}
	resp, err := client.Do(req)
	if err == nil {
		_ = resp.Body.Close()
		t.Fatal("expected SSRF block error for loopback server, got nil")
	}
	if !strings.Contains(err.Error(), "ssrf blocked") {
		t.Fatalf("expected ssrf blocked error, got %v", err)
	}
}

func TestSafePublicHTTPClientDisablesProxy(t *testing.T) {
	safeClient := NewSafePublicHTTPClient(time.Second)
	safeTr, ok := safeClient.Transport.(*http.Transport)
	if !ok {
		t.Fatal("expected *http.Transport for safe client")
	}
	if safeTr.Proxy != nil {
		t.Fatal("expected safe public HTTP transport to disable environment proxy")
	}
	if safeTr.ResponseHeaderTimeout != 15*time.Second {
		t.Fatalf("ResponseHeaderTimeout = %v, want 15s", safeTr.ResponseHeaderTimeout)
	}
	if safeTr.TLSClientConfig == nil || safeTr.TLSClientConfig.MinVersion != tls.VersionTLS12 {
		t.Fatalf("TLSClientConfig.MinVersion = %v, want TLS 1.2", safeTr.TLSClientConfig)
	}
	baseTr := NewBaseTransport()
	if baseTr.Proxy == nil {
		t.Fatal("expected base transport to support environment proxy")
	}
	if baseTr.ResponseHeaderTimeout != 0 {
		t.Fatalf("base transport ResponseHeaderTimeout = %v, want 0 for long-polling/streaming", baseTr.ResponseHeaderTimeout)
	}
	if baseTr.TLSClientConfig == nil || baseTr.TLSClientConfig.MinVersion != tls.VersionTLS12 {
		t.Fatalf("base transport TLSClientConfig.MinVersion = %v, want TLS 1.2", baseTr.TLSClientConfig)
	}

	userReq, _ := http.NewRequestWithContext(t.Context(), http.MethodGet, "https://user:pass@example.com/", nil)
	if err := safeClient.CheckRedirect(userReq, []*http.Request{userReq}); err == nil {
		t.Fatal("expected CheckRedirect to reject URL with userinfo")
	}
	emptyHostReq, _ := http.NewRequestWithContext(t.Context(), http.MethodGet, "https:///path", nil)
	if err := safeClient.CheckRedirect(emptyHostReq, []*http.Request{emptyHostReq}); err == nil {
		t.Fatal("expected CheckRedirect to reject empty host")
	}
	blockedIPReq, _ := http.NewRequestWithContext(t.Context(), http.MethodGet, "http://169.254.169.254/latest/meta-data/", nil)
	if err := safeClient.CheckRedirect(blockedIPReq, []*http.Request{blockedIPReq}); err == nil {
		t.Fatal("expected CheckRedirect to reject metadata IP")
	}
	okReq, _ := http.NewRequestWithContext(t.Context(), http.MethodGet, "https://example.com/next", nil)
	if err := safeClient.CheckRedirect(okReq, []*http.Request{okReq}); err != nil {
		t.Fatalf("expected CheckRedirect to allow public HTTPS redirect, got %v", err)
	}
}

func TestLoadAliyunCredentials(t *testing.T) {
	t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_ID", " ak-std ")
	t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_Id", "ak-legacy")
	t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_SECRET", " sk-std ")
	t.Setenv("ALIBABA_CLOUD_SECURITY_TOKEN", " sts-tok ")

	cfg := Load()
	if cfg.AliyunAccessKeyID != "ak-std" || cfg.AliyunAccessKeySecret != "sk-std" || cfg.AliyunSecurityToken != "sts-tok" {
		t.Fatalf("unexpected standard aliyun config: %+v", cfg)
	}

	t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_ID", "")
	t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_Id", " ak-legacy ")
	cfg = Load()
	if cfg.AliyunAccessKeyID != "ak-legacy" {
		t.Fatalf("expected legacy ALIBABA_CLOUD_ACCESS_KEY_Id fallback, got %q", cfg.AliyunAccessKeyID)
	}
}
