// Package ui provides proportional-font-safe, multi-surface (QQ + Telegram)
// presentation primitives and localization-aware formatters.
package ui

import (
	"fmt"
	"math"
	"strings"

	"github.com/xqm32/rachibot/internal/i18n"
)

// Divider is a light box-drawing rule that renders cleanly on mobile QQ and Telegram
// without ASCII width jitter or Markdown horizontal-rule side effects.
const Divider = "────────"

// Section renders a proportional-font bracketed header localized to loc.
func Section(loc i18n.Locale, zhTitle, enTitle string) string {
	title := i18n.ByLocale(loc, zhTitle, enTitle)
	if loc == i18n.En {
		return "[" + title + "]"
	}
	return "【" + title + "】"
}

// Title renders a section header prefixed with an icon.
func Title(loc i18n.Locale, icon, zhTitle, enTitle string) string {
	sec := Section(loc, zhTitle, enTitle)
	if icon == "" {
		return sec
	}
	return icon + " " + sec
}

// KV renders a single key-value pair using locale-appropriate colon punctuation.
func KV(loc i18n.Locale, zhLabel, enLabel, value string) string {
	label := i18n.ByLocale(loc, zhLabel, enLabel)
	if loc == i18n.En {
		return label + ": " + value
	}
	return label + "：" + value
}

// Meta joins non-empty inline metadata chips with a middot separator (" · ").
func Meta(parts ...string) string {
	filtered := make([]string, 0, len(parts))
	for _, p := range parts {
		if trimmed := strings.TrimSpace(p); trimmed != "" {
			filtered = append(filtered, trimmed)
		}
	}
	return strings.Join(filtered, " · ")
}

// Bar renders an equal-cell proportional-font progress bar clamped to [0, 1].
func Bar(ratio float64, width int) string {
	if width <= 0 {
		return ""
	}
	if math.IsNaN(ratio) || ratio < 0 {
		ratio = 0
	} else if ratio > 1 {
		ratio = 1
	}
	filled := min(int(math.Round(ratio*float64(width))), width)
	return strings.Repeat("▰", filled) + strings.Repeat("▱", width-filled)
}

// CompactCount formats counts using locale-natural units (万/亿 in zh, k/m in en).
func CompactCount(loc i18n.Locale, n int) string {
	if loc == i18n.Zh {
		if n >= 100_000_000 {
			return fmt.Sprintf("%.1f亿", float64(n)/100_000_000)
		}
		if n >= 10_000 {
			return fmt.Sprintf("%.1f万", float64(n)/10_000)
		}
		return fmt.Sprintf("%d", n)
	}
	return CompactMetric(n)
}

// CompactMetric formats developer metrics (such as GitHub stars/forks) uniformly as k/m.
func CompactMetric(n int) string {
	switch {
	case n >= 1_000_000:
		return fmt.Sprintf("%.1fm", float64(n)/1_000_000)
	case n >= 1_000:
		return fmt.Sprintf("%.1fk", float64(n)/1_000)
	default:
		return fmt.Sprintf("%d", n)
	}
}

// Usage renders a single authoritative plain-text command usage guide localized to loc.
func Usage(loc i18n.Locale, syntax, example string, notes ...string) string {
	var b strings.Builder
	b.WriteString(i18n.ByLocale(loc, "💡 用法：", "💡 Usage: "))
	b.WriteString(syntax)
	for _, note := range notes {
		if note != "" {
			b.WriteByte('\n')
			b.WriteString(note)
		}
	}
	if example != "" {
		b.WriteString(i18n.ByLocale(loc, "\n示例：", "\nExample: "))
		b.WriteString(example)
	}
	return b.String()
}

// Card is an ergonomic builder for proportional-font plain-text cards with uniform spacing.
type Card struct {
	loc   i18n.Locale
	lines []string
}

// NewCard creates a Card configured for loc.
func NewCard(loc i18n.Locale) *Card {
	return &Card{loc: loc}
}

// Line appends a raw line if non-empty.
func (c *Card) Line(s string) *Card {
	if s != "" {
		c.lines = append(c.lines, s)
	}
	return c
}

// Blank ensures a single blank line separates surrounding sections.
func (c *Card) Blank() *Card {
	if len(c.lines) > 0 && c.lines[len(c.lines)-1] != "" {
		c.lines = append(c.lines, "")
	}
	return c
}

// Divider appends a standard Divider line.
func (c *Card) Divider() *Card {
	c.lines = append(c.lines, Divider)
	return c
}

// Section appends a localized bracketed section header.
func (c *Card) Section(zhTitle, enTitle string) *Card {
	return c.Line(Section(c.loc, zhTitle, enTitle))
}

// Title appends an icon-prefixed localized section header.
func (c *Card) Title(icon, zhTitle, enTitle string) *Card {
	return c.Line(Title(c.loc, icon, zhTitle, enTitle))
}

// KV appends a localized key-value line.
func (c *Card) KV(zhLabel, enLabel, value string) *Card {
	return c.Line(KV(c.loc, zhLabel, enLabel, value))
}

// Meta appends a middot-joined metadata line when at least one part is non-empty.
func (c *Card) Meta(parts ...string) *Card {
	if joined := Meta(parts...); joined != "" {
		c.lines = append(c.lines, joined)
	}
	return c
}

// Bullet appends a clean bulleted line.
func (c *Card) Bullet(text string) *Card {
	if text != "" {
		c.lines = append(c.lines, "• "+text)
	}
	return c
}

// Hint appends a breathing-room blank line followed by a localized 💡 hint.
func (c *Card) Hint(zhHint, enHint string) *Card {
	c.Blank()
	return c.Line("💡 " + i18n.ByLocale(c.loc, zhHint, enHint))
}

// String renders the accumulated card content, trimming trailing blank lines.
func (c *Card) String() string {
	for len(c.lines) > 0 && c.lines[len(c.lines)-1] == "" {
		c.lines = c.lines[:len(c.lines)-1]
	}
	return strings.Join(c.lines, "\n")
}
