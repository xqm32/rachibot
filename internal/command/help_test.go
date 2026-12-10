package command

import (
	"reflect"
	"slices"
	"strings"
	"testing"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
)

func TestPromptDeltaExtraTagsAndSkipContextMonoid(t *testing.T) {
	s1, s2, s3 := "one", "two", "three"
	d1 := PromptDelta{
		Parts:              []model.Part{model.TextPart{Text: "p1"}},
		ExtraTags:          dsl.TagSetFromBare("t1"),
		InlineInstructions: []string{"i1"},
		ConsumedTags:       []string{"c1"},
		RouteOverride:      "r1",
		MsgOverride:        &s1,
		ImageCache:         ImageCachePolicy{Namespace: "help"},
		SkipContext:        false,
	}
	d2 := PromptDelta{
		Parts:              []model.Part{model.TextPart{Text: "p2"}},
		ExtraTags:          defaultHelpImageTags,
		InlineInstructions: []string{"i2"},
		ConsumedTags:       []string{"c2"},
		RouteOverride:      "r2",
		MsgOverride:        &s2,
		ImageCache:         ImageCachePolicy{Namespace: "other", Refresh: true},
		SkipContext:        true,
	}
	d3 := PromptDelta{
		Parts:       []model.Part{model.TextPart{Text: "p3"}},
		MsgOverride: &s3,
	}
	var zeroD PromptDelta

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
		if ratio, ok := cont.Delta.ExtraTags.First("ratio"); !ok || ratio != "3:4" {
			t.Fatalf("ExtraTags ratio = (%q, %v), want 3:4", ratio, ok)
		}
		if size, ok := cont.Delta.ExtraTags.First("size"); !ok || size != "2K" {
			t.Fatalf("ExtraTags size = (%q, %v), want 2K", size, ok)
		}
		if !cont.Delta.SkipContext {
			t.Fatal("expected SkipContext=true")
		}
		if cont.Delta.ImageCache != (ImageCachePolicy{Namespace: "help", Refresh: false}) {
			t.Fatalf("ImageCache = %+v, want {Namespace: help, Refresh: false}", cont.Delta.ImageCache)
		}
		if cont.Delta.MsgOverride == nil || *cont.Delta.MsgOverride != "" {
			t.Fatalf("MsgOverride = %v, want empty string pointer", cont.Delta.MsgOverride)
		}
		if len(cont.Delta.InlineInstructions) == 0 || len(cont.Delta.Parts) != 1 {
			t.Fatalf("expected inline instructions and 1 prompt part, got inst=%d parts=%d",
				len(cont.Delta.InlineInstructions), len(cont.Delta.Parts))
		}
		tp, ok := cont.Delta.Parts[0].(model.TextPart)
		if !ok || !strings.Contains(tp.Text, helpMarkdownZh) {
			t.Fatalf("expected helpMarkdownZh inside prompt part, got %#v", cont.Delta.Parts[0])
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
		if cont.Delta.ImageCache != (ImageCachePolicy{}) {
			t.Fatalf("custom focus help must not enable caching, got %+v", cont.Delta.ImageCache)
		}
	})

	t.Run("fresh and refresh modes set ImageCache.Refresh and consume tags", func(t *testing.T) {
		kv := newMemKV()
		d := &Deps{KV: kv}
		for _, msg := range []string{"help fresh", "help refresh", "#fresh help", "#refresh help"} {
			inv, err := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: msg})
			if err != nil {
				t.Fatalf("dsl.Parse(%q) error: %v", msg, err)
			}
			out, err := RunEnrichers(ctx, d, inv)
			if err != nil {
				t.Fatalf("RunEnrichers(%q) error: %v", msg, err)
			}
			cont, ok := out.(ContinueOutcome)
			if !ok {
				t.Fatalf("msg=%q expected ContinueOutcome, got %#v", msg, out)
			}
			if cont.Delta.ImageCache != (ImageCachePolicy{Namespace: "help", Refresh: true}) {
				t.Fatalf("msg=%q ImageCache = %+v, want {Namespace: help, Refresh: true}", msg, cont.Delta.ImageCache)
			}
			if !slices.Contains(cont.Delta.ConsumedTags, "fresh") || !slices.Contains(cont.Delta.ConsumedTags, "refresh") {
				t.Fatalf("msg=%q ConsumedTags missing fresh/refresh: %v", msg, cont.Delta.ConsumedTags)
			}
		}
	})

	t.Run("help-image alias and tag overrides in Redis via MGet", func(t *testing.T) {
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

	t.Run("text and raw modes short-circuit with localized help markdown", func(t *testing.T) {
		kv := newMemKV()
		_ = kv.Set(ctx, store.AliasKey("help"), "openai/gpt-5")
		d := &Deps{KV: kv}

		for _, msg := range []string{"help text", "help raw", "#text help", "#raw help"} {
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
			if got := model.ResponseText(sc.Response); got != helpMarkdownZh {
				t.Fatalf("msg=%q response mismatch", msg)
			}
		}

		ctxEn := i18n.WithLocale(ctx, i18n.En)
		invEn, _ := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "help text"})
		outEn, err := RunEnrichers(ctxEn, d, invEn)
		if err != nil {
			t.Fatalf("RunEnrichers(en help text) error: %v", err)
		}
		scEn, ok := outEn.(ShortCircuitOutcome)
		if !ok || model.ResponseText(scEn.Response) != helpMarkdownEn {
			t.Fatalf("expected English help doc, got %#v", outEn)
		}
	})

	t.Run("text question routes through help alias", func(t *testing.T) {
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
		if len(cont.Delta.ConsumedTags) != 5 {
			t.Fatalf("ConsumedTags = %v, want all 5 help tags", cont.Delta.ConsumedTags)
		}
	})

	t.Run("all 5 help tags are consumed across mixed invocations", func(t *testing.T) {
		d := &Deps{KV: newMemKV()}
		for _, msg := range []string{"#fresh help text todo怎么用", "#text#image help todo怎么用", "#text#fresh help 极简风格"} {
			inv, err := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: msg})
			if err != nil {
				t.Fatal(err)
			}
			out, err := RunEnrichers(ctx, d, inv)
			if err != nil {
				t.Fatalf("RunEnrichers(%q) error: %v", msg, err)
			}
			cont := out.(ContinueOutcome)
			for _, tag := range []string{"text", "raw", "image", "fresh", "refresh"} {
				if !slices.Contains(cont.Delta.ConsumedTags, tag) {
					t.Fatalf("%q missing %q in ConsumedTags: %v", msg, tag, cont.Delta.ConsumedTags)
				}
			}
		}
	})

	t.Run("explicit model defaults to text Q&A unless #image is requested", func(t *testing.T) {
		kv := newMemKV()
		d := &Deps{KV: kv}

		invText, _ := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "/g help todo怎么用"})
		outText, err := RunEnrichers(ctx, d, invText)
		if err != nil {
			t.Fatalf("RunEnrichers(/g help) error: %v", err)
		}
		contText := outText.(ContinueOutcome)
		if contText.Delta.RouteOverride != "" {
			t.Fatalf("explicit /g should keep RouteOverride empty, got %q", contText.Delta.RouteOverride)
		}
		if contText.Delta.ExtraTags != nil {
			t.Fatalf("explicit /g should not attach ExtraTags: %+v", contText.Delta.ExtraTags)
		}
		if contText.Delta.MsgOverride == nil || *contText.Delta.MsgOverride != "todo怎么用" {
			t.Fatalf("MsgOverride = %v, want todo怎么用", contText.Delta.MsgOverride)
		}

		invImg, _ := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "/nb#image help"})
		outImg, err := RunEnrichers(ctx, d, invImg)
		if err != nil {
			t.Fatalf("RunEnrichers(/nb#image help) error: %v", err)
		}
		contImg := outImg.(ContinueOutcome)
		if contImg.Delta.RouteOverride != "" {
			t.Fatalf("explicit /nb#image should keep RouteOverride empty, got %q", contImg.Delta.RouteOverride)
		}
		if ratio, ok := contImg.Delta.ExtraTags.First("ratio"); !ok || ratio != "3:4" {
			t.Fatalf("expected default 3:4 on explicit #image, got %q (%v)", ratio, ok)
		}
		if !slices.Contains(contImg.Delta.ConsumedTags, "image") {
			t.Fatalf("expected ConsumedTags to contain image, got %v", contImg.Delta.ConsumedTags)
		}
	})
}
