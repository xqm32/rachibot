package command

import (
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"math/big"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/model"
)

const (
	maxDiceCount = 20
	maxDiceSides = 10000
	maxDiceMod   = 100000
)

var cityTimezones = map[string]struct {
	label string
	zone  string
}{
	"utc":       {"UTC", "UTC"},
	"gmt":       {"UTC", "UTC"},
	"shanghai":  {"上海", "Asia/Shanghai"},
	"sh":        {"上海", "Asia/Shanghai"},
	"上海":        {"上海", "Asia/Shanghai"},
	"beijing":   {"北京", "Asia/Shanghai"},
	"bj":        {"北京", "Asia/Shanghai"},
	"北京":        {"北京", "Asia/Shanghai"},
	"hk":        {"香港", "Asia/Hong_Kong"},
	"hongkong":  {"香港", "Asia/Hong_Kong"},
	"香港":        {"香港", "Asia/Hong_Kong"},
	"taipei":    {"台北", "Asia/Taipei"},
	"台北":        {"台北", "Asia/Taipei"},
	"tokyo":     {"东京", "Asia/Tokyo"},
	"jp":        {"东京", "Asia/Tokyo"},
	"东京":        {"东京", "Asia/Tokyo"},
	"seoul":     {"首尔", "Asia/Seoul"},
	"kr":        {"首尔", "Asia/Seoul"},
	"首尔":        {"首尔", "Asia/Seoul"},
	"singapore": {"新加坡", "Asia/Singapore"},
	"sg":        {"新加坡", "Asia/Singapore"},
	"新加坡":       {"新加坡", "Asia/Singapore"},
	"nyc":       {"纽约", "America/New_York"},
	"ny":        {"纽约", "America/New_York"},
	"newyork":   {"纽约", "America/New_York"},
	"纽约":        {"纽约", "America/New_York"},
	"美东":        {"美东", "America/New_York"},
	"sf":        {"旧金山", "America/Los_Angeles"},
	"la":        {"洛杉矶", "America/Los_Angeles"},
	"pt":        {"美西", "America/Los_Angeles"},
	"pst":       {"美西", "America/Los_Angeles"},
	"旧金山":       {"旧金山", "America/Los_Angeles"},
	"洛杉矶":       {"洛杉矶", "America/Los_Angeles"},
	"美西":        {"美西", "America/Los_Angeles"},
	"london":    {"伦敦", "Europe/London"},
	"uk":        {"伦敦", "Europe/London"},
	"伦敦":        {"伦敦", "Europe/London"},
	"paris":     {"巴黎", "Europe/Paris"},
	"巴黎":        {"巴黎", "Europe/Paris"},
	"berlin":    {"柏林", "Europe/Berlin"},
	"柏林":        {"柏林", "Europe/Berlin"},
	"sydney":    {"悉尼", "Australia/Sydney"},
	"悉尼":        {"悉尼", "Australia/Sydney"},
}

var defaultWorldClocks = []struct {
	label string
	zone  string
}{
	{"🇨🇳 上海", "Asia/Shanghai"},
	{"🇯🇵 东京", "Asia/Tokyo"},
	{"🇺🇸 纽约", "America/New_York"},
	{"🇬🇧 伦敦", "Europe/London"},
	{"🌐 UTC", "UTC"},
}

func formatTimestampQuery(arg string, now time.Time) (string, error) {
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
		rel := formatRelativeTime(now.Sub(t))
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

	return "", usageError("/xts [秒或毫秒时间戳 | 日期时间 | now]", "/xts 1700000000 · /xts 2026-12-10 08:00:00")
}

func formatRelativeTime(d time.Duration) string {
	future := d < 0
	if future {
		d = -d
	}
	d = d.Round(time.Second)
	if d < time.Minute {
		if d == 0 {
			return "just now"
		}
		if future {
			return "in " + d.String()
		}
		return d.String() + " ago"
	}
	if d >= 24*time.Hour {
		days := int(d / (24 * time.Hour))
		rem := (d % (24 * time.Hour)).Truncate(time.Minute)
		s := fmt.Sprintf("%dd%s", days, rem.String())
		if future {
			return "in " + s
		}
		return s + " ago"
	}
	d = d.Truncate(time.Minute)
	if future {
		return "in " + d.String()
	}
	return d.String() + " ago"
}

