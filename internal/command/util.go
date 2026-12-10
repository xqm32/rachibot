package command

import (
	"bytes"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"math"
	"math/big"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
)

const (
	maxDiceCount = 20
	maxDiceSides = 10000
	maxDiceMod   = 100000
)

var cityTimezones = map[string]struct {
	label   string
	labelEn string
	zone    string
}{
	"utc":       {"UTC", "UTC", "UTC"},
	"gmt":       {"UTC", "UTC", "UTC"},
	"shanghai":  {"上海", "Shanghai", "Asia/Shanghai"},
	"sh":        {"上海", "Shanghai", "Asia/Shanghai"},
	"上海":        {"上海", "Shanghai", "Asia/Shanghai"},
	"beijing":   {"北京", "Beijing", "Asia/Shanghai"},
	"bj":        {"北京", "Beijing", "Asia/Shanghai"},
	"北京":        {"北京", "Beijing", "Asia/Shanghai"},
	"hk":        {"香港", "Hong Kong", "Asia/Hong_Kong"},
	"hongkong":  {"香港", "Hong Kong", "Asia/Hong_Kong"},
	"香港":        {"香港", "Hong Kong", "Asia/Hong_Kong"},
	"taipei":    {"台北", "Taipei", "Asia/Taipei"},
	"台北":        {"台北", "Taipei", "Asia/Taipei"},
	"tokyo":     {"东京", "Tokyo", "Asia/Tokyo"},
	"jp":        {"东京", "Tokyo", "Asia/Tokyo"},
	"东京":        {"东京", "Tokyo", "Asia/Tokyo"},
	"seoul":     {"首尔", "Seoul", "Asia/Seoul"},
	"kr":        {"首尔", "Seoul", "Asia/Seoul"},
	"首尔":        {"首尔", "Seoul", "Asia/Seoul"},
	"singapore": {"新加坡", "Singapore", "Asia/Singapore"},
	"sg":        {"新加坡", "Singapore", "Asia/Singapore"},
	"新加坡":       {"新加坡", "Singapore", "Asia/Singapore"},
	"nyc":       {"纽约", "New York", "America/New_York"},
	"ny":        {"纽约", "New York", "America/New_York"},
	"newyork":   {"纽约", "New York", "America/New_York"},
	"纽约":        {"纽约", "New York", "America/New_York"},
	"美东":        {"美东", "US Eastern", "America/New_York"},
	"sf":        {"旧金山", "San Francisco", "America/Los_Angeles"},
	"la":        {"洛杉矶", "Los Angeles", "America/Los_Angeles"},
	"pt":        {"美西", "US Pacific", "America/Los_Angeles"},
	"pst":       {"美西", "US Pacific", "America/Los_Angeles"},
	"旧金山":       {"旧金山", "San Francisco", "America/Los_Angeles"},
	"洛杉矶":       {"洛杉矶", "Los Angeles", "America/Los_Angeles"},
	"美西":        {"美西", "US Pacific", "America/Los_Angeles"},
	"london":    {"伦敦", "London", "Europe/London"},
	"uk":        {"伦敦", "London", "Europe/London"},
	"伦敦":        {"伦敦", "London", "Europe/London"},
	"paris":     {"巴黎", "Paris", "Europe/Paris"},
	"巴黎":        {"巴黎", "Paris", "Europe/Paris"},
	"berlin":    {"柏林", "Berlin", "Europe/Berlin"},
	"柏林":        {"柏林", "Berlin", "Europe/Berlin"},
	"sydney":    {"悉尼", "Sydney", "Australia/Sydney"},
	"悉尼":        {"悉尼", "Sydney", "Australia/Sydney"},
}

var defaultWorldClocks = []struct {
	labelZh string
	labelEn string
	zone    string
}{
	{"🇨🇳 上海", "🇨🇳 Shanghai", "Asia/Shanghai"},
	{"🇯🇵 东京", "🇯🇵 Tokyo", "Asia/Tokyo"},
	{"🇺🇸 纽约", "🇺🇸 New York", "America/New_York"},
	{"🇬🇧 伦敦", "🇬🇧 London", "Europe/London"},
	{"🌐 UTC", "🌐 UTC", "UTC"},
}

