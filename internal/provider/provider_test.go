package provider

import "testing"

func TestParseModelSpec(t *testing.T) {
	tests := []struct {
		raw      string
		prefix   string
		model    string
		provider string
		variant  string
	}{
		{
			raw:     "gemini/gemini-4-neon$xhigh",
			prefix:  "gemini",
			model:   "gemini-4-neon",
			variant: "xhigh",
		},
		{
			raw:    "gemini/gemini-2.5-pro",
			prefix: "gemini",
			model:  "gemini-2.5-pro",
		},
		{
			raw:      "opencode/anthropic/claude-sonnet-4$high",
			prefix:   "opencode",
			provider: "anthropic",
			model:    "claude-sonnet-4",
			variant:  "high",
		},
		{
			raw:      "opencode/openrouter/openai/gpt-5$xhigh",
			prefix:   "opencode",
			provider: "openrouter",
			model:    "openai/gpt-5",
			variant:  "xhigh",
		},
		{
			raw:      "opencode/anthropic/claude-sonnet-4/high",
			prefix:   "opencode",
			provider: "anthropic",
			model:    "claude-sonnet-4",
			variant:  "high",
		},
		{
			raw:      "opencode/openai/gpt-5",
			prefix:   "opencode",
			provider: "openai",
			model:    "gpt-5",
		},
		{
			raw:      "agent/anthropic/claude-opus-4@anthropic$high",
			prefix:   "agent",
			model:    "anthropic/claude-opus-4",
			provider: "anthropic",
			variant:  "high",
		},
		{
			raw:    "jev/openai/gpt-5",
			prefix: "jev",
			model:  "openai/gpt-5",
		},
		{
			raw:      "google/gemini-2.5-pro@google-ai-studio$medium",
			prefix:   "openrouter",
			model:    "google/gemini-2.5-pro",
			provider: "google-ai-studio",
			variant:  "medium",
		},
		{
			raw:     "deepseek/deepseek-r1$high",
			prefix:  "openrouter",
			model:   "deepseek/deepseek-r1",
			variant: "high",
		},
	}

	for _, tc := range tests {
		t.Run(tc.raw, func(t *testing.T) {
			got := ParseModelSpec(tc.raw)
			if got.Prefix != tc.prefix || got.Model != tc.model || got.Provider != tc.provider || got.Variant != tc.variant {
				t.Fatalf("ParseModelSpec(%q) = %+v, want prefix=%q model=%q provider=%q variant=%q",
					tc.raw, got, tc.prefix, tc.model, tc.provider, tc.variant)
			}
		})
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
