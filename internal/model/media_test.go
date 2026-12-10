package model

import (
	"encoding/base64"
	"strings"
	"testing"
)

func TestNormalizeMIME(t *testing.T) {
	cases := []struct {
		in   string
		want string
	}{
		{"", ""},
		{"  ", ""},
		{"IMAGE/PNG; charset=utf-8", "image/png"},
		{"image/jpg", "image/jpeg"},
		{"image/pjpeg; boundary=x", "image/jpeg"},
		{"image/x-png", "image/png"},
		{"application/pdf", "application/pdf"},
	}
	for _, tc := range cases {
		if got := NormalizeMIME(tc.in); got != tc.want {
			t.Errorf("NormalizeMIME(%q) = %q, want %q", tc.in, got, tc.want)
		}
	}
}

func TestDecodeDataURL(t *testing.T) {
	t.Run("base64 variants with whitespace and charset", func(t *testing.T) {
		payload := []byte("hello world")
		std := base64.StdEncoding.EncodeToString(payload)
		rawStd := base64.RawStdEncoding.EncodeToString(payload)
		urlSafe := base64.URLEncoding.EncodeToString([]byte{0xfb, 0xff, 0xbf})

		data, mimeType, err := DecodeDataURL("DATA:image/png;charset=utf-8;BASE64, "+std[:4]+"\n"+std[4:], 1024)
		if err != nil || mimeType != "image/png" || string(data) != string(payload) {
			t.Fatalf("std decode = (%q, %q, %v)", data, mimeType, err)
		}

		data2, _, err := DecodeDataURL("data:image/webp;base64,"+rawStd, 1024)
		if err != nil || string(data2) != string(payload) {
			t.Fatalf("rawStd decode = (%q, %v)", data2, err)
		}

		data3, _, err := DecodeDataURL("data:;base64,"+urlSafe, 1024)
		if err != nil || len(data3) != 3 {
			t.Fatalf("urlSafe decode = (%x, %v)", data3, err)
		}
	})

	t.Run("non-base64 percent encoded", func(t *testing.T) {
		data, mimeType, err := DecodeDataURL("data:text/plain,hello%20world", 1024)
		if err != nil || mimeType != "text/plain" || string(data) != "hello world" {
			t.Fatalf("got (%q, %q, %v)", data, mimeType, err)
		}
	})

	t.Run("maxBytes enforcement", func(t *testing.T) {
		huge := base64.StdEncoding.EncodeToString([]byte(strings.Repeat("a", 128)))
		if _, _, err := DecodeDataURL("data:image/png;base64,"+huge, 32); err == nil {
			t.Fatal("expected size limit error for oversized base64 data url")
		}
		if _, _, err := DecodeDataURL("data:text/plain,"+strings.Repeat("a", 64), 32); err == nil {
			t.Fatal("expected size limit error for oversized plain data url")
		}
		if _, _, err := DecodeDataURL("data:text/plain,"+strings.Repeat("%41", 33), 32); err == nil {
			t.Fatal("expected size limit error for oversized percent-encoded data url")
		}
		// Whitespace-padded oversized base64 and oversized plain payloads must be rejected in O(1) allocs.
		padded := "data:image/png;base64," + huge[:20] + "\n " + huge[20:] + strings.Repeat("AAAA\n", 1024)
		allocs := testing.AllocsPerRun(50, func() {
			_, _, _ = DecodeDataURL(padded, 32)
		})
		if allocs > 4 {
			t.Fatalf("expected O(1) error allocs on oversized whitespace base64, got %v", allocs)
		}
		plainOver := "data:text/plain," + strings.Repeat("a", 16*1024)
		plainAllocs := testing.AllocsPerRun(50, func() {
			_, _, _ = DecodeDataURL(plainOver, 32)
		})
		if plainAllocs > 4 {
			t.Fatalf("expected O(1) error allocs on oversized plain data url, got %v", plainAllocs)
		}
	})

	t.Run("invalid inputs", func(t *testing.T) {
		for _, bad := range []string{"https://example.com", "data:image/png", "data:image/png;base64,!!!"} {
			if _, _, err := DecodeDataURL(bad, 1024); err == nil {
				t.Errorf("expected error for %q", bad)
			}
		}
	})
}
