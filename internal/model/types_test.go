package model

import (
	"errors"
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