func formatTimestampQueryLocale(loc i18n.Locale, arg string, now time.Time) (string, error) {
	trimmed := strings.TrimSpace(arg)
	if trimmed == "" || strings.EqualFold(trimmed, "now") {
		sh := now.In(shanghaiLoc)
		utc := now.UTC()
		return strings.Join([]string{
			fmt.Sprintf("⏱️ %d s | %d ms", utc.Unix(), utc.UnixMilli()),
			"🇨🇳 " + sh.Format("2006-01-02 15:04:05 MST (Z07:00)"),
			"🌐 " + utc.Format(time.RFC3339),
		}, "\n"), nil
	}

	if val, err := strconv.ParseInt(trimmed, 10, 64); err == nil {
		var t time.Time
		unit := "s"
		if val >= 1e11 || val <= -1e11 {
			t = time.UnixMilli(val)
			unit = "ms"
		} else {
			t = time.Unix(val, 0)
		}
		rel := formatRelativeTime(loc, now.Sub(t))
		return strings.Join([]string{
			fmt.Sprintf("⏱️ %d (%s, %s)", val, unit, rel),
			"🇨🇳 " + t.In(shanghaiLoc).Format("2006-01-02 15:04:05 MST"),
			"🌐 " + t.UTC().Format(time.RFC3339),
		}, "\n"), nil
	}

	for _, layout := range []string{time.RFC3339, "2006-01-02 15:04:05", "2006-01-02 15:04", "2006-01-02"} {
		if t, err := time.ParseInLocation(layout, trimmed, shanghaiLoc); err == nil {
			return strings.Join([]string{
				fmt.Sprintf("⏱️ %d s | %d ms", t.Unix(), t.UnixMilli()),
				"🇨🇳 " + t.In(shanghaiLoc).Format("2006-01-02 15:04:05 MST"),
				"🌐 " + t.UTC().Format(time.RFC3339),
			}, "\n"), nil
		}
	}

	return "", usageErrorLocale(loc,
		i18n.ByLocale(loc, "/x time [城市|时区|时间戳|日期时间|now]", "/x time [city|zone|epoch|datetime|now]"),
		"/x time tokyo · /x time 1700000000",
	)
}

func formatRelativeTime(loc i18n.Locale, d time.Duration) string {
	future := d < 0
	if future {
		if d == math.MinInt64 {
			d = math.MaxInt64
		} else {
			d = -d
		}
	}
	if d <= math.MaxInt64-time.Second {
		d = d.Round(time.Second)
	} else {
		d = d.Truncate(time.Second)
	}
	var span string
	switch {
	case d < time.Minute:
		if d == 0 {
			return i18n.ByLocale(loc, "刚刚", "just now")
		}
		span = d.String()
	case d >= 24*time.Hour:
		days := int(d / (24 * time.Hour))
		rem := (d % (24 * time.Hour)).Truncate(time.Minute)
		span = fmt.Sprintf("%dd%s", days, rem.String())
	default:
		span = d.Truncate(time.Minute).String()
	}
	if future {
		return i18n.ByLocaleF(loc, "%s后", "in %s", span)
	}
	return i18n.ByLocaleF(loc, "%s前", "%s ago", span)
}

