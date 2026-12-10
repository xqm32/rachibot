package command

import (
	"context"
	"fmt"
	"log/slog"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"time"
	"unicode"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
)

var (
	openMeteoGeoURL      = "https://geocoding-api.open-meteo.com/v1/search"
	openMeteoForecastURL = "https://api.open-meteo.com/v1/forecast"
)

var timeProseStopwords = map[string]struct{}{
	"to": {}, "is": {}, "for": {}, "of": {}, "in": {}, "on": {}, "at": {},
	"the": {}, "a": {}, "an": {}, "was": {}, "will": {}, "has": {}, "have": {},
	"with": {}, "out": {}, "up": {}, "off": {}, "back": {}, "ago": {}, "flies": {},
	"money": {}, "left": {}, "zone": {}, "zones": {}, "it": {}, "as": {}, "or": {},
}

func isDateTimeOrTimestamp(s string) bool {
	if s == "" || strings.EqualFold(s, "now") {
		return true
	}
	if _, err := strconv.ParseInt(s, 10, 64); err == nil {
		return true
	}
	for _, layout := range []string{time.RFC3339, "2006-01-02 15:04:05", "2006-01-02 15:04", "2006-01-02"} {
		if _, err := time.ParseInLocation(layout, s, shanghaiLoc); err == nil {
			return true
		}
	}
	return false
}

func parseTimeCmd(inv dsl.Invocation) (string, bool) {
	arg, ok := matchWord(inv.Msg, "time")
	if !ok {
		return "", false
	}
	trimmed := strings.TrimSpace(arg)
	if isDateTimeOrTimestamp(trimmed) {
		return trimmed, true
	}
	key := strings.ToLower(strings.ReplaceAll(trimmed, " ", ""))
	if _, known := cityTimezones[key]; known {
		return trimmed, true
	}
	fields := strings.Fields(trimmed)
	if len(fields) == 1 {
		if _, err := time.LoadLocation(fields[0]); err == nil {
			return trimmed, true
		}
	}
	if len(fields) > 2 {
		return "", false
	}
	for _, f := range fields {
		if _, stop := timeProseStopwords[strings.ToLower(f)]; stop {
			return "", false
		}
	}
	return trimmed, true
}

func parseRollCmd(inv dsl.Invocation) (string, bool) {
	expr, ok := matchWord(inv.Msg, "roll")
	if !ok {
		return "", false
	}
	trimmed := strings.TrimSpace(expr)
	if trimmed == "" || strings.ContainsFunc(trimmed, unicode.IsDigit) {
		return expr, true
	}
	return "", false
}

func handleTime(ctx context.Context, d *Deps, _ dsl.Invocation, arg string) (model.Response, error) {
	now := d.now()
	trimmed := strings.TrimSpace(arg)
	if trimmed == "" {
		clocks, err := formatWorldClockLocale(i18n.FromContext(ctx), "", now)
		if err != nil {
			return nil, err
		}
		return textResp(clocks + "\n" + fmt.Sprintf("⏱️ %d s | %d ms", now.Unix(), now.UnixMilli())), nil
	}
	if isDateTimeOrTimestamp(trimmed) {
		out, err := formatTimestampQueryLocale(i18n.FromContext(ctx), trimmed, now)
		if err != nil {
			return nil, err
		}
		return textResp(out), nil
	}
	key := strings.ToLower(strings.ReplaceAll(trimmed, " ", ""))
	if _, known := cityTimezones[key]; known {
		out, err := formatWorldClockLocale(i18n.FromContext(ctx), trimmed, now)
		if err != nil {
			return nil, err
		}
		return textResp(out), nil
	}
	if !strings.ContainsFunc(trimmed, unicode.IsSpace) {
		if _, err := time.LoadLocation(trimmed); err == nil {
			out, fmtErr := formatWorldClockLocale(i18n.FromContext(ctx), trimmed, now)
			if fmtErr != nil {
				return nil, fmtErr
			}
			return textResp(out), nil
		}
	}

	geoURL := fmt.Sprintf("%s?name=%s&count=1&language=%s&format=json", openMeteoGeoURL, url.QueryEscape(trimmed), i18n.FromContext(ctx).String())
	geo, err := fetchJSON[struct {
		Results []struct {
			Name     string `json:"name"`
			Country  string `json:"country"`
			Admin1   string `json:"admin1"`
			Timezone string `json:"timezone"`
		} `json:"results"`
	}](ctx, d.http(), http.MethodGet, geoURL, nil, nil, maxShortRespBytes)
	if err != nil {
		return nil, err
	}
	if len(geo.Results) == 0 || strings.TrimSpace(geo.Results[0].Timezone) == "" {
		return nil, model.ErrMissing(i18n.Pick(ctx, "未找到城市或时区：", "City or timezone not found: ") + trimmed)
	}
	locInfo := geo.Results[0]
	tz, err := time.LoadLocation(locInfo.Timezone)
	if err != nil {
		return nil, model.ErrMissing(i18n.Pick(ctx, "未找到城市或时区：", "City or timezone not found: ") + trimmed)
	}
	place := locInfo.Name
	if locInfo.Admin1 != "" && locInfo.Admin1 != locInfo.Name {
		place += ", " + locInfo.Admin1
	} else if locInfo.Country != "" {
		place += ", " + locInfo.Country
	}
	return textResp(fmt.Sprintf("🕒 %s (%s)\n%s", place, locInfo.Timezone, now.In(tz).Format("2006-01-02 15:04:05 Mon MST (Z07:00)"))), nil
}

