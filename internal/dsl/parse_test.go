package dsl

import (
	"errors"
	"reflect"
	"slices"
	"strings"
	"testing"
	"unicode"

	"github.com/xqm32/rachibot/internal/model"
)

func TestParse(t *testing.T) {
	tests := []struct {
		name        string
		req         model.Request
		wantName    string
		wantMsg     string
		wantTags    []string
		wantBare    []string
		wantLabel   map[string][]string
		wantContext ContextDirective
		escaped     bool
		wantErr     bool
	}{
		{
			name:     "slash alias and prompt",
			req:      model.Request{Msg: "/g hello world"},
			wantName: "g",
			wantMsg:  "hello world",
			wantTags: []string{},
		},
		{
			name:     "multiple tags and labels in single header",
			req:      model.Request{Msg: "/gpt#sys#compiler:gcc#args:-O2#args:-Wall compile int main(){}"},
			wantName: "gpt",
			wantMsg:  "compile int main(){}",
			wantTags: []string{"sys", "compiler", "args"},
			wantBare: []string{"sys"},
			wantLabel: map[string][]string{
				"compiler": {"gcc"},
				"args":     {"-O2", "-Wall"},
			},
		},
		{
			name:     "mixed label and bare on same key does not clobber values",
			req:      model.Request{Msg: "#k:1#k hello"},
			wantMsg:  "hello",
			wantTags: []string{"k"},
			wantBare: []string{"k"},
			wantLabel: map[string][]string{
				"k": {"1"},
			},
		},
		{
			name:        "gt context bare",
			req:         model.Request{Msg: ">"},
			wantMsg:     "",
			wantTags:    []string{},
			wantContext: ContextDefault(),
		},
		{
			name:        "slash gt context bare",
			req:         model.Request{Msg: "/g>"},
			wantName:    "g",
			wantMsg:     "",
			wantTags:    []string{},
			wantContext: ContextDefault(),
		},
		{
			name:        "gt context with prompt",
			req:         model.Request{Msg: "/g> explain this"},
			wantName:    "g",
			wantMsg:     "explain this",
			wantTags:    []string{},
			wantContext: ContextDefault(),
		},
		{
			name:        "tag and gt context with prompt",
			req:         model.Request{Msg: "/g#concise> explain this"},
			wantName:    "g",
			wantMsg:     "explain this",
			wantTags:    []string{"concise"},
			wantBare:    []string{"concise"},
			wantContext: ContextDefault(),
		},
		{
			name:        "lt len context",
			req:         model.Request{Msg: "/g<12> summarize"},
			wantName:    "g",
			wantMsg:     "summarize",
			wantTags:    []string{},
			wantContext: ContextWithLength(12),
		},
		{
			name:        "tag and lt len context",
			req:         model.Request{Msg: "/g#concise<5> summarize"},
			wantName:    "g",
			wantMsg:     "summarize",
			wantTags:    []string{"concise"},
			wantBare:    []string{"concise"},
			wantContext: ContextWithLength(5),
		},
		{
			name:    "invalid lt syntax with slash",
			req:     model.Request{Msg: "/g<abc> hello"},
			wantErr: true,
		},
		{
			name:     "non-numeric angle bracket standalone preserved as plain text",
			req:      model.Request{Msg: "<abc> hello"},
			wantMsg:  "<abc> hello",
			wantTags: []string{},
		},
		{
			name:     "url in angle brackets preserved as plain text",
			req:      model.Request{Msg: "<https://example.com> check"},
			wantMsg:  "<https://example.com> check",
			wantTags: []string{},
		},
		{
			name:     "html tag standalone preserved as plain text",
			req:      model.Request{Msg: "<div>hi</div>"},
			wantMsg:  "<div>hi</div>",
			wantTags: []string{},
		},
		{
			name:    "context length above max returns error",
			req:     model.Request{Msg: "<43> hi"},
			wantErr: true,
		},
		{
			name:     "bare hash escapes command",
			req:      model.Request{Msg: "# ping"},
			wantMsg:  "ping",
			wantTags: []string{""},
			wantBare: []string{""},
			escaped:  true,
		},
		{
			name:     "slash hash escapes command",
			req:      model.Request{Msg: "/g# clear"},
			wantName: "g",
			wantMsg:  "clear",
			wantTags: []string{""},
			wantBare: []string{""},
			escaped:  true,
		},
		{
			name:     "markdown heading after model preserved verbatim",
			req:      model.Request{Msg: "/g # Heading"},
			wantName: "g",
			wantMsg:  "# Heading",
			wantTags: []string{},
		},
		{
			name:     "c include after model preserved verbatim",
			req:      model.Request{Msg: "/g #include <stdio.h>"},
			wantName: "g",
			wantMsg:  "#include <stdio.h>",
			wantTags: []string{},
		},
		{
			name:     "blockquote after model preserved verbatim",
			req:      model.Request{Msg: "/g > quote"},
			wantName: "g",
			wantMsg:  "> quote",
			wantTags: []string{},
		},
		{
			name:     "html tag after model preserved verbatim",
			req:      model.Request{Msg: `/g <div class="a">hi</div>`},
			wantName: "g",
			wantMsg:  `<div class="a">hi</div>`,
			wantTags: []string{},
		},
		{
			name:     "newline separates header and body",
			req:      model.Request{Msg: "/g\n# Title\nBody"},
			wantName: "g",
			wantMsg:  "# Title\nBody",
			wantTags: []string{},
		},
		{
			name:     "math comparison gt not treated as context",
			req:      model.Request{Msg: ">= 5"},
			wantMsg:  ">= 5",
			wantTags: []string{},
		},
		{
			name:     "math comparison lt not treated as context",
			req:      model.Request{Msg: "< 5"},
			wantMsg:  "< 5",
			wantTags: []string{},
		},
		{
			name:     "leading space not treated as header",
			req:      model.Request{Msg: "  /g hello"},
			wantMsg:  "  /g hello",
			wantTags: []string{},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			inv, err := Parse(tc.req)
			if tc.wantErr {
				if err == nil {
					t.Fatalf("expected error, got nil")
				}
				return
			}
			if err != nil {
				t.Fatalf("unexpected error: %v", err)
			}
			if inv.Name != tc.wantName {
				t.Errorf("Name = %q, want %q", inv.Name, tc.wantName)
			}
			if inv.Msg != tc.wantMsg {
				t.Errorf("Msg = %q, want %q", inv.Msg, tc.wantMsg)
			}
			if inv.Escaped != tc.escaped {
				t.Errorf("Escaped = %v, want %v", inv.Escaped, tc.escaped)
			}
			if inv.Context != tc.wantContext {
				t.Errorf("Context = %+v, want %+v", inv.Context, tc.wantContext)
			}
			if gotTags := inv.Tags.Keys(); !slices.Equal(gotTags, tc.wantTags) {
				t.Errorf("Tags.Keys() = %v, want %v", gotTags, tc.wantTags)
			}
			if gotBare := inv.Tags.BareKeys(); !slices.Equal(gotBare, tc.wantBare) {
				t.Errorf("Tags.BareKeys() = %v, want %v", gotBare, tc.wantBare)
			}
			for k, wantV := range tc.wantLabel {
				if gotV := inv.Tags.Values(k); !reflect.DeepEqual(gotV, wantV) {
					t.Errorf("Tags.Values(%q) = %v, want %v", k, gotV, wantV)
				}
			}
		})
	}
}