func formatWorldClockLocale(loc i18n.Locale, arg string, now time.Time) (string, error) {
	trimmed := strings.TrimSpace(arg)
	if trimmed == "" {
		lines := make([]string, 0, len(defaultWorldClocks))
		for _, c := range defaultWorldClocks {
			tz, err := time.LoadLocation(c.zone)
			if err != nil {
				continue
			}
			lbl := i18n.ByLocale(loc, c.labelZh, c.labelEn)
			lines = append(lines, fmt.Sprintf("%s · %s", lbl, now.In(tz).Format("2006-01-02 15:04:05 (Mon MST)")))
		}
		return strings.Join(lines, "\n"), nil
	}

	key := strings.ToLower(strings.ReplaceAll(trimmed, " ", ""))
	label := trimmed
	zone := trimmed
	if c, ok := cityTimezones[key]; ok {
		label = i18n.ByLocale(loc, c.label, c.labelEn)
		zone = c.zone
	}
	tz, err := time.LoadLocation(zone)
	if err != nil {
		return "", model.ErrBadInput(i18n.ByLocale(loc,
			"未知城市或时区："+trimmed+"（支持如 北京、东京、UTC、America/New_York）",
			"Unknown city or timezone: "+trimmed+" (e.g. Tokyo, UTC, America/New_York)",
		))
	}
	return fmt.Sprintf("🕒 %s (%s)\n%s", label, zone, now.In(tz).Format("2006-01-02 15:04:05 Mon MST (Z07:00)")), nil
}

func cryptoRandIntn(n int) int {
	if n <= 1 {
		return 0
	}
	v, err := rand.Int(rand.Reader, big.NewInt(int64(n)))
	if err != nil {
		return 0
	}
	return int(v.Int64())
}

func parseAndRollDice(expr string, randIntn func(int) int) (string, error) {
	return parseAndRollDiceLocale(i18n.Zh, expr, randIntn)
}

func parseAndRollDiceLocale(loc i18n.Locale, expr string, randIntn func(int) int) (string, error) {
	if randIntn == nil {
		randIntn = cryptoRandIntn
	}
	s := strings.ToLower(strings.ReplaceAll(strings.TrimSpace(expr), " ", ""))
	if s == "" {
		s = "1d100"
	}

	// Plain positive integer "100" behaves like "1d100".
	if !strings.Contains(s, "d") {
		sides, err := strconv.Atoi(s)
		if err != nil || sides < 2 || sides > maxDiceSides {
			return "", model.ErrBadInput(i18n.ByLocale(loc, "骰子面数需在 2~10000 之间", "Dice sides must be between 2 and 10000"))
		}
		roll := randIntn(sides) + 1
		return fmt.Sprintf("🎲 1d%d = %d", sides, roll), nil
	}

	countStr, rest, _ := strings.Cut(s, "d")
	count := 1
	if countStr != "" {
		parsed, err := strconv.Atoi(countStr)
		if err != nil || parsed < 1 || parsed > maxDiceCount {
			return "", model.ErrBadInput(i18n.ByLocale(loc, "骰子数量需在 1~20 之间", "Dice count must be between 1 and 20"))
		}
		count = parsed
	}

	var mod int
	sidesStr := rest
	if sepIdx := strings.IndexAny(rest, "+-"); sepIdx >= 0 {
		sidesStr = rest[:sepIdx]
		modStr := rest[sepIdx+1:]
		if !isASCIIAlnumDigitsOnly(modStr) {
			return "", model.ErrBadInput(fmt.Sprintf(i18n.ByLocale(loc, "骰子加值格式有误（范围 -%d~%d）", "Invalid dice modifier (range -%d~%d)"), maxDiceMod, maxDiceMod))
		}
		parsedMod, err := strconv.Atoi(modStr)
		if err != nil || parsedMod > maxDiceMod {
			return "", model.ErrBadInput(fmt.Sprintf(i18n.ByLocale(loc, "骰子加值格式有误（范围 -%d~%d）", "Invalid dice modifier (range -%d~%d)"), maxDiceMod, maxDiceMod))
		}
		if rest[sepIdx] == '-' {
			mod = -parsedMod
		} else {
			mod = parsedMod
		}
	}

	sides, err := strconv.Atoi(sidesStr)
	if err != nil || sides < 2 || sides > maxDiceSides {
		return "", model.ErrBadInput(i18n.ByLocale(loc, "骰子面数需在 2~10000 之间", "Dice sides must be between 2 and 10000"))
	}

	rolls := make([]string, count)
	sum := 0
	for i := range count {
		r := randIntn(sides) + 1
		rolls[i] = strconv.Itoa(r)
		sum += r
	}
	total := sum + mod

	spec := fmt.Sprintf("%dd%d", count, sides)
	if mod > 0 {
		spec += fmt.Sprintf("+%d", mod)
	} else if mod < 0 {
		spec += strconv.Itoa(mod)
	}
	if count == 1 && mod == 0 {
		return fmt.Sprintf("🎲 %s = %d", spec, total), nil
	}
	detail := "[" + strings.Join(rolls, ", ") + "]"
	if mod != 0 {
		detail = fmt.Sprintf("%s %+d", detail, mod)
	}
	return fmt.Sprintf("🎲 %s = %d (%s)", spec, total, detail), nil
}

