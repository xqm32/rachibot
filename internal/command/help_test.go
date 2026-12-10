package command

import (
	"reflect"
	"strings"
	"testing"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
)

func TestPromptDeltaAndImageHintMonoidLaws(t *testing.T) {
	h1 := ImageHint{AspectRatio: "3:4"}
	h2 := ImageHint{ImageSize: "2K", AspectRatio: "16:9", Search: true}
	h3 := ImageHint{Background: "transparent", Task: "svg"}
	zeroH := ImageHint{}

	if got := zeroH.Merge(h1); !reflect.DeepEqual(got, h1) {
		t.Fatalf("left identity failed: %+v != %+v", got, h1)
	}
	if got := h1.Merge(zeroH); !reflect.DeepEqual(got, h1) {
		t.Fatalf("right identity failed: %+v != %+v", got, h1)
	}
	if lhs, rhs := h1.Merge(h2).Merge(h3), h1.Merge(h2.Merge(h3)); !reflect.DeepEqual(lhs, rhs) {
		t.Fatalf("ImageHint associativity failed: %+v != %+v", lhs, rhs)
	}

	s1, s2, s3 := "one", "two", "three"
	d1 := PromptDelta{
		Parts:              []model.Part{model.TextPart{Text: "p1"}},
		ExtraTags:          []string{"t1"},
		InlineInstructions: []string{"i1"},
		ConsumedTags:       []string{"c1"},
		RouteOverride:      "r1",
		MsgOverride:        &s1,
		DefaultImageOpts:   h1,
		FallbackText:       "fb1",
		SkipContext:        false,
	}
	d2 := PromptDelta{
		Parts:              []model.Part{model.TextPart{Text: "p2"}},
		ExtraTags:          []string{"t2"},
		InlineInstructions: []string{"i2"},
		ConsumedTags:       []string{"c2"},
		RouteOverride:      "r2",
		MsgOverride:        &s2,
		DefaultImageOpts:   h2,
		FallbackText:       "fb2",
		SkipContext:        true,
	}
	d3 := PromptDelta{
		Parts:            []model.Part{model.TextPart{Text: "p3"}},
		MsgOverride:      &s3,
		DefaultImageOpts: h3,
	}
	zeroD := PromptDelta{}

	if got := zeroD.Merge(d1); !reflect.DeepEqual(got, d1) {
		t.Fatalf("PromptDelta left identity failed: %+v != %+v", got, d1)
	}
	if got := d1.Merge(zeroD); !reflect.DeepEqual(got, d1) {
		t.Fatalf("PromptDelta right identity failed: %+v != %+v", got, d1)
	}
	if lhs, rhs := d1.Merge(d2).Merge(d3), d1.Merge(d2.Merge(d3)); !reflect.DeepEqual(lhs, rhs) {
		t.Fatalf("PromptDelta associativity failed:\nlhs=%+v\nrhs=%+v", lhs, rhs)
	}
}

