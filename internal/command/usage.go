package command

import (
	"strings"

	"github.com/xqm32/rachibot/internal/model"
)

func usageError(syntax, example string, notes ...string) error {
	var b strings.Builder
	b.WriteString("💡 用法：")
	b.WriteString(syntax)
	for _, note := range notes {
		if note != "" {
			b.WriteByte('\n')
			b.WriteString(note)
		}
	}
	if example != "" {
		b.WriteString("\n示例：")
		b.WriteString(example)
	}
	return model.ErrBadInput(b.String())
}

func mustNonEmptyArg(rest, ref, syntax, example string) (string, error) {
	if v := firstNonEmptyArg(rest, ref); v != "" {
		return v, nil
	}
	return "", usageError(syntax, example)
}

func firstNonEmptyArg(rest, ref string) string {
	if s := strings.TrimSpace(rest); s != "" {
		return s
	}
	return strings.TrimSpace(ref)
}

func modelTruncateSingleLine(s string, maxRunes int) string {
	collapsed := strings.Join(strings.Fields(s), " ")
	runes := []rune(collapsed)
	if len(runes) <= maxRunes {
		return collapsed
	}
	return string(runes[:maxRunes]) + "…"
}
