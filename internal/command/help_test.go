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
		SkipContext:        false,
	}
	d2 := PromptDelta{
		Parts:              []model.Part{model.TextPart{Text: "p2"}},
		ExtraTags:          dsl.TagSetFromBare("t2"),
		InlineInstructions: []string{"i2"},
		ConsumedTags:       []string{"c2"},
		RouteOverride:      "r2",
		MsgOverride:        &s2,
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

	t.Run("bare help, text, and raw modes short-circuit with localized help guide", func(t *testing.T) {
		kv := newMemKV()
		_ = kv.Set(ctx, store.AliasKey("help"), "openai/gpt-5")
		d := &Deps{KV: kv}

		for _, msg := range []string{"help", "help text", "help raw", "#text help", "#raw help"} {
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
		for _, msg := range []string{"help", "help text"} {
			invEn, _ := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: msg})
			outEn, err := RunEnrichers(ctxEn, d, invEn)
			if err != nil {
				t.Fatalf("RunEnrichers(en %q) error: %v", msg, err)
			}
			scEn, ok := outEn.(ShortCircuitOutcome)
			if !ok || model.ResponseText(scEn.Response) != helpMarkdownEn {
				t.Fatalf("expected English help doc for %q, got %#v", msg, outEn)
			}
		}
	})

	t.Run("question routes through help alias with SkipContext and custom #help prompt", func(t *testing.T) {
		kv := newMemKV()
		_ = kv.Set(ctx, store.AliasKey("help"), "openai/gpt-5")
		_ = kv.Set(ctx, store.TagKey("help"), "Custom Help Guide Prompt")
		d := &Deps{KV: kv}

		for _, msg := range []string{"help todo怎么用", "#text help todo怎么用"} {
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
			if len(cont.Delta.InlineInstructions) != 1 || cont.Delta.InlineInstructions[0] != "Custom Help Guide Prompt" {
				t.Fatalf("unexpected InlineInstructions: %q", cont.Delta.InlineInstructions)
			}
			if tp, ok := cont.Delta.Parts[0].(model.TextPart); !ok || !strings.Contains(tp.Text, helpMarkdownZh) {
				t.Fatalf("expected helpMarkdownZh in reference part, got %#v", cont.Delta.Parts[0])
			}
			for _, tag := range []string{"text", "raw"} {
				if !slices.Contains(cont.Delta.ConsumedTags, tag) {
					t.Fatalf("%q missing %q in ConsumedTags: %v", msg, tag, cont.Delta.ConsumedTags)
				}
			}
		}
	})

	t.Run("explicit model keeps caller route while /g help raw short-circuits", func(t *testing.T) {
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

		invRaw, _ := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "/g help raw"})
		outRaw, err := RunEnrichers(ctx, d, invRaw)
		if err != nil {
			t.Fatalf("RunEnrichers(/g help raw) error: %v", err)
		}
		scRaw, ok := outRaw.(ShortCircuitOutcome)
		if !ok || model.ResponseText(scRaw.Response) != helpMarkdownZh {
			t.Fatalf("expected ShortCircuitOutcome with helpMarkdownZh for /g help raw, got %#v", outRaw)
		}
	})

	t.Run("bare /x help <question> falls back to default route when AliasKey(help) is unset", func(t *testing.T) {
		kv := newMemKV()
		d := &Deps{KV: kv}
		inv, _ := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "help 怎么用 todo"})
		out, err := RunEnrichers(ctx, d, inv)
		if err != nil {
			t.Fatalf("RunEnrichers(help question) error: %v", err)
		}
		cont, ok := out.(ContinueOutcome)
		if !ok {
			t.Fatalf("expected ContinueOutcome, got %#v", out)
		}
		if cont.Delta.RouteOverride != "" {
			t.Fatalf("expected RouteOverride=\"\" fallback to default route when /help unset, got %q", cont.Delta.RouteOverride)
		}
	})

	t.Run("help docs use valid DSL header placement and document all commands", func(t *testing.T) {
		for _, doc := range []string{helpMarkdownZh, helpMarkdownEn} {
			for _, tok := range []string{"/x#random", "/x#pdf", "/x#raw", "/x#reset", "/x#z", "/x#price", "/x#all", "/x#p1#due:", "[<N>|>]"} {
				if !strings.Contains(doc, tok) {
					t.Fatalf("help doc missing %q", tok)
				}
			}
			for _, cmdName := range []string{"ping", "echo", "tags", "labels", "snapshot", "guyu", "gy", "yy", "💰💰"} {
				if !strings.Contains(doc, cmdName) {
					t.Fatalf("help doc missing command %q", cmdName)
				}
			}
		}
		for _, loc := range []i18n.Locale{i18n.Zh, i18n.En} {
			th := todoHelpText(loc)
			if !strings.Contains(th, "/x#p1#due:2026-12-20 todo add") || !strings.Contains(th, "/x#group todo") {
				t.Fatalf("todoHelpText(%s) has stale tag placement:\n%s", loc, th)
			}
		}
	})
}