func TestEnrichHelpModes(t *testing.T) {
	ctx := t.Context()

	t.Run("default bare help generates Nano Banana 3 infographic", func(t *testing.T) {
		kv := newMemKV()
		d := &Deps{KV: kv}
		inv, err := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "help"})
		if err != nil {
			t.Fatalf("dsl.Parse error: %v", err)
		}
		out, err := RunEnrichers(ctx, d, inv)
		if err != nil {
			t.Fatalf("RunEnrichers error: %v", err)
		}
		cont, ok := out.(ContinueOutcome)
		if !ok {
			t.Fatalf("expected ContinueOutcome, got %#v", out)
		}
		if cont.Delta.RouteOverride != DefaultHelpImageModel {
			t.Fatalf("RouteOverride = %q, want %q", cont.Delta.RouteOverride, DefaultHelpImageModel)
		}
		if cont.Delta.DefaultImageOpts != (ImageHint{AspectRatio: "3:4", ImageSize: "2K"}) {
			t.Fatalf("DefaultImageOpts = %+v, want 3:4 / 2K", cont.Delta.DefaultImageOpts)
		}
		if !cont.Delta.SkipContext {
			t.Fatal("expected SkipContext=true")
		}
		if !strings.Contains(cont.Delta.FallbackText, "rachibot Command & Syntax Reference") {
			t.Fatalf("unexpected FallbackText: %q", cont.Delta.FallbackText)
		}
		if cont.Delta.MsgOverride == nil || *cont.Delta.MsgOverride != "" {
			t.Fatalf("MsgOverride = %v, want empty string pointer", cont.Delta.MsgOverride)
		}
		if len(cont.Delta.InlineInstructions) == 0 || len(cont.Delta.Parts) != 1 {
			t.Fatalf("expected inline instructions and 1 prompt part, got inst=%d parts=%d",
				len(cont.Delta.InlineInstructions), len(cont.Delta.Parts))
		}
		tp, ok := cont.Delta.Parts[0].(model.TextPart)
		if !ok || !strings.Contains(tp.Text, "rachibot 命令速查卡") {
			t.Fatalf("unexpected prompt part: %#v", cont.Delta.Parts[0])
		}
	})

	t.Run("help with topic focus forwards focus into visual prompt", func(t *testing.T) {
		kv := newMemKV()
		d := &Deps{KV: kv}
		inv, err := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "help todo和赛博朋克风格"})
		if err != nil {
			t.Fatalf("dsl.Parse error: %v", err)
		}
		out, err := RunEnrichers(ctx, d, inv)
		if err != nil {
			t.Fatalf("RunEnrichers error: %v", err)
		}
		cont := out.(ContinueOutcome)
		tp := cont.Delta.Parts[0].(model.TextPart)
		if !strings.Contains(tp.Text, "<user_focus>") || !strings.Contains(tp.Text, "todo和赛博朋克风格") {
			t.Fatalf("expected user focus in visual prompt, got %q", tp.Text)
		}
	})

	t.Run("help-image alias and tag overrides in Redis", func(t *testing.T) {
		kv := newMemKV()
		_ = kv.Set(ctx, store.AliasKey("help-image"), "gemini/nano-banana-pro-preview")
		_ = kv.Set(ctx, store.TagKey("help-image"), "Extra Dark Mode Hint")
		d := &Deps{KV: kv}
		inv, err := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "help"})
		if err != nil {
			t.Fatalf("dsl.Parse error: %v", err)
		}
		out, err := RunEnrichers(ctx, d, inv)
		if err != nil {
			t.Fatalf("RunEnrichers error: %v", err)
		}
		cont := out.(ContinueOutcome)
		if cont.Delta.RouteOverride != "help-image" {
			t.Fatalf("RouteOverride = %q, want help-image", cont.Delta.RouteOverride)
		}
		if len(cont.Delta.InlineInstructions) != 2 || cont.Delta.InlineInstructions[1] != "Extra Dark Mode Hint" {
			t.Fatalf("unexpected InlineInstructions: %q", cont.Delta.InlineInstructions)
		}
	})

	t.Run("text and raw modes short-circuit with helpMarkdown", func(t *testing.T) {
		kv := newMemKV()
		_ = kv.Set(ctx, store.AliasKey("help"), "openai/gpt-5")
		d := &Deps{KV: kv}

		for _, msg := range []string{"help text", "help raw", "help #text", "help #raw", "help 文字", "#text help", "#raw help"} {
			inv, err := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: msg})
			if err != nil {
				t.Fatalf("dsl.Parse(%q) error: %v", msg, err)
			}
			out, err := RunEnrichers(ctx, d, inv)
			if err != nil {
				t.Fatalf("RunEnrichers(%q) error: %v", msg, err)
			}
			sc, ok := out.(ShortCircuitOutcome)
			if !ok {
				t.Fatalf("msg=%q expected ShortCircuitOutcome, got %#v", msg, out)
			}
			if got := model.ResponseText(sc.Response); got != helpMarkdown {
				t.Fatalf("msg=%q response mismatch", msg)
			}
		}
	})

	t.Run("text question routes through help alias when configured", func(t *testing.T) {
		kv := newMemKV()
		_ = kv.Set(ctx, store.AliasKey("help"), "openai/gpt-5")
		d := &Deps{KV: kv}

		inv, err := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "#text help todo怎么用"})
		if err != nil {
			t.Fatalf("dsl.Parse error: %v", err)
		}
		out, err := RunEnrichers(ctx, d, inv)
		if err != nil {
			t.Fatalf("RunEnrichers error: %v", err)
		}
		cont, ok := out.(ContinueOutcome)
		if !ok {
			t.Fatalf("expected ContinueOutcome, got %#v", out)
		}
		if cont.Delta.RouteOverride != "help" {
			t.Fatalf("RouteOverride = %q, want help", cont.Delta.RouteOverride)
		}
		if cont.Delta.MsgOverride == nil || *cont.Delta.MsgOverride != "todo怎么用" {
			t.Fatalf("MsgOverride = %v, want todo怎么用", cont.Delta.MsgOverride)
		}
		if !cont.Delta.SkipContext {
			t.Fatal("expected SkipContext=true")
		}
		if len(cont.Delta.ConsumedTags) != 2 {
			t.Fatalf("ConsumedTags = %v, want [text raw]", cont.Delta.ConsumedTags)
		}
	})

	t.Run("text question without help alias short-circuits to helpMarkdown", func(t *testing.T) {
		d := &Deps{KV: newMemKV()}
		inv, err := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "help text todo怎么用"})
		if err != nil {
			t.Fatalf("dsl.Parse error: %v", err)
		}
		out, err := RunEnrichers(ctx, d, inv)
		if err != nil {
			t.Fatalf("RunEnrichers error: %v", err)
		}
		sc, ok := out.(ShortCircuitOutcome)
		if !ok || model.ResponseText(sc.Response) != helpMarkdown {
			t.Fatalf("expected ShortCircuitOutcome(helpMarkdown), got %#v", out)
		}
	})

	t.Run("explicit text vs image model overrides", func(t *testing.T) {
		kv := newMemKV()
		_ = kv.Set(ctx, store.AliasKey("g"), "openai/gpt-5")
		_ = kv.Set(ctx, store.AliasKey("nb"), "gemini/gemini-nano-banana-3")
		d := &Deps{KV: kv}

		// Explicit text model -> Q&A text mode without RouteOverride or Redis #help tag.
		invText, _ := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "/g help todo怎么用"})
		outText, err := RunEnrichers(ctx, d, invText)
		if err != nil {
			t.Fatalf("RunEnrichers(/g help) error: %v", err)
		}
		contText := outText.(ContinueOutcome)
		if contText.Delta.RouteOverride != "" {
			t.Fatalf("explicit /g should keep RouteOverride empty, got %q", contText.Delta.RouteOverride)
		}
		if !contText.Delta.DefaultImageOpts.IsZero() {
			t.Fatalf("explicit text model should not set DefaultImageOpts: %+v", contText.Delta.DefaultImageOpts)
		}
		if contText.Delta.MsgOverride == nil || *contText.Delta.MsgOverride != "todo怎么用" {
			t.Fatalf("MsgOverride = %v, want todo怎么用", contText.Delta.MsgOverride)
		}

		// Explicit image model -> image mode preserving explicit route.
		invImg, _ := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "/nb help"})
		outImg, err := RunEnrichers(ctx, d, invImg)
		if err != nil {
			t.Fatalf("RunEnrichers(/nb help) error: %v", err)
		}
		contImg := outImg.(ContinueOutcome)
		if contImg.Delta.RouteOverride != "" {
			t.Fatalf("explicit /nb should keep RouteOverride empty, got %q", contImg.Delta.RouteOverride)
		}
		if contImg.Delta.DefaultImageOpts != (ImageHint{AspectRatio: "3:4", ImageSize: "2K"}) {
			t.Fatalf("expected default 3:4 / 2K on explicit image model, got %+v", contImg.Delta.DefaultImageOpts)
		}
	})
}
