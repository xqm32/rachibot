package command

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/model"
)

func TestSignAliyunACS3Vector(t *testing.T) {
	headers := map[string]string{
		"Accept":                "application/json",
		"User-Agent":            "ignored-ua",
		"Host":                  " business.aliyuncs.com ",
		"X-Acs-Version":         "2017-12-14",
		"x-acs-action":          "QueryAccountBalance",
		"x-acs-date":            "2026-01-02T03:04:05Z",
		"x-acs-signature-nonce": "nonce123",
		"x-acs-content-sha256":  aliyunEmptyPayloadSHA256,
	}

	got := signAliyunACS3(
		headers,
		"test-ak",
		"test-secret",
	)
	want := "ACS3-HMAC-SHA256 Credential=test-ak," +
		"SignedHeaders=host;x-acs-action;x-acs-content-sha256;x-acs-date;x-acs-signature-nonce;x-acs-version," +
		"Signature=72e423002517cbabeda969057dbf8700abf9439c2b9dddcefc2ac3e9ebf4acd0"
	if got != want {
		t.Fatalf("signAliyunACS3 mismatch:\ngot:  %s\nwant: %s", got, want)
	}
}

func TestLoadAliyunCredentials(t *testing.T) {
	t.Run("missing returns unavailable", func(t *testing.T) {
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_ID", "")
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_Id", "")
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_SECRET", "")
		t.Setenv("ALIBABA_CLOUD_SECURITY_TOKEN", "")

		_, err := loadAliyunCredentials()
		if err == nil {
			t.Fatal("expected error for missing credentials")
		}
		if !errors.Is(err, model.ErrUnavailable) {
			t.Fatalf("expected model.ErrUnavailable, got %v", err)
		}
	})

	t.Run("standard env vars", func(t *testing.T) {
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_ID", " ak-std ")
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_Id", "")
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_SECRET", " sk-std ")
		t.Setenv("ALIBABA_CLOUD_SECURITY_TOKEN", "")

		creds, err := loadAliyunCredentials()
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		if creds.accessKeyID != "ak-std" || creds.accessKeySecret != "sk-std" || creds.securityToken != "" {
			t.Fatalf("unexpected creds: %+v", creds)
		}
	})

	t.Run("legacy Id fallback and STS token", func(t *testing.T) {
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_ID", "")
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_Id", "ak-legacy")
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_SECRET", "sk-legacy")
		t.Setenv("ALIBABA_CLOUD_SECURITY_TOKEN", "sts-tok")

		creds, err := loadAliyunCredentials()
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		if creds.accessKeyID != "ak-legacy" || creds.accessKeySecret != "sk-legacy" || creds.securityToken != "sts-tok" {
			t.Fatalf("unexpected creds: %+v", creds)
		}
	})
}

