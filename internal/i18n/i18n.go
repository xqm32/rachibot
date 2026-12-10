// Package i18n provides zero-dependency compile-time-safe Chinese/English
// localization anchored on simplified Chinese (zh) as the strict default.
package i18n

import (
	"context"
	"fmt"
	"strings"
)

// Locale identifies a supported output language.
// The zero value always behaves identically to Zh.
type Locale string

// Built-in supported output locales.
const (
	Zh Locale = "zh"
	En Locale = "en"
)

// ParseLocale normalizes a user- or storage-supplied locale token.
// Supported aliases: "zh", "zh-cn", "zh-hans", "cn", "中文" -> Zh;
// "en", "en-us", "en-gb", "english", "英文" -> En.
func ParseLocale(raw string) (Locale, bool) {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "zh", "zh-cn", "zh-hans", "cn", "中文":
		return Zh, true
	case "en", "en-us", "en-gb", "english", "英文":
		return En, true
	default:
		return "", false
	}
}

// String returns the canonical BCP-47 tag ("zh" or "en").
func (l Locale) String() string {
	if l == En {
		return string(En)
	}
	return string(Zh)
}

// Tag returns the DSL tag token corresponding to this locale.
func (l Locale) Tag() string {
	return l.String()
}

type ctxKey struct{}

// WithLocale stores loc on ctx. Unrecognized locales collapse to Zh.
func WithLocale(ctx context.Context, loc Locale) context.Context {
	if loc != En {
		loc = Zh
	}
	return context.WithValue(ctx, ctxKey{}, loc)
}

// FromContext returns the effective Locale bound to ctx, defaulting strictly to Zh.
func FromContext(ctx context.Context) Locale {
	if ctx == nil {
		return Zh
	}
	if loc, ok := ctx.Value(ctxKey{}).(Locale); ok && loc == En {
		return En
	}
	return Zh
}

// ByLocale selects zh or en according to loc.
func ByLocale(loc Locale, zh, en string) string {
	if loc == En {
		return en
	}
	return zh
}

// ByLocaleF formats zh or en according to loc.
func ByLocaleF(loc Locale, zhFmt, enFmt string, args ...any) string {
	return fmt.Sprintf(ByLocale(loc, zhFmt, enFmt), args...)
}

// Pick selects zh or en according to the locale bound to ctx.
func Pick(ctx context.Context, zh, en string) string {
	return ByLocale(FromContext(ctx), zh, en)
}

// PickF formats zh or en according to the locale bound to ctx.
func PickF(ctx context.Context, zhFmt, enFmt string, args ...any) string {
	return ByLocaleF(FromContext(ctx), zhFmt, enFmt, args...)
}

// Key identifies a catalog entry verified at test time for both locales.
type Key string

// Stable translation catalog keys verified across all locales.
const (
	KeyRateLimited         Key = "rate_limited"
	KeyTimeoutUnavailable  Key = "timeout_unavailable"
	KeyClearEmpty          Key = "clear_empty"
	KeyClearDone           Key = "clear_done"
	KeyContextEmpty        Key = "context_empty"
	KeyContextHeader       Key = "context_header"
	KeyVersusJudgeTitle    Key = "versus_judge_title"
	KeyVersusUsageHeader   Key = "versus_usage_header"
	KeyTodoBtnRefresh      Key = "todo_btn_refresh"
	KeyVoteBtnClose        Key = "vote_btn_close"
	KeyTelegramCardChoose  Key = "telegram_card_choose"
	KeyTelegramFileTooBig  Key = "telegram_file_too_big"
	KeyTelegramReplyTooBig Key = "telegram_reply_too_big"
)

type entry struct {
	zh string
	en string
}

var catalog = map[Key]entry{
	KeyRateLimited: {
		zh: "请求过于频繁，请稍后再试",
		en: "Too many requests; please try again shortly",
	},
	KeyTimeoutUnavailable: {
		zh: "请求处理超时，请稍后重试",
		en: "Request timed out; please try again later",
	},
	KeyClearEmpty: {
		zh: "📭 当前没有需要清空的会话记忆",
		en: "📭 No conversation memory to clear",
	},
	KeyClearDone: {
		zh: "🧹 已清空当前会话记忆",
		en: "🧹 Conversation memory cleared",
	},
	KeyContextEmpty: {
		zh: "📭 当前暂无对话记忆",
		en: "📭 No conversation memory yet",
	},
	KeyContextHeader: {
		zh: "🧠 当前对话记忆 (%d 条)：\n\n",
		en: "🧠 Conversation memory (%d turns):\n\n",
	},
	KeyVersusJudgeTitle: {
		zh: "## ⚖️ 评审结论（%s）\n\n%s",
		en: "## ⚖️ Judge Verdict (%s)\n\n%s",
	},
	KeyVersusUsageHeader: {
		zh: "**总用量**",
		en: "**Total Usage**",
	},
	KeyTodoBtnRefresh: {
		zh: "🔄 刷新",
		en: "🔄 Refresh",
	},
	KeyVoteBtnClose: {
		zh: "🏁 结束投票",
		en: "🏁 Close Poll",
	},
	KeyTelegramCardChoose: {
		zh: "🔍 找到多张相关卡牌「%s」，请点击选择：",
		en: "🔍 Multiple cards matched \"%s\"; tap to choose:",
	},
	KeyTelegramFileTooBig: {
		zh: "❌ 文件过大（上限 %d MB）",
		en: "❌ File too large (max %d MB)",
	},
	KeyTelegramReplyTooBig: {
		zh: "❌ 回复内容过长，无法通过 Telegram 发送",
		en: "❌ Reply is too long to send via Telegram",
	},
}

// T looks up a catalog string using ctx's locale.
func T(ctx context.Context, k Key) string {
	return ByLocaleKey(FromContext(ctx), k)
}

// Tf looks up and formats a catalog string using ctx's locale.
func Tf(ctx context.Context, k Key, args ...any) string {
	return fmt.Sprintf(T(ctx, k), args...)
}

// ByLocaleKey looks up a catalog string for an explicit Locale.
func ByLocaleKey(loc Locale, k Key) string {
	e, ok := catalog[k]
	if !ok {
		return string(k)
	}
	return ByLocale(loc, e.zh, e.en)
}