func TestExtractURLs(t *testing.T) {
	ref := "check https://example.com/a and https://example.com/b"
	msg := "also `https://example.com/b` and https://arxiv.org/pdf/2401.00001"
	got := ExtractURLs(ref, msg)
	want := []string{
		"https://example.com/a",
		"https://example.com/b",
		"https://arxiv.org/pdf/2401.00001",
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("ExtractURLs = %v, want %v", got, want)
	}

	punctGot := ExtractURLs("", "看下 https://en.wikipedia.org/wiki/Go_(programming_language) 和 (https://example.com/x)，还有 https://example.com/y。")
	punctWant := []string{
		"https://en.wikipedia.org/wiki/Go_(programming_language)",
		"https://example.com/x",
		"https://example.com/y",
	}
	if !reflect.DeepEqual(punctGot, punctWant) {
		t.Fatalf("ExtractURLs punct = %v, want %v", punctGot, punctWant)
	}
}

func BenchmarkParse(b *testing.B) {
	req := model.Request{
		QQ:    "123456",
		Group: "g1",
		Msg:   "/gpt#sys#compiler:gcc#args:-O2> explain https://example.com/a",
		Ref:   "see https://example.com/b",
	}
	for b.Loop() {
		if _, err := Parse(req); err != nil {
			b.Fatal(err)
		}
	}
}

