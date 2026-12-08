package dsl

import (
	"reflect"
	"testing"

	"github.com/xqm32/rachibot/internal/model"
)

func TestParse(t *testing.T) {
	tests := []struct {
		name      string
		req       model.Request
		wantName  string
		wantMsg   string
		wantTags  []string
		wantLabel map[string][]string
		escaped   bool
		wantErr   bool
	}{
		{
			name:     "slash alias and prompt",
			req:      model.Request{Msg: "/g hello world"},
			wantName: "g",
			wantMsg:  "hello world",
			wantTags: []string{},
		},
		{
			name:     "multiple tags and labels",
			req:      model.Request{Msg: "/gpt #sys#compiler:gcc#args:-O2#args:-Wall compile int main(){}"},
			wantName: "gpt",
			wantMsg:  "compile int main(){}",
			wantTags: []string{"sys", "compiler", "args"},
			wantLabel: map[string][]string{
				"sys":      nil,
				"compiler": {"gcc"},
				"args":     {"-O2", "-Wall"},
			},
		},
		{
			name:     "gt context bare",
			req:      model.Request{Msg: "/g >"},
			wantName: "g",
			wantMsg:  "context",
			wantTags: []string{"context"},
		},
		{
			name:     "gt context with prompt",
			req:      model.Request{Msg: "/g > explain this"},
			wantName: "g",
			wantMsg:  "explain this",
			wantTags: []string{"context"},
		},
		{
			name:     "lt len context",
			req:      model.Request{Msg: "/g <12> summarize"},
			wantName: "g",
			wantMsg:  "summarize",
			wantTags: []string{"context"},
			wantLabel: map[string][]string{
				"context": {"12"},
			},
		},
		{
			name:    "invalid lt syntax",
			req:     model.Request{Msg: "/g <abc> hello"},
			wantErr: true,
		},
		{
			name:     "bare hash escapes command",
			req:      model.Request{Msg: "/g # ping"},
			wantName: "g",
			wantMsg:  "ping",
			wantTags: []string{""},
			escaped:  true,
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
			if gotTags := inv.Tags.Values(); !reflect.DeepEqual(gotTags, tc.wantTags) {
				t.Errorf("Tags = %v, want %v", gotTags, tc.wantTags)
			}
			for k, wantV := range tc.wantLabel {
				if !reflect.DeepEqual(inv.Labels[k], wantV) {
					t.Errorf("Labels[%q] = %v, want %v", k, inv.Labels[k], wantV)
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
		Msg:   "/gpt #sys#compiler:gcc#args:-O2 > explain https://example.com/a",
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
		"/gpt #sys#compiler:gcc#args:-O2 > explain https://example.com",
		"/g <12> summarize",
		"/g <bad> hello",
		"/g # ping",
		"#tag1#tag2 hello",
		"///a/b/c",
	}
	for _, s := range seeds {
		f.Add(s, "ref text")
	}
	f.Fuzz(func(_ *testing.T, msg, ref string) {
		_, _ = Parse(model.Request{Msg: msg, Ref: ref})
	})
}

func FuzzExtractURLs(f *testing.F) {
	f.Add("see https://example.com/a", "also https://arxiv.org/pdf/2401.00001")
	f.Add("", "http://invalid host https://x.test/path?q=1&k=2")
	f.Fuzz(func(_ *testing.T, ref, msg string) {
		_ = ExtractURLs(ref, msg)
	})
}
