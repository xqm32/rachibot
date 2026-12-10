package ui

import (
	"math"
	"testing"

	"github.com/xqm32/rachibot/internal/i18n"
)

func TestSectionTitleKVAndMeta(t *testing.T) {
	if got := Title(i18n.Zh, "🔥", "今日热榜", "Trending"); got != "🔥 【今日热榜】" {
		t.Fatalf("Title zh = %q", got)
	}
	if got := Title(i18n.En, "🔥", "今日热榜", "Trending"); got != "🔥 [Trending]" {
		t.Fatalf("Title en = %q", got)
	}
	if got := KV(i18n.Zh, "价格", "Price", "¥ 100"); got != "价格：¥ 100" {
		t.Fatalf("KV zh = %q", got)
	}
	if got := KV(i18n.En, "价格", "Price", "$100"); got != "Price: $100" {
		t.Fatalf("KV en = %q", got)
	}
	if got := Meta("⭐ 1.5k", "", "MIT", "  "); got != "⭐ 1.5k · MIT" {
		t.Fatalf("Meta = %q", got)
	}
}

func TestBarAndCompactNumbers(t *testing.T) {
	if got := Bar(-0.5, 8); got != "▱▱▱▱▱▱▱▱" {
		t.Fatalf("Bar(-0.5) = %q", got)
	}
	if got := Bar(math.NaN(), 4); got != "▱▱▱▱" {
		t.Fatalf("Bar(NaN) = %q", got)
	}
	if got := Bar(0.5, 8); got != "▰▰▰▰▱▱▱▱" {
		t.Fatalf("Bar(0.5) = %q", got)
	}
	if got := Bar(2.0, 4); got != "▰▰▰▰" {
		t.Fatalf("Bar(2.0) = %q", got)
	}

	if got := CompactCount(i18n.Zh, 85_400); got != "8.5万" {
		t.Fatalf("CompactCount zh = %q", got)
	}
	if got := CompactCount(i18n.En, 85_400); got != "85.4k" {
		t.Fatalf("CompactCount en = %q", got)
	}
	if got := CompactCount(i18n.En, 1_000_000); got != "1.0m" {
		t.Fatalf("CompactCount en million = %q", got)
	}
	if got := CompactMetric(1520); got != "1.5k" {
		t.Fatalf("CompactMetric(1520) = %q", got)
	}
}

func TestUsageAndCard(t *testing.T) {
	uZh := Usage(i18n.Zh, "lang [zh|en]", "lang en", "支持 #en")
	if uZh != "💡 用法：lang [zh|en]\n支持 #en\n示例：lang en" {
		t.Fatalf("Usage zh = %q", uZh)
	}
	uEn := Usage(i18n.En, "lang [zh|en]", "lang en", "Supports #en")
	if uEn != "💡 Usage: lang [zh|en]\nSupports #en\nExample: lang en" {
		t.Fatalf("Usage en = %q", uEn)
	}

	out := NewCard(i18n.En).
		Title("📋", "待办", "Todos").
		Bullet("1. Ship release").
		Divider().
		KV("数量", "Total", "1").
		Hint("发送 todo done 1", "Send todo done 1").
		String()
	want := "📋 [Todos]\n• 1. Ship release\n" + Divider + "\nTotal: 1\n\n💡 Send todo done 1"
	if out != want {
		t.Fatalf("Card mismatch:\ngot:\n%s\nwant:\n%s", out, want)
	}
}