func FuzzParse(f *testing.F) {
	seeds := []string{
		"",
		"ping",
		"/g hello world",
		"/gpt#sys#compiler:gcc#args:-O2> explain https://example.com",
		"/g<12> summarize",
		"/g<bad> hello",
		"/g# ping",
		"# ping",
		"#tag1#tag2 hello",
		"/g #include <stdio.h>",
		">= 5",
		"///a/b/c",
	}
	for _, s := range seeds {
		f.Add(s, "ref text")
	}
	f.Fuzz(func(t *testing.T, msg, ref string) {
		inv, err := Parse(model.Request{Msg: msg, Ref: ref})
		if err != nil {
			return
		}
		// Property 1: round-trip duality for canonical non-empty headers.
		if hdr := FormatHeader(inv); hdr != "" {
			rebuilt := hdr
			if inv.Msg != "" {
				rebuilt += " " + inv.Msg
			}
			inv2, err2 := Parse(model.Request{Msg: rebuilt, Ref: ref})
			if err2 != nil {
				t.Fatalf("round-trip Parse(%q) failed: %v (orig=%q)", rebuilt, err2, msg)
			}
			if inv2.Name != inv.Name ||
				inv2.Escaped != inv.Escaped ||
				inv2.Context != inv.Context ||
				!slices.Equal(inv2.Tags.Keys(), inv.Tags.Keys()) ||
				!slices.Equal(inv2.Tags.BareKeys(), inv.Tags.BareKeys()) {
				t.Fatalf("round-trip mismatch:\n orig=%#v\n  got=%#v", inv, inv2)
			}
		}

		// Property 2: body isolation theorem — arbitrary body after "/route " is never parsed as header.
		if inv.Name != "" && !strings.ContainsAny(inv.Name, "<>#") && !strings.ContainsFunc(inv.Name, unicode.IsSpace) {
			trimmed := strings.TrimLeftFunc(msg, unicode.IsSpace)
			iso, isoErr := Parse(model.Request{Msg: "/" + inv.Name + " " + msg})
			if isoErr != nil {
				t.Fatalf("body isolation failed for route=%q msg=%q: %v", inv.Name, msg, isoErr)
			}
			if iso.Name != inv.Name || iso.Msg != trimmed || iso.Context.Enabled() || iso.Escaped || len(iso.Tags.Keys()) != 0 {
				t.Fatalf("body leaked into header: route=%q msg=%q got=%#v", inv.Name, msg, iso)
			}
		}
	})
}

func FuzzExtractURLs(f *testing.F) {
	f.Add("see https://example.com/a", "also https://arxiv.org/pdf/2401.00001")
	f.Add("", "http://invalid host https://x.test/path?q=1&k=2")
	f.Fuzz(func(_ *testing.T, ref, msg string) {
		_ = ExtractURLs(ref, msg)
	})
}

