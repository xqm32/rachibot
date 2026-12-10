package model

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"net/http"
	"reflect"
	"regexp"
	"testing"
)

func TestUUIDv7(t *testing.T) {
	uuidRe := regexp.MustCompile(`^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$`)
	a, err := UUIDv7()
	if err != nil {
		t.Fatalf("UUIDv7 error: %v", err)
	}
	b, err := UUIDv7()
	if err != nil {
		t.Fatalf("UUIDv7 error: %v", err)
	}
	if !uuidRe.MatchString(a) {
		t.Fatalf("UUIDv7 = %q does not match RFC 9562 v7 format", a)
	}
	if a == b {
		t.Fatalf("expected distinct UUIDv7 values, got %q twice", a)
	}
}

func TestStripANSI(t *testing.T) {
	in := "\x1b[31merror:\x1b[0m bad \x1b[1;34minput\x1b[m"
	want := "error: bad input"
	if got := StripANSI(in); got != want {
		t.Fatalf("StripANSI = %q, want %q", got, want)
	}
	if got := StripANSI("plain text"); got != "plain text" {
		t.Fatalf("StripANSI plain = %q", got)
	}
	if got := StripANSI("partial \x1b[12"); got != "partial \x1b[12" {
		t.Fatalf("StripANSI incomplete = %q", got)
	}
}

func TestHTTPError(t *testing.T) {
	err := NewHTTPError(404, "missing")
	if err.Error() != "missing" {
		t.Fatalf("Error() = %q, want %q", err.Error(), "missing")
	}
}

func TestDomainError(t *testing.T) {
	cases := []struct {
		name string
		err  error
		kind error
		msg  string
	}{
		{name: "bad input", err: ErrBadInput("bad cmd"), kind: ErrInvalidInput, msg: "bad cmd"},
		{name: "missing", err: ErrMissing("key missing"), kind: ErrNotFound, msg: "key missing"},
		{name: "denied", err: ErrDenied("no auth"), kind: ErrForbidden, msg: "no auth"},
		{name: "unprocessable", err: ErrUnprocessableEntity("compile err"), kind: ErrUnprocessable, msg: "compile err"},
		{name: "unavailable", err: ErrServiceUnavailable("not configured"), kind: ErrUnavailable, msg: "not configured"},
		{name: "fallback msg", err: ErrMissing(""), kind: ErrNotFound, msg: "not found"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if !errors.Is(tc.err, tc.kind) {
				t.Fatalf("errors.Is(%v, %v) = false, want true", tc.err, tc.kind)
			}
			if tc.err.Error() != tc.msg {
				t.Fatalf("Error() = %q, want %q", tc.err.Error(), tc.msg)
			}
		})
	}

	cause := errors.New("underlying cause")
	wrapped := WrapDomainError(ErrUnavailable, "clean message", cause)
	if !errors.Is(wrapped, ErrUnavailable) || !errors.Is(wrapped, cause) {
		t.Fatalf("wrapped DomainError should match both kind and cause")
	}
	de, ok := errors.AsType[*DomainError](wrapped)
	if !ok || de.LogValue().Kind() != slog.KindGroup {
		t.Fatalf("expected slog.KindGroup from DomainError.LogValue()")
	}
	he, ok := errors.AsType[*HTTPError](NewHTTPErrorWithCause(502, "bad gateway", cause))
	if !ok || !errors.Is(he, cause) || he.LogValue().Kind() != slog.KindGroup {
		t.Fatalf("expected HTTPError unwrap and slog.KindGroup")
	}
}

func TestExtractAndUserErrorMessage(t *testing.T) {
	cases := []struct {
		name string
		in   error
		want string
	}{
		{
			name: "plain text",
			in:   errors.New("key #foo not found"),
			want: "key #foo not found",
		},
		{
			name: "openrouter nested provider raw json",
			in:   errors.New(`API error occurred: Status 429` + "\n" + `{"error":{"message":"Provider returned error","metadata":{"raw":"{\"error\":{\"message\":\"quota exhausted\"}}"}}}`),
			want: "quota exhausted",
		},
		{
			name: "prefixed json error",
			in:   errors.New(`opencode POST /api/session: status 500: {"error":{"message":"session crashed"}}`),
			want: "opencode POST /api/session: status 500: session crashed",
		},
		{
			name: "opaque json never returned raw",
			in:   errors.New(`{"unexpected_code":999}`),
			want: "upstream request failed",
		},
		{
			name: "domain error with json message sanitized",
			in:   ErrServiceUnavailable(`{"message":"service overloaded"}`),
			want: "service overloaded",
		},
		{
			name: "prefix bracket before json error",
			in:   errors.New(`API [id-42]: {"error":"bad gateway"}`),
			want: "API [id-42]: bad gateway",
		},
		{
			name: "trailing suffix after json error",
			in:   errors.New(`{"error":"bad request"} (400)`),
			want: "bad request",
		},
		{
			name: "numeric bracket before json error",
			in:   errors.New(`[200] {"error":"delayed failure"}`),
			want: "[200]: delayed failure",
		},
		{
			name: "numeric bracket plain text preserved",
			in:   errors.New(`[200] plain error`),
			want: "[200] plain error",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if got := UserErrorMessage(tc.in); got != tc.want {
				t.Fatalf("UserErrorMessage(%q) = %q, want %q", tc.in, got, tc.want)
			}
		})
	}
}