func splitPickCandidates(raw string) []string {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return nil
	}
	var parts []string
	if strings.ContainsAny(trimmed, "\n|｜,，、") {
		parts = strings.FieldsFunc(trimmed, func(r rune) bool {
			return r == '\n' || r == '|' || r == '｜' || r == ',' || r == '，' || r == '、'
		})
	} else {
		parts = strings.Fields(trimmed)
	}
	out := make([]string, 0, len(parts))
	for _, p := range parts {
		if item := strings.TrimSpace(p); item != "" {
			out = append(out, item)
		}
	}
	return out
}

func pickItemsLocale(loc i18n.Locale, items []string, randIntn func(int) int) (string, error) {
	if len(items) == 0 {
		return "", usageErrorLocale(loc,
			i18n.ByLocale(loc, "/x pick <选项1> <选项2>...（或 /x pick <键名>）", "/x pick <option1> <option2>... (or /x pick <key>)"),
			i18n.ByLocale(loc, "/x pick 火锅 烧烤 寿司", "/x pick ramen sushi tacos"),
		)
	}
	if randIntn == nil {
		randIntn = cryptoRandIntn
	}
	return "🎯 " + items[randIntn(len(items))], nil
}

func wmoWeatherDesc(loc i18n.Locale, code int) (emoji, desc string) {
	switch code {
	case 0:
		return "☀️", i18n.ByLocale(loc, "晴", "Clear")
	case 1, 2:
		return "⛅", i18n.ByLocale(loc, "多云", "Partly Cloudy")
	case 3:
		return "☁️", i18n.ByLocale(loc, "阴", "Overcast")
	case 45, 48:
		return "🌫️", i18n.ByLocale(loc, "雾", "Fog")
	case 51, 53, 55, 56, 57:
		return "🌦️", i18n.ByLocale(loc, "毛毛雨", "Drizzle")
	case 61, 63, 65, 66, 67, 80, 81, 82:
		return "🌧️", i18n.ByLocale(loc, "雨", "Rain")
	case 71, 73, 75, 77, 85, 86:
		return "❄️", i18n.ByLocale(loc, "雪", "Snow")
	case 95, 96, 99:
		return "⛈️", i18n.ByLocale(loc, "雷暴", "Thunderstorm")
	default:
		return "🌡️", fmt.Sprintf("WMO %d", code)
	}
}

type weatherForecast struct {
	Place           string
	TempC           float64
	ApparentC       float64
	HumidityPct     int
	WindKMH         float64
	Code            int
	DailyDates      []string
	DailyCodes      []int
	DailyMaxC       []float64
	DailyMinC       []float64
	DailyPrecipProb []int
}

