package command

import (
	"crypto/rand"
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

	return "", model.ErrBadInput("invalid timestamp or datetime")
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
		return "", model.ErrBadInput("unknown city or timezone: " + trimmed)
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
			return "", model.ErrBadInput("dice sides must be between 2 and 10000")
		}
		roll := randIntn(sides) + 1
		return fmt.Sprintf("🎲 1d%d = %d", sides, roll), nil
	}

	countStr, rest, _ := strings.Cut(s, "d")
	count := 1
	if countStr != "" {
		parsed, err := strconv.Atoi(countStr)
		if err != nil || parsed < 1 || parsed > maxDiceCount {
			return "", model.ErrBadInput("dice count must be between 1 and 20")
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
			return "", model.ErrBadInput("invalid dice modifier")
		}
		mod = parsedMod
	case strings.Contains(rest, "-"):
		var modStr string
		sidesStr, modStr, _ = strings.Cut(rest, "-")
		parsedMod, err := strconv.Atoi(modStr)
		if err != nil || parsedMod < -maxDiceMod || parsedMod > maxDiceMod {
			return "", model.ErrBadInput("invalid dice modifier")
		}
		mod = -parsedMod
	}

	sides, err := strconv.Atoi(sidesStr)
	if err != nil || sides < 2 || sides > maxDiceSides {
		return "", model.ErrBadInput("dice sides must be between 2 and 10000")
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
		return "", model.ErrBadInput("no options provided")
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