func TestTruncateRunes(t *testing.T) {
	if got := TruncateRunes("你好世界", 2); got != "你好" {
		t.Fatalf("TruncateRunes = %q, want %q", got, "你好")
	}
	if got := TruncateRunes("abc", 10); got != "abc" {
		t.Fatalf("TruncateRunes = %q, want %q", got, "abc")
	}
	if got := TruncateRunes("abc", 0); got != "" {
		t.Fatalf("TruncateRunes = %q, want empty", got)
	}
}

func BenchmarkTruncateRunes(b *testing.B) {
	long := "这是一个很长的中文字符串用于测试零分配截断" + string(make([]byte, 4096))
	for b.Loop() {
		_ = TruncateRunes(long, 42)
	}
}

func TestMessagePartJSONWireCompatibility(t *testing.T) {
	msg := Message{
		Role: RoleUser,
		Parts: []Part{
			TextPart{Text: "hello"},
			FilePart{URL: "https://example.com/a.png", MediaType: "image"},
			InlineFilePart{Data: []byte("png"), MediaType: "image/png"},
		},
	}
	raw, err := json.Marshal(msg)
	if err != nil {
		t.Fatalf("Marshal error: %v", err)
	}
	var decoded Message
	if err := json.Unmarshal(raw, &decoded); err != nil {
		t.Fatalf("Unmarshal error: %v", err)
	}
	want := Message{
		Role: RoleUser,
		Parts: []Part{
			TextPart{Text: "hello"},
			FilePart{URL: "https://example.com/a.png", MediaType: "image"},
			TextPart{Text: "[image omitted from history]"},
		},
	}
	if !reflect.DeepEqual(decoded, want) {
		t.Fatalf("round-trip = %#v, want %#v", decoded, want)
	}
}

func TestResponseText(t *testing.T) {
	if got := ResponseText(TextResponse{Text: "hi"}); got != "hi" {
		t.Fatalf("TextResponse = %q", got)
	}
	if got := ResponseText(ImagesResponse{URLs: []string{"https://a", "https://b"}}); got != "https://a\nhttps://b" {
		t.Fatalf("ImagesResponse = %q", got)
	}
	if got := ResponseText(JSONResponse{Value: map[string]int{"a": 1}}); got != `{"a":1}` {
		t.Fatalf("JSONResponse = %q", got)
	}
	if got := ResponseText(nil); got != "" {
		t.Fatalf("nil Response = %q", got)
	}
}

func TestMessageCodecPrivacyAndRoleValidation(t *testing.T) {
	secretBytes := []byte("TOP_SECRET_PNG_BINARY_PAYLOAD")
	for _, tc := range []struct {
		rawRole  string
		wantRole Role
	}{
		{"user", RoleUser},
		{"assistant", RoleAssistant},
		{"model", RoleAssistant},
		{"system", RoleSystem},
		{"tool", RoleTool},
	} {
		payload := []byte(`{"role":"` + tc.rawRole + `","parts":[{"type":"text","text":"ok"}]}`)
		var decoded Message
		if err := json.Unmarshal(payload, &decoded); err != nil {
			t.Fatalf("Unmarshal(%q) failed: %v", tc.rawRole, err)
		}
		if decoded.Role != tc.wantRole {
			t.Fatalf("role %q decoded as %q, want %q", tc.rawRole, decoded.Role, tc.wantRole)
		}
	}

	var bad Message
	if err := json.Unmarshal([]byte(`{"role":"superuser","parts":[]}`), &bad); err == nil {
		t.Fatal("expected unknown role to fail unmarshaling")
	}

	// Privacy invariant: InlineFilePart bytes must never leak into persisted Message JSON.
	raw, err := json.Marshal(Message{
		Role:  RoleUser,
		Parts: []Part{InlineFilePart{Data: secretBytes, MediaType: "image/png"}},
	})
	if err != nil {
		t.Fatal(err)
	}
	if bytes.Contains(raw, secretBytes) {
		t.Fatalf("InlineFilePart bytes leaked into Message JSON: %s", raw)
	}
}