func formatWeatherReportLocale(loc i18n.Locale, w weatherForecast) string {
	emoji, desc := wmoWeatherDesc(loc, w.Code)
	lines := []string{
		fmt.Sprintf(i18n.ByLocale(loc,
			"%s %s · %s %.1f°C（体感 %.1f°C）",
			"%s %s · %s %.1f°C (Feels %.1f°C)",
		), emoji, w.Place, desc, w.TempC, w.ApparentC),
		fmt.Sprintf(i18n.ByLocale(loc,
			"💧 湿度 %d%% · 💨 风速 %.1f km/h",
			"💧 Humidity %d%% · 💨 Wind %.1f km/h",
		), w.HumidityPct, w.WindKMH),
	}
	for i := 0; i < len(w.DailyDates) && i < 3; i++ {
		if i >= len(w.DailyCodes) || i >= len(w.DailyMaxC) || i >= len(w.DailyMinC) {
			break
		}
		de, dd := wmoWeatherDesc(loc, w.DailyCodes[i])
		prob := ""
		if i < len(w.DailyPrecipProb) && w.DailyPrecipProb[i] > 0 {
			prob = fmt.Sprintf(" ☔%d%%", w.DailyPrecipProb[i])
		}
		lines = append(lines, fmt.Sprintf("📅 %s · %s %s %.0f~%.0f°C%s",
			w.DailyDates[i], de, dd, w.DailyMinC[i], w.DailyMaxC[i], prob))
	}
	return strings.Join(lines, "\n")
}

var jrrpActionsZh = []string{
	"写单测", "Refactor", "合并 PR", "上线", "摸鱼",
	"买显卡", "抽卡", "清缓存", "调参", "早睡",
	"Code Review", "加仓", "升级依赖", "吃火锅", "发版本",
}

var jrrpActionsEn = []string{
	"Write tests", "Refactor", "Merge PR", "Ship it", "Coffee break",
	"Upgrade GPU", "Pull gacha", "Clear cache", "Tune params", "Sleep early",
	"Code Review", "Buy the dip", "Update deps", "Hotpot", "Tag release",
}

func computeJRRPLocale(loc i18n.Locale, userID string, now time.Time) string {
	dateStr := now.In(shanghaiLoc).Format("2006-01-02")
	sum := sha256.Sum256([]byte("jrrp:" + userID + ":" + dateStr))
	score := int(binary.BigEndian.Uint16(sum[:2]) % 101)

	var tier string
	switch {
	case score == 100:
		tier = i18n.ByLocale(loc, "👑 大吉 (SSR)", "👑 Legendary (SSR)")
	case score >= 80:
		tier = i18n.ByLocale(loc, "🌟 大吉", "🌟 Great Luck")
	case score >= 60:
		tier = i18n.ByLocale(loc, "✨ 吉", "✨ Good")
	case score >= 40:
		tier = i18n.ByLocale(loc, "🌤️ 中平", "🌤️ Neutral")
	case score >= 20:
		tier = i18n.ByLocale(loc, "☁️ 小凶", "☁️ Rocky")
	default:
		tier = i18n.ByLocale(loc, "💀 凶 (宜备份)", "💀 Cursed (Back up now)")
	}

	actions := jrrpActionsZh
	if loc == i18n.En {
		actions = jrrpActionsEn
	}
	goodIdx := int(sum[2]) % len(actions)
	badIdx := int(sum[3]) % len(actions)
	if badIdx == goodIdx {
		badIdx = (badIdx + 1) % len(actions)
	}

	return strings.Join([]string{
		fmt.Sprintf(i18n.ByLocale(loc, "🍀 今日人品 (%s): %d/100 · %s", "🍀 Daily Luck (%s): %d/100 · %s"), dateStr, score, tier),
		fmt.Sprintf(i18n.ByLocale(loc, "✅ 宜：%s · ❌ 忌：%s", "✅ Do: %s · ❌ Avoid: %s"), actions[goodIdx], actions[badIdx]),
	}, "\n")
}

func decodeBase64URLSegment(seg string) ([]byte, error) {
	if b, err := base64.RawURLEncoding.DecodeString(seg); err == nil {
		return b, nil
	}
	return base64.URLEncoding.DecodeString(seg)
}

const maxJWTInputBytes = 64 << 10

