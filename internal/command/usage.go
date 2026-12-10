package command

import (
	"context"
	"strings"

	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/ui"
)

func usageErrorLocale(loc i18n.Locale, syntax, example string, notes ...string) error {
	return model.ErrBadInput(ui.Usage(loc, syntax, example, notes...))
}

func usageErrorCtx(ctx context.Context, syntaxZh, exampleZh, syntaxEn, exampleEn string) error {
	loc := i18n.FromContext(ctx)
	return usageErrorLocale(loc, i18n.ByLocale(loc, syntaxZh, syntaxEn), i18n.ByLocale(loc, exampleZh, exampleEn))
}

func mustNonEmptyArgCtx(ctx context.Context, rest, ref, syntaxZh, exampleZh, syntaxEn, exampleEn string) (string, error) {
	if v := firstNonEmptyArg(rest, ref); v != "" {
		return v, nil
	}
	return "", usageErrorCtx(ctx, syntaxZh, exampleZh, syntaxEn, exampleEn)
}

func firstNonEmptyArg(rest, ref string) string {
	if s := strings.TrimSpace(rest); s != "" {
		return s
	}
	return strings.TrimSpace(ref)
}

func modelTruncateSingleLine(s string, maxRunes int) string {
	collapsed := strings.Join(strings.Fields(s), " ")
	truncated := model.TruncateRunes(collapsed, maxRunes)
	if len(truncated) == len(collapsed) {
		return collapsed
	}
	return truncated + "…"
}