func formatWorldClock(arg string, now time.Time) (string, error) {
	trimmed := strings.TrimSpace(arg)
	if trimmed == "" {
		lines := make([]string, 0, len(defaultWorldClocks))
		for _, c := range defaultWorldClocks {
			loc, err := time.LoadLocation(c.zone)
			if err != nil {
				continue
			}
			lines = append(lines, fmt.Sprintf("%s: %s", c.label, now.In(loc).Format("2006-01-02 15:04:05 (Mon MST)")))
		}
		return strings.Join(lines, "\n"), nil
	}

	key := strings.ToLower(strings.ReplaceAll(trimmed, " ", ""))
	label := trimmed
	zone := trimmed
	if c, ok := cityTimezones[key]; ok {
		label = c.label
		zone = c.zone
	}
	loc, err := time.LoadLocation(zone)
	if err != nil {
		return "", model.ErrBadInput("未知城市或时区：" + trimmed + "（支持如 北京、东京、UTC、America/New_York）")
	}
	return fmt.Sprintf("🕒 %s (%s)\n%s", label, zone, now.In(loc).Format("2006-01-02 15:04:05 Mon MST (Z07:00)")), nil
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
			return "", model.ErrBadInput("骰子面数需在 2~10000 之间")
		}
		roll := randIntn(sides) + 1
		return fmt.Sprintf("🎲 1d%d = %d", sides, roll), nil
	}

	countStr, rest, _ := strings.Cut(s, "d")
	count := 1
	if countStr != "" {
		parsed, err := strconv.Atoi(countStr)
		if err != nil || parsed < 1 || parsed > maxDiceCount {
			return "", model.ErrBadInput("骰子数量需在 1~20 之间")
		}
		count = parsed
	}

	var mod int
	sidesStr := rest
	switch {
	case strings.Contains(rest, "+"):
		var modStr string
		sidesStr, modStr, _ = strings.Cut(rest, "+")
		parsedMod, err := strconv.Atoi(modStr)
		if err != nil || parsedMod < -maxDiceMod || parsedMod > maxDiceMod {
			return "", model.ErrBadInput("骰子加值格式有误（范围 -10000~10000）")
		}
		mod = parsedMod
	case strings.Contains(rest, "-"):
		var modStr string
		sidesStr, modStr, _ = strings.Cut(rest, "-")
		parsedMod, err := strconv.Atoi(modStr)
		if err != nil || parsedMod < -maxDiceMod || parsedMod > maxDiceMod {
			return "", model.ErrBadInput("骰子加值格式有误（范围 -10000~10000）")
		}
		mod = -parsedMod
	}

	sides, err := strconv.Atoi(sidesStr)
	if err != nil || sides < 2 || sides > maxDiceSides {
		return "", model.ErrBadInput("骰子面数需在 2~10000 之间")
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
	switch {
	case strings.Contains(trimmed, "\n"):
		parts = strings.Split(trimmed, "\n")
	case strings.ContainsAny(trimmed, ",，"):
		parts = strings.FieldsFunc(trimmed, func(r rune) bool { return r == ',' || r == '，' })
	default:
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

func pickItems(items []string, randIntn func(int) int) (string, error) {
	if len(items) == 0 {
		return "", usageError("/xpick <选项1> <选项2>...（或 /xpick <键名>）", "/xpick 火锅 烧烤 寿司")
	}
	if randIntn == nil {
		randIntn = cryptoRandIntn
	}
	return "🎯 " + items[randIntn(len(items))], nil
}

func wmoWeatherDesc(code int) (emoji, desc string) {
	switch code {
	case 0:
		return "☀️", "晴"
	case 1, 2:
		return "⛅", "多云"
	case 3:
		return "☁️", "阴"
	case 45, 48:
		return "🌫️", "雾"
	case 51, 53, 55, 56, 57:
		return "🌦️", "毛毛雨"
	case 61, 63, 65, 66, 67, 80, 81, 82:
		return "🌧️", "雨"
	case 71, 73, 75, 77, 85, 86:
		return "❄️", "雪"
	case 95, 96, 99:
		return "⛈️", "雷暴"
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

func formatWeatherReport(w weatherForecast) string {
	emoji, desc := wmoWeatherDesc(w.Code)
	lines := []string{
		fmt.Sprintf("%s %s · %s %.1f°C (体感 %.1f°C)", emoji, w.Place, desc, w.TempC, w.ApparentC),
		fmt.Sprintf("💧 湿度 %d%% | 💨 风速 %.1f km/h", w.HumidityPct, w.WindKMH),
	}
	for i := 0; i < len(w.DailyDates) && i < 3; i++ {
		if i >= len(w.DailyCodes) || i >= len(w.DailyMaxC) || i >= len(w.DailyMinC) {
			break
		}
		de, dd := wmoWeatherDesc(w.DailyCodes[i])
		prob := ""
		if i < len(w.DailyPrecipProb) && w.DailyPrecipProb[i] > 0 {
			prob = fmt.Sprintf(" ☔%d%%", w.DailyPrecipProb[i])
		}
		lines = append(lines, fmt.Sprintf("📅 %s %s%s %.0f~%.0f°C%s",
			w.DailyDates[i], de, dd, w.DailyMinC[i], w.DailyMaxC[i], prob))
	}
	return strings.Join(lines, "\n")
}

var jrrpActions = []string{
	"写单测", "Refactor", "合并 PR", "上线", "摸鱼",
	"买显卡", "抽卡", "清缓存", "调参", "早睡",
	"Code Review", "加仓", "升级依赖", "吃火锅", "发版本",
}

func computeJRRP(userID string, now time.Time) string {
	dateStr := now.In(shanghaiLoc).Format("2006-01-02")
	sum := sha256.Sum256([]byte("jrrp:" + userID + ":" + dateStr))
	score := int(binary.BigEndian.Uint16(sum[:2]) % 101)

	var tier string
	switch {
	case score == 100:
		tier = "👑 大吉 (SSR)"
	case score >= 80:
		tier = "🌟 大吉"
	case score >= 60:
		tier = "✨ 吉"
	case score >= 40:
		tier = "🌤️ 中平"
	case score >= 20:
		tier = "☁️ 小凶"
	default:
		tier = "💀 凶 (宜备份)"
	}

	goodIdx := int(sum[2]) % len(jrrpActions)
	badIdx := int(sum[3]) % len(jrrpActions)
	if badIdx == goodIdx {
		badIdx = (badIdx + 1) % len(jrrpActions)
	}

	return strings.Join([]string{
		fmt.Sprintf("🍀 今日人品 (%s): %d/100 · %s", dateStr, score, tier),
		fmt.Sprintf("✅ 宜：%s  |  ❌ 忌：%s", jrrpActions[goodIdx], jrrpActions[badIdx]),
	}, "\n")
}

func decodeBase64URLSegment(seg string) ([]byte, error) {
	if b, err := base64.RawURLEncoding.DecodeString(seg); err == nil {
		return b, nil
	}
	return base64.URLEncoding.DecodeString(seg)
}

func decodeJWTInspection(raw string, now time.Time) (string, error) {
	tok := strings.TrimSpace(raw)
	if len(tok) > 7 && strings.EqualFold(tok[:7], "Bearer ") {
		tok = strings.TrimSpace(tok[7:])
	}
	parts := strings.Split(tok, ".")
	if len(parts) != 3 {
		return "", model.ErrBadInput("JWT 格式有误，应为 header.payload.signature 三段式")
	}

	hdrBytes, err := decodeBase64URLSegment(parts[0])
	if err != nil {
		return "", model.ErrBadInput("JWT Header Base64 解码失败")
	}
	payBytes, err := decodeBase64URLSegment(parts[1])
	if err != nil {
		return "", model.ErrBadInput("JWT Payload Base64 解码失败")
	}

	var hdr map[string]any
	if err := json.Unmarshal(hdrBytes, &hdr); err != nil {
		return "", model.ErrBadInput("JWT Header 不是合法 JSON")
	}
	var payload map[string]any
	if err := json.Unmarshal(payBytes, &payload); err != nil {
		return "", model.ErrBadInput("JWT Payload 不是合法 JSON")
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
	lines = append(lines, "🔐 JWT ("+strings.Join(meta, ", ")+")")

	if expSec, ok := payload["exp"].(float64); ok {
		expAt := time.Unix(int64(expSec), 0)
		rel := formatRelativeTime(now.Sub(expAt))
		status := "✅ 有效 (" + rel + ")"
		if !expAt.After(now) {
			status = "⚠️ 已过期 (" + rel + ")"
		}
		lines = append(lines, fmt.Sprintf("⏱️ exp: %s · %s", expAt.In(shanghaiLoc).Format("2006-01-02 15:04:05 MST"), status))
	}

	prettyPayload, err := json.MarshalIndent(payload, "", "  ")
	if err == nil {
		lines = append(lines, model.TruncateRunes(string(prettyPayload), 2048))
	}
	return strings.Join(lines, "\n"), nil
}