func TestQueryAliyunBalance(t *testing.T) {
	fixedNow := time.Date(2026, 4, 5, 6, 7, 8, 0, time.UTC)

	t.Run("success and signature verification", func(t *testing.T) {
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_ID", "ak-live")
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_SECRET", "sk-live")
		t.Setenv("ALIBABA_CLOUD_SECURITY_TOKEN", "")

		var capturedMethod, capturedPath, capturedAuth string
		var capturedHeaders http.Header
		var capturedHost string

		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			capturedMethod = r.Method
			capturedPath = r.URL.Path
			capturedHost = r.Host
			capturedAuth = r.Header.Get("Authorization")
			capturedHeaders = r.Header.Clone()
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"Success":true,"Code":"200","Data":{"AvailableAmount":"123.45"}}`))
		}))
		defer srv.Close()

		orig := aliyunBSSEndpoint
		aliyunBSSEndpoint = srv.URL
		defer func() { aliyunBSSEndpoint = orig }()

		got, err := queryAliyunBalance(context.Background(), srv.Client(), fixedNow)
		if err != nil {
			t.Fatalf("queryAliyunBalance returned error: %v", err)
		}
		if got != "123.45" {
			t.Fatalf("got balance %q, want 123.45", got)
		}
		if capturedMethod != http.MethodPost || capturedPath != "/" {
			t.Fatalf("unexpected request %s %s", capturedMethod, capturedPath)
		}
		if capturedHeaders.Get("x-acs-action") != "QueryAccountBalance" {
			t.Fatalf("unexpected x-acs-action: %q", capturedHeaders.Get("x-acs-action"))
		}
		if capturedHeaders.Get("x-acs-version") != "2017-12-14" {
			t.Fatalf("unexpected x-acs-version: %q", capturedHeaders.Get("x-acs-version"))
		}
		if capturedHeaders.Get("x-acs-date") != "2026-04-05T06:07:08Z" {
			t.Fatalf("unexpected x-acs-date: %q", capturedHeaders.Get("x-acs-date"))
		}
		if capturedHeaders.Get("x-acs-content-sha256") != aliyunEmptyPayloadSHA256 {
			t.Fatalf("unexpected x-acs-content-sha256: %q", capturedHeaders.Get("x-acs-content-sha256"))
		}
		nonce := capturedHeaders.Get("x-acs-signature-nonce")
		if len(nonce) != 32 {
			t.Fatalf("expected 32-hex nonce, got %q", nonce)
		}

		wantAuth := signAliyunACS3(map[string]string{
			"host":                  capturedHost,
			"accept":                capturedHeaders.Get("Accept"),
			"x-acs-action":          capturedHeaders.Get("x-acs-action"),
			"x-acs-version":         capturedHeaders.Get("x-acs-version"),
			"x-acs-date":            capturedHeaders.Get("x-acs-date"),
			"x-acs-signature-nonce": nonce,
			"x-acs-content-sha256":  capturedHeaders.Get("x-acs-content-sha256"),
		}, "ak-live", "sk-live")
		if capturedAuth != wantAuth {
			t.Fatalf("Authorization mismatch:\ngot:  %s\nwant: %s", capturedAuth, wantAuth)
		}
	})

	t.Run("sts headers included and signed", func(t *testing.T) {
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_ID", "sts-ak")
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_SECRET", "sts-sk")
		t.Setenv("ALIBABA_CLOUD_SECURITY_TOKEN", "sts-token-val")

		var gotAKHeader, gotTokenHeader, gotAuth, gotHost string
		var gotHeaders http.Header
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			gotAKHeader = r.Header.Get("x-acs-accesskey-id")
			gotTokenHeader = r.Header.Get("x-acs-security-token")
			gotAuth = r.Header.Get("Authorization")
			gotHost = r.Host
			gotHeaders = r.Header.Clone()
			_, _ = w.Write([]byte(`{"Success":true,"Code":"200","Data":{"AvailableAmount":"99.00"}}`))
		}))
		defer srv.Close()

		orig := aliyunBSSEndpoint
		aliyunBSSEndpoint = srv.URL
		defer func() { aliyunBSSEndpoint = orig }()

		got, err := queryAliyunBalance(context.Background(), srv.Client(), fixedNow)
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		if got != "99.00" {
			t.Fatalf("got %q, want 99.00", got)
		}
		if gotAKHeader != "sts-ak" || gotTokenHeader != "sts-token-val" {
			t.Fatalf("missing STS headers: ak=%q token=%q", gotAKHeader, gotTokenHeader)
		}
		wantAuth := signAliyunACS3(map[string]string{
			"host":                  gotHost,
			"x-acs-action":          gotHeaders.Get("x-acs-action"),
			"x-acs-version":         gotHeaders.Get("x-acs-version"),
			"x-acs-date":            gotHeaders.Get("x-acs-date"),
			"x-acs-signature-nonce": gotHeaders.Get("x-acs-signature-nonce"),
			"x-acs-content-sha256":  gotHeaders.Get("x-acs-content-sha256"),
			"x-acs-accesskey-id":    gotAKHeader,
			"x-acs-security-token":  gotTokenHeader,
		}, "sts-ak", "sts-sk")
		if gotAuth != wantAuth {
			t.Fatalf("STS Authorization mismatch:\ngot:  %s\nwant: %s", gotAuth, wantAuth)
		}
	})

	t.Run("logical failure on 200", func(t *testing.T) {
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_ID", "ak")
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_SECRET", "sk")
		t.Setenv("ALIBABA_CLOUD_SECURITY_TOKEN", "")

		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			_, _ = w.Write([]byte(`{"Success":false,"Code":"InvalidAccount","Message":"account invalid"}`))
		}))
		defer srv.Close()

		orig := aliyunBSSEndpoint
		aliyunBSSEndpoint = srv.URL
		defer func() { aliyunBSSEndpoint = orig }()

		_, err := queryAliyunBalance(context.Background(), srv.Client(), fixedNow)
		if err == nil || !errors.Is(err, model.ErrUnavailable) || !strings.Contains(err.Error(), "account invalid") {
			t.Fatalf("expected ErrUnavailable account invalid error, got %v", err)
		}
	})

	t.Run("http 403 error message extracted", func(t *testing.T) {
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_ID", "ak")
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_SECRET", "sk")
		t.Setenv("ALIBABA_CLOUD_SECURITY_TOKEN", "")

		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.WriteHeader(http.StatusForbidden)
			_, _ = w.Write([]byte(`{"Code":"InvalidAccessKeyId.NotFound","Message":"Specified access key is not found."}`))
		}))
		defer srv.Close()

		orig := aliyunBSSEndpoint
		aliyunBSSEndpoint = srv.URL
		defer func() { aliyunBSSEndpoint = orig }()

		_, err := queryAliyunBalance(context.Background(), srv.Client(), fixedNow)
		if err == nil || !strings.Contains(err.Error(), "Specified access key is not found.") {
			t.Fatalf("expected extracted 403 message, got %v", err)
		}
	})

	t.Run("empty balance data", func(t *testing.T) {
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_ID", "ak")
		t.Setenv("ALIBABA_CLOUD_ACCESS_KEY_SECRET", "sk")
		t.Setenv("ALIBABA_CLOUD_SECURITY_TOKEN", "")

		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			_, _ = w.Write([]byte(`{"Success":true,"Code":"200","Data":{}}`))
		}))
		defer srv.Close()

		orig := aliyunBSSEndpoint
		aliyunBSSEndpoint = srv.URL
		defer func() { aliyunBSSEndpoint = orig }()

		_, err := queryAliyunBalance(context.Background(), srv.Client(), fixedNow)
		if err == nil || !errors.Is(err, model.ErrUnavailable) || !strings.Contains(err.Error(), "empty balance response") {
			t.Fatalf("expected ErrUnavailable empty balance response error, got %v", err)
		}
	})
}