func TestTagSetAlgebraicLaws(t *testing.T) {
	makeSet := func(fn func(*TagSetBuilder)) *TagSet {
		b := NewTagSetBuilder()
		fn(b)
		return b.Build()
	}
	a := makeSet(func(b *TagSetBuilder) {
		b.AddBare("concise")
		b.AddLabel("ratio", "16:9")
	})
	b := makeSet(func(b *TagSetBuilder) {
		b.AddLabel("ratio", "1:1")
		b.AddBare("search")
	})
	c := makeSet(func(b *TagSetBuilder) {
		b.AddBare("concise")
		b.AddLabel("size", "2K")
	})
	empty := NewTagSet()

	// Identity: nil/empty ⊕ a == a == a ⊕ empty
	if !reflect.DeepEqual(empty.Merge(a).Entries(), a.Entries()) {
		t.Fatalf("left identity failed: got=%#v want=%#v", empty.Merge(a).Entries(), a.Entries())
	}
	if !reflect.DeepEqual(a.Merge(nil).Entries(), a.Entries()) {
		t.Fatalf("right identity failed: got=%#v want=%#v", a.Merge(nil).Entries(), a.Entries())
	}

	// Associativity: (a ⊕ b) ⊕ c == a ⊕ (b ⊕ c)
	lhs := a.Merge(b).Merge(c)
	rhs := a.Merge(b.Merge(c))
	if !reflect.DeepEqual(lhs.Entries(), rhs.Entries()) {
		t.Fatalf("associativity failed:\n lhs=%#v\n rhs=%#v", lhs.Entries(), rhs.Entries())
	}

	// Without is pure (never mutates receiver) and drops excluded keys.
	filtered := lhs.Without("ratio", "search")
	if filtered.Has("ratio") || filtered.Has("search") {
		t.Fatalf("Without retained omitted keys: %#v", filtered.Entries())
	}
	if !lhs.Has("ratio") || !a.HasBare("concise") {
		t.Fatal("Without/Merge mutated source TagSet")
	}
}

func TestParseAttachmentAndContextDirective(t *testing.T) {
	inv, err := Parse(model.Request{Msg: "/g hi", ImageData: []byte("png"), Image: "https://ignored.example/x.png"})
	if err != nil {
		t.Fatal(err)
	}
	if inp, ok := inv.Attachment.(model.InlineFilePart); !ok || inp.MediaType != "application/octet-stream" {
		t.Fatalf("inline Attachment = %#v, want InlineFilePart with default MIME", inv.Attachment)
	}

	inv, err = Parse(model.Request{Msg: "/g hi", Image: " https://example.com/a.png "})
	if err != nil {
		t.Fatal(err)
	}
	if fp, ok := inv.Attachment.(model.FilePart); !ok || fp.URL != "https://example.com/a.png" {
		t.Fatalf("url Attachment = %#v", inv.Attachment)
	}

	inv, err = Parse(model.Request{Msg: "/g hi", Image: "javascript:alert(1)"})
	if err != nil {
		t.Fatal(err)
	}
	if inv.Attachment != nil {
		t.Fatalf("unsupported URL scheme should yield nil Attachment, got %#v", inv.Attachment)
	}

	inv, err = Parse(model.Request{Msg: "/g hi", Image: "data:text/plain,hello"})
	if err != nil {
		t.Fatal(err)
	}
	if inv.Attachment != nil {
		t.Fatalf("non-image data URL should yield nil Attachment, got %#v", inv.Attachment)
	}

	inv, err = Parse(model.Request{Msg: "/g hi", Image: "data:,hello"})
	if err != nil {
		t.Fatal(err)
	}
	if inv.Attachment != nil {
		t.Fatalf("default text/plain data URL should yield nil Attachment, got %#v", inv.Attachment)
	}

	inv, err = Parse(model.Request{Msg: "/g hi", Image: "DATA:IMAGE/JPG;charset=utf-8;base64,AAAA"})
	if err != nil {
		t.Fatal(err)
	}
	if fp, ok := inv.Attachment.(model.FilePart); !ok || fp.MediaType != "image/jpeg" {
		t.Fatalf("image data URL Attachment = %#v, want MediaType=image/jpeg", inv.Attachment)
	}

	inv, err = Parse(model.Request{Msg: "/g hi", Image: "https://example.com/a.webp", ImageMIME: "image/webp"})
	if err != nil {
		t.Fatal(err)
	}
	if fp, ok := inv.Attachment.(model.FilePart); !ok || fp.MediaType != "image/webp" {
		t.Fatalf("http image URL with ImageMIME Attachment = %#v, want MediaType=image/webp", inv.Attachment)
	}

	if (ContextDirective{}).Enabled() {
		t.Fatal("zero ContextDirective must be disabled")
	}
	if _, ok := ContextDefault().Length(); ok {
		t.Fatal("ContextDefault must not report explicit length")
	}
	if n, ok := ContextWithLength(-3).Length(); !ok || n != 0 {
		t.Fatalf("ContextWithLength(-3) = (%d, %v), want (0, true)", n, ok)
	}
	if n, ok := ContextWithLength(99).Length(); !ok || n != MaxContextLength {
		t.Fatalf("ContextWithLength(99) = (%d, %v), want (%d, true)", n, ok, MaxContextLength)
	}
	if _, err := Parse(model.Request{Msg: "/g<43> hi"}); err == nil {
		t.Fatal("expected ContextLength > 42 to fail Parse")
	} else if !errors.Is(err, model.ErrInvalidInput) {
		t.Fatalf("expected ErrInvalidInput, got %v", err)
	} else if pe, ok := errors.AsType[*ParseError](err); !ok || pe.Code != ErrContextRange {
		t.Fatalf("expected ErrContextRange, got %v", err)
	}
	if _, err := Parse(model.Request{Msg: "/g<abc> hi"}); err == nil {
		t.Fatal("expected non-digit ContextLength to fail Parse")
	} else if pe, ok := errors.AsType[*ParseError](err); !ok || pe.Code != ErrContextFormat {
		t.Fatalf("expected ErrContextFormat, got %v", err)
	}
	if _, err := Parse(model.Request{Msg: "/g<9999999999999999999999> hi"}); err == nil {
		t.Fatal("expected oversized ContextLength to fail Parse")
	} else if pe, ok := errors.AsType[*ParseError](err); !ok || pe.Code != ErrContextRange {
		t.Fatalf("expected ErrContextRange for huge digits, got %v", err)
	}
}

