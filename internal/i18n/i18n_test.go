package i18n

import (
	"context"
	"strings"
	"testing"
	"unicode"
)

func TestParseLocaleAndContext(t *testing.T) {
	cases := []struct {
		raw  string
		want Locale
		ok   bool
	}{
		{"zh", Zh, true},
		{"ZH-cn", Zh, true},
		{"中文", Zh, true},
		{"en", En, true},
		{"EN-US", En, true},
		{"english", En, true},
		{"fr", "", false},
		{"", "", false},
	}
	for _, tc := range cases {
		got, ok := ParseLocale(tc.raw)
		if ok != tc.ok || got != tc.want {
			t.Fatalf("ParseLocale(%q) = (%q, %v), want (%q, %v)", tc.raw, got, ok, tc.want, tc.ok)
		}
	}

	if got := FromContext(context.Background()); got != Zh {
		t.Fatalf("default locale = %q, want %q", got, Zh)
	}
	ctxEn := WithLocale(context.Background(), En)
	if got := FromContext(ctxEn); got != En {
		t.Fatalf("WithLocale(En) = %q, want %q", got, En)
	}
	if got := Pick(ctxEn, "中文", "English"); got != "English" {
		t.Fatalf("Pick(En) = %q, want English", got)
	}
	if got := Pick(context.Background(), "中文", "English"); got != "中文" {
		t.Fatalf("Pick(default) = %q, want 中文", got)
	}
}

func extractFormatVerbs(s string) []string {
	var verbs []string
	for i := 0; i < len(s); i++ {
		if s[i] != '%' {
			continue
		}
		if i+1 < len(s) && s[i+1] == '%' {
			i++
			continue
		}
		j := i + 1
		for j < len(s) && strings.ContainsRune("+-#0 .0123456789", rune(s[j])) {
			j++
		}
		if j < len(s) {
			verbs = append(verbs, s[i:j+1])
			i = j
		}
	}
	return verbs
}

func TestCatalogCompleteness(t *testing.T) {
	allKeys := []Key{
		KeyRateLimited,
		KeyTimeoutUnavailable,
		KeyDSLContextFormat,
		KeyDSLContextRange,
		KeyClearEmpty,
		KeyClearDone,
		KeyContextEmpty,
		KeyVersusJudgeTitle,
		KeyTodoBtnRefresh,
		KeyVoteBtnClose,
		KeyTelegramCardChoose,
		KeyTelegramFileTooBig,
	}
	if len(allKeys) != len(catalog) {
		t.Fatalf("allKeys has %d entries, catalog has %d", len(allKeys), len(catalog))
	}
	for _, k := range allKeys {
		e, ok := catalog[k]
		if !ok {
			t.Fatalf("missing catalog entry for %q", k)
		}
		if strings.TrimSpace(e.zh) == "" || strings.TrimSpace(e.en) == "" {
			t.Fatalf("empty text in catalog[%q]: %+v", k, e)
		}
		for _, r := range e.en {
			if unicode.Is(unicode.Han, r) {
				t.Fatalf("catalog[%q].en contains Han rune %q: %q", k, r, e.en)
			}
		}
		zhVerbs := extractFormatVerbs(e.zh)
		enVerbs := extractFormatVerbs(e.en)
		if len(zhVerbs) != len(enVerbs) {
			t.Fatalf("catalog[%q] verb count mismatch: zh=%v en=%v", k, zhVerbs, enVerbs)
		}
		for i := range zhVerbs {
			if zhVerbs[i] != enVerbs[i] {
				t.Fatalf("catalog[%q] verb[%d] mismatch: zh=%q en=%q", k, i, zhVerbs[i], enVerbs[i])
			}
		}
	}
}
