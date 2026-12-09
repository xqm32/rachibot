package provider

import (
	"reflect"
	"testing"
)

func TestParseTarget(t *testing.T) {
	tests := []struct {
		raw  string
		want Target
	}{
		{
			raw:  "gemini/gemini-4-neon$xhigh",
			want: GeminiTarget{Raw: "gemini/gemini-4-neon$xhigh", Model: "gemini-4-neon", Variant: "xhigh"},
		},
		{
			raw:  "gemini/gemini-2.5-pro",
			want: GeminiTarget{Raw: "gemini/gemini-2.5-pro", Model: "gemini-2.5-pro"},
		},
		{
			raw:  "opencode/anthropic/claude-sonnet-4$high",
			want: OpenCodeTarget{Raw: "opencode/anthropic/claude-sonnet-4$high", Provider: "anthropic", Model: "claude-sonnet-4", Variant: "high"},
		},
		{
			raw:  "opencode/openrouter/openai/gpt-5$xhigh",
			want: OpenCodeTarget{Raw: "opencode/openrouter/openai/gpt-5$xhigh", Provider: "openrouter", Model: "openai/gpt-5", Variant: "xhigh"},
		},
		{
			raw:  "opencode/anthropic/claude-sonnet-4/high",
			want: OpenCodeTarget{Raw: "opencode/anthropic/claude-sonnet-4/high", Provider: "anthropic", Model: "claude-sonnet-4", Variant: "high"},
		},
		{
			raw:  "opencode/openai/gpt-5",
			want: OpenCodeTarget{Raw: "opencode/openai/gpt-5", Provider: "openai", Model: "gpt-5"},
		},
		{
			raw:  "agent/anthropic/claude-opus-4@anthropic$high",
			want: OpenRouterTarget{Raw: "agent/anthropic/claude-opus-4@anthropic$high", Model: "anthropic/claude-opus-4", Provider: "anthropic", Variant: "high", AgentMode: true},
		},
		{
			raw:  "jev/openai/gpt-5",
			want: JevTarget{Raw: "jev/openai/gpt-5", Model: "openai/gpt-5"},
		},
		{
			raw:  "google/gemini-2.5-pro@google-ai-studio$medium",
			want: OpenRouterTarget{Raw: "google/gemini-2.5-pro@google-ai-studio$medium", Model: "google/gemini-2.5-pro", Provider: "google-ai-studio", Variant: "medium"},
		},
		{
			raw:  "deepseek/deepseek-r1$high",
			want: OpenRouterTarget{Raw: "deepseek/deepseek-r1$high", Model: "deepseek/deepseek-r1", Variant: "high"},
		},
	}

	for _, tc := range tests {
		t.Run(tc.raw, func(t *testing.T) {
			got, err := ParseTarget(tc.raw)
			if err != nil {
				t.Fatalf("ParseTarget(%q) unexpected error: %v", tc.raw, err)
			}
			if !reflect.DeepEqual(got, tc.want) {
				t.Fatalf("ParseTarget(%q) = %#v, want %#v", tc.raw, got, tc.want)
			}
			if got.Backend() != tc.want.Backend() || got.ModelID() != tc.want.ModelID() || got.RawSpec() != tc.want.RawSpec() {
				t.Fatalf("Target accessors mismatch: %#v", got)
			}
		})
	}

	for _, invalid := range []string{"", "   ", "/", "gemini/", "agent/", "jev/", "opencode/anthropic", "openai//gpt-5", "openai/"} {
		if _, err := ParseTarget(invalid); err == nil {
			t.Fatalf("expected error for invalid target %q", invalid)
		}
	}
}

func TestIsGeminiImageModel(t *testing.T) {
	tests := []struct {
		model string
		want  bool
	}{
		{"gemini-nano-banana-3", true},
		{"gemini-nano-banana-2.1", true},
		{"nano-banana-pro-preview", true},
		{"gemini-3-pro-image-preview", true},
		{"gemini-3.1-flash-image", true},
		{"gemini-2.5-flash-image", true},
		{"  Nano-Banana-3  ", true},
		{"gemini-2.5-pro", false},
		{"gemini-3-flash-preview", false},
		{"", false},
	}
	for _, tc := range tests {
		if got := IsGeminiImageModel(tc.model); got != tc.want {
			t.Errorf("IsGeminiImageModel(%q) = %v, want %v", tc.model, got, tc.want)
		}
	}
}

func TestImageOptionsMonoidLaws(t *testing.T) {
	var zero ImageOptions
	if !zero.IsZero() {
		t.Fatal("zero ImageOptions must report IsZero() == true")
	}
	a := ImageOptions{AspectRatio: "16:9", Search: false}
	b := ImageOptions{AspectRatio: "1:1", ImageSize: "2K", Search: true}
	c := ImageOptions{Background: "transparent", Task: "svg"}

	if !reflect.DeepEqual(zero.Merge(a), a) || !reflect.DeepEqual(a.Merge(zero), a) {
		t.Fatalf("ImageOptions identity law failed")
	}
	lhs := a.Merge(b).Merge(c)
	rhs := a.Merge(b.Merge(c))
	if !reflect.DeepEqual(lhs, rhs) {
		t.Fatalf("ImageOptions associativity failed: lhs=%+v rhs=%+v", lhs, rhs)
	}
	if lhs.IsZero() {
		t.Fatal("non-zero merged ImageOptions must report IsZero() == false")
	}
}
