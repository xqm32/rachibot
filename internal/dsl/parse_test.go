package dsl

import (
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
		wantContext bool
		wantCtxLen  *int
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
			wantMsg:     "context",
			wantTags:    []string{},
			wantContext: true,
		},
		{
			name:        "slash gt context bare",
			req:         model.Request{Msg: "/g>"},
			wantName:    "g",
			wantMsg:     "context",
			wantTags:    []string{},
			wantContext: true,
		},
		{
			name:        "gt context with prompt",
			req:         model.Request{Msg: "/g> explain this"},
			wantName:    "g",
			wantMsg:     "explain this",
			wantTags:    []string{},
			wantContext: true,
		},
		{
			name:        "tag and gt context with prompt",
			req:         model.Request{Msg: "/g#concise> explain this"},
			wantName:    "g",
			wantMsg:     "explain this",
			wantTags:    []string{"concise"},
			wantBare:    []string{"concise"},
			wantContext: true,
		},
		{
			name:        "lt len context",
			req:         model.Request{Msg: "/g<12> summarize"},
			wantName:    "g",
			wantMsg:     "summarize",
			wantTags:    []string{},
			wantContext: true,
			wantCtxLen:  new(12),
		},
		{
			name:        "tag and lt len context",
			req:         model.Request{Msg: "/g#concise<5> summarize"},
			wantName:    "g",
			wantMsg:     "summarize",
			wantTags:    []string{"concise"},
			wantBare:    []string{"concise"},
			wantContext: true,
			wantCtxLen:  new(5),
		},
		{
			name:    "invalid lt syntax with slash",
			req:     model.Request{Msg: "/g<abc> hello"},
			wantErr: true,
		},
		{
			name:    "invalid lt syntax standalone",
			req:     model.Request{Msg: "<abc> hello"},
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
				t.Errorf("Context = %v, want %v", inv.Context, tc.wantContext)
			}
			if !reflect.DeepEqual(inv.ContextLength, tc.wantCtxLen) {
				t.Errorf("ContextLength = %v, want %v", inv.ContextLength, tc.wantCtxLen)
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
				!reflect.DeepEqual(inv2.ContextLength, inv.ContextLength) ||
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
			if iso.Name != inv.Name || iso.Msg != trimmed || iso.Context || iso.Escaped || len(iso.Tags.Keys()) != 0 {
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
	makeSet := func(fn func(*TagSet)) *TagSet {
		s := NewTagSet()
		fn(s)
		return s
	}
	a := makeSet(func(s *TagSet) {
		s.AddBare("concise")
		s.AddLabel("ratio", "16:9")
	})
	b := makeSet(func(s *TagSet) {
		s.AddLabel("ratio", "1:1")
		s.AddBare("search")
	})
	c := makeSet(func(s *TagSet) {
		s.AddBare("concise")
		s.AddLabel("size", "2K")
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