func TestFormatHeaderParseRoundTrip(t *testing.T) {
	cases := []string{
		"/g hello world",
		"/gemini/gemini-2.5-pro#concise#ratio:16:9<12> draw a cat",
		"#search#ratio:1:1#ratio:16:9> explain this",
		"/c#a#b:1#b<0> body with   spaces",
		"<42> summarize history",
	}
	for _, raw := range cases {
		inv, err := Parse(model.Request{Msg: raw})
		if err != nil {
			t.Fatalf("Parse(%q) failed: %v", raw, err)
		}
		formatted := FormatHeader(inv)
		reconstructed := formatted
		if inv.Msg != "" {
			reconstructed += " " + inv.Msg
		}
		roundTripped, err := Parse(model.Request{Msg: reconstructed})
		if err != nil {
			t.Fatalf("round-trip Parse(%q) failed: %v", reconstructed, err)
		}
		if roundTripped.Name != inv.Name ||
			roundTripped.Context != inv.Context ||
			roundTripped.Msg != inv.Msg ||
			!reflect.DeepEqual(roundTripped.Tags.Entries(), inv.Tags.Entries()) {
			t.Fatalf("round-trip mismatch for %q:\n got  %#v\n want %#v", raw, roundTripped, inv)
		}
	}
}

func FuzzParseFormatRetract(f *testing.F) {
	f.Add("/g hello world")
	f.Add("/gemini/gemini-2.5-pro#concise#ratio:16:9<12> draw")
	f.Add(">")
	f.Add("#")
	f.Add("/ /g tricky")
	f.Add("plain text")
	f.Fuzz(func(t *testing.T, raw string) {
		inv1, err := Parse(model.Request{Msg: raw})
		if err != nil {
			return
		}
		formatted := FormatInvocation(inv1)
		inv2, err := Parse(model.Request{Msg: formatted})
		if err != nil {
			t.Fatalf("retract parse failed on %q (formatted %q): %v", raw, formatted, err)
		}
		if inv2.Name != inv1.Name ||
			inv2.Context != inv1.Context ||
			inv2.Msg != inv1.Msg ||
			inv2.Escaped != inv1.Escaped ||
			!reflect.DeepEqual(inv2.Tags.Entries(), inv1.Tags.Entries()) {
			t.Fatalf("retract violation for %q -> %q:\n inv1=%#v\n inv2=%#v", raw, formatted, inv1, inv2)
		}
	})
}