func TestDomainErrorLatticeInvariants(t *testing.T) {
	statusCases := []struct {
		code int
		want error
	}{
		{400, ErrInvalidInput},
		{401, ErrForbidden},
		{403, ErrForbidden},
		{404, ErrNotFound},
		{405, ErrInvalidInput},
		{408, ErrUnavailable},
		{409, ErrInvalidInput},
		{413, ErrInvalidInput},
		{422, ErrUnprocessable},
		{500, ErrUnavailable},
		{503, ErrUnavailable},
		{200, ErrorKindInternal},
	}
	for _, tc := range statusCases {
		got := DomainKindForStatus(tc.code)
		if !errors.Is(got, tc.want) {
			t.Fatalf("DomainKindForStatus(%d) = %v, want %v", tc.code, got, tc.want)
		}
		if tc.code >= 400 {
			spec := ClassifyError(&HTTPError{Code: tc.code})
			kindSpec := ClassifyError(got)
			if spec.IsClient != kindSpec.IsClient && tc.code != http.StatusRequestTimeout {
				t.Fatalf("status %d IsClient mismatch: HTTPError=%v DomainKind=%v", tc.code, spec.IsClient, kindSpec.IsClient)
			}
			if spec.Retryable != kindSpec.Retryable {
				t.Fatalf("status %d Retryable mismatch: HTTPError=%v DomainKind=%v", tc.code, spec.Retryable, kindSpec.Retryable)
			}
		}
	}

	// Deeply nested stringified JSON must terminate cleanly within depth limit.
	nested := `"leaf"`
	for range 12 {
		b, _ := json.Marshal(map[string]string{"message": nested})
		nested = string(b)
	}
	if got := ExtractErrorMessage(nested); got != "upstream request failed" {
		t.Fatalf("deep nested JSON error = %q, want bounded fallback", got)
	}
	if got := DomainKindForStatus(http.StatusTooManyRequests); !errors.Is(got, ErrRateLimited) {
		t.Fatalf("DomainKindForStatus(429) = %v, want ErrRateLimited", got)
	}
	for _, err := range []error{
		ErrBadInput("bad"),
		ErrMissing("missing"),
		ErrDenied("denied"),
		ErrUnprocessableEntity("unprocessable"),
		ErrServiceUnavailable("down"),
		ErrTooManyRequests("slow down"),
	} {
		if msg := UserErrorMessage(err); msg == "" {
			t.Fatalf("UserErrorMessage(%v) returned empty string", err)
		}
	}

	if sp := ClassifyError(context.Canceled); sp.Retryable || sp.HTTPStatus != http.StatusGatewayTimeout {
		t.Fatalf("ClassifyError(Canceled) = %+v", sp)
	}
	if sp := ClassifyError(context.DeadlineExceeded); sp.Retryable || sp.HTTPStatus != http.StatusGatewayTimeout {
		t.Fatalf("ClassifyError(DeadlineExceeded) = %+v", sp)
	}
	if sp := ClassifyError(ErrTooManyRequests("429")); !sp.IsClient || !sp.Retryable || sp.HTTPStatus != http.StatusTooManyRequests {
		t.Fatalf("ClassifyError(ErrTooManyRequests) = %+v", sp)
	}
	wrapped := WrapDomainError(ErrInvalidInput, "bad input", &HTTPError{Code: http.StatusInternalServerError, Message: "upstream 500"})
	if sp := ClassifyError(wrapped); sp.Kind != ErrorKindInvalidInput || sp.HTTPStatus != http.StatusBadRequest || !sp.IsClient || sp.Retryable {
		t.Fatalf("ClassifyError(WrapDomainError(ErrInvalidInput, HTTPError500)) = %+v, want InvalidInput/400", sp)
	}
	if !errors.Is(ErrRateLimited, ErrUnavailable) {
		t.Fatal("ErrRateLimited must refine ErrUnavailable")
	}
	if got := ResponseText(ImagesResponse{URLs: []string{"https://img.example/1.png"}, Text: "caption"}); got != "https://img.example/1.png\n\ncaption" {
		t.Fatalf("ResponseText(ImagesResponse with text) = %q", got)
	}

	// Typed nil pointer errors must never panic in ClassifyError, UserErrorMessage, or pointer methods.
	var nilDE *DomainError
	var nilHE *HTTPError
	for _, err := range []error{nilDE, nilHE} {
		if sp := ClassifyError(err); sp.Kind != ErrorKindInternal || sp.HTTPStatus != http.StatusInternalServerError {
			t.Fatalf("ClassifyError(%T(nil)) = %+v", err, sp)
		}
		_ = UserErrorMessage(err)
	}
	_ = nilDE.Error()
	_ = nilDE.Unwrap()
	_ = nilDE.LogValue()
	_ = nilHE.Error()
	_ = nilHE.Unwrap()
	_ = nilHE.LogValue()
}