func handleRoll(ctx context.Context, _ *Deps, _ dsl.Invocation, expr string) (model.Response, error) {
	out, err := parseAndRollDiceLocale(i18n.FromContext(ctx), expr, nil)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handlePick(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	candidates := splitPickCandidates(rest)
	if len(candidates) == 1 && d != nil && d.KV != nil {
		stored, found, err := d.KV.Get(ctx, store.Key(candidates[0]))
		if err != nil {
			slog.WarnContext(ctx, "load pick list failed", "key", candidates[0], "err", err)
		} else if found {
			if fromKV := splitPickCandidates(stored); len(fromKV) > 0 {
				candidates = fromKV
			}
		}
	}
	if len(candidates) == 0 && inv.Ref != "" {
		candidates = splitPickCandidates(inv.Ref)
	}
	out, err := pickItemsLocale(i18n.FromContext(ctx), candidates, nil)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func matchWeatherPrefix(msg string) (city string, ok bool) {
	for _, prefix := range []string{"weather", "天气"} {
		if rest, matched := matchWord(msg, prefix); matched {
			return strings.TrimSpace(rest), true
		}
	}
	return "", false
}

func handleWeather(ctx context.Context, d *Deps, inv dsl.Invocation, city string) (model.Response, error) {
	if city == "" {
		city = strings.TrimSpace(inv.Ref)
	}
	if city == "" {
		return nil, usageErrorCtx(ctx,
			"/x weather <城市名> 或 /x 天气 <城市名>", "/x 天气 上海",
			"/x weather <city>", "/x weather Tokyo",
		)
	}

	geoURL := fmt.Sprintf("%s?name=%s&count=1&language=%s&format=json", openMeteoGeoURL, url.QueryEscape(city), i18n.FromContext(ctx).String())
	geo, err := fetchJSON[struct {
		Results []struct {
			Name      string  `json:"name"`
			Country   string  `json:"country"`
			Admin1    string  `json:"admin1"`
			Latitude  float64 `json:"latitude"`
			Longitude float64 `json:"longitude"`
		} `json:"results"`
	}](ctx, d.http(), http.MethodGet, geoURL, nil, nil, maxShortRespBytes)
	if err != nil {
		return nil, err
	}
	if len(geo.Results) == 0 {
		return nil, model.ErrMissing(i18n.Pick(ctx, "未找到城市：", "City not found: ") + city)
	}
	loc := geo.Results[0]
	place := loc.Name
	if loc.Admin1 != "" && loc.Admin1 != loc.Name {
		place += ", " + loc.Admin1
	} else if loc.Country != "" {
		place += ", " + loc.Country
	}

	fcURL := fmt.Sprintf(
		"%s?latitude=%.4f&longitude=%.4f&current=temperature_2m,relative_humidity_2m,apparent_temperature,weather_code,wind_speed_10m&daily=weather_code,temperature_2m_max,temperature_2m_min,precipitation_probability_max&forecast_days=3&timezone=auto",
		openMeteoForecastURL, loc.Latitude, loc.Longitude,
	)
	fc, err := fetchJSON[struct {
		Current struct {
			Temp      float64 `json:"temperature_2m"`
			Humidity  int     `json:"relative_humidity_2m"`
			Apparent  float64 `json:"apparent_temperature"`
			Code      int     `json:"weather_code"`
			WindSpeed float64 `json:"wind_speed_10m"`
		} `json:"current"`
		Daily struct {
			Time       []string  `json:"time"`
			Code       []int     `json:"weather_code"`
			Max        []float64 `json:"temperature_2m_max"`
			Min        []float64 `json:"temperature_2m_min"`
			PrecipProb []int     `json:"precipitation_probability_max"`
		} `json:"daily"`
	}](ctx, d.http(), http.MethodGet, fcURL, nil, nil, maxShortRespBytes)
	if err != nil {
		return nil, err
	}

	return textResp(formatWeatherReportLocale(i18n.FromContext(ctx), weatherForecast{
		Place:           place,
		TempC:           fc.Current.Temp,
		ApparentC:       fc.Current.Apparent,
		HumidityPct:     fc.Current.Humidity,
		WindKMH:         fc.Current.WindSpeed,
		Code:            fc.Current.Code,
		DailyDates:      fc.Daily.Time,
		DailyCodes:      fc.Daily.Code,
		DailyMaxC:       fc.Daily.Max,
		DailyMinC:       fc.Daily.Min,
		DailyPrecipProb: fc.Daily.PrecipProb,
	})), nil
}

func handleJRRP(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	return textResp(computeJRRPLocale(i18n.FromContext(ctx), inv.QQ, d.now())), nil
}