func decodeJWTInspectionLocale(loc i18n.Locale, raw string, now time.Time) (string, error) {
	tok := strings.TrimSpace(raw)
	if len(tok) > 7 && strings.EqualFold(tok[:7], "Bearer ") {
		tok = strings.TrimSpace(tok[7:])
	}
	if len(tok) > maxJWTInputBytes {
		return "", model.ErrBadInput(i18n.ByLocale(loc,
			"JWT 长度超过 64 KiB 上限",
			"JWT exceeds 64 KiB limit",
		))
	}
	parts := strings.Split(tok, ".")
	if len(parts) != 3 {
		return "", model.ErrBadInput(i18n.ByLocale(loc,
			"JWT 格式有误，应为 header.payload.signature 三段式",
			"Invalid JWT format; expected header.payload.signature",
		))
	}

	hdrBytes, err := decodeBase64URLSegment(parts[0])
	if err != nil {
		return "", model.ErrBadInput(i18n.ByLocale(loc, "JWT Header Base64 解码失败", "Failed to decode JWT header Base64"))
	}
	payBytes, err := decodeBase64URLSegment(parts[1])
	if err != nil {
		return "", model.ErrBadInput(i18n.ByLocale(loc, "JWT Payload Base64 解码失败", "Failed to decode JWT payload Base64"))
	}

	var hdr map[string]any
	if err := json.Unmarshal(hdrBytes, &hdr); err != nil {
		return "", model.ErrBadInput(i18n.ByLocale(loc, "JWT Header 不是合法 JSON", "JWT header is not valid JSON"))
	}
	var payload map[string]any
	dec := json.NewDecoder(bytes.NewReader(payBytes))
	dec.UseNumber()
	if err := dec.Decode(&payload); err != nil || payload == nil {
		return "", model.ErrBadInput(i18n.ByLocale(loc, "JWT Payload 不是合法 JSON", "JWT payload is not valid JSON"))
	}

	var lines []string
	var meta []string
	if alg, ok := hdr["alg"].(string); ok && alg != "" {
		meta = append(meta, "alg="+alg)
	}
	if typ, ok := hdr["typ"].(string); ok && typ != "" {
		meta = append(meta, "typ="+typ)
	}
	if iss, ok := payload["iss"].(string); ok && iss != "" {
		meta = append(meta, "iss="+iss)
	}
	if sub, ok := payload["sub"].(string); ok && sub != "" {
		meta = append(meta, "sub="+sub)
	}
	if len(meta) > 0 {
		lines = append(lines, "🔐 JWT ("+strings.Join(meta, ", ")+")")
	} else {
		lines = append(lines, "🔐 JWT")
	}

	if expRaw, exists := payload["exp"]; exists {
		var expSec int64
		var hasExp bool
		switch v := expRaw.(type) {
		case json.Number:
			if n, convErr := v.Int64(); convErr == nil {
				expSec, hasExp = n, true
			} else if f, floatErr := v.Float64(); floatErr == nil {
				expSec, hasExp = int64(f), true
			}
		case float64:
			expSec, hasExp = int64(v), true
		}
		if hasExp {
			expAt := time.Unix(expSec, 0)
			rel := formatRelativeTime(loc, now.Sub(expAt))
			status := i18n.ByLocaleF(loc, "✅ 有效 (%s)", "✅ Valid (%s)", rel)
			if !expAt.After(now) {
				status = i18n.ByLocaleF(loc, "⚠️ 已过期 (%s)", "⚠️ Expired (%s)", rel)
			}
			lines = append(lines, fmt.Sprintf("⏱️ exp: %s · %s", expAt.In(shanghaiLoc).Format("2006-01-02 15:04:05 MST"), status))
		}
	}

	prettyPayload, err := json.MarshalIndent(payload, "", "  ")
	if err == nil {
		lines = append(lines, model.TruncateRunes(string(prettyPayload), 2048))
	}
	return strings.Join(lines, "\n"), nil
}
