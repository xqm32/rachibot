package command

import (
	"context"
	"fmt"
	"log/slog"
	"net/http"
	"net/url"
	"strings"
	"time"
	"unicode"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
)

var (
	openMeteoGeoURL      = "https://geocoding-api.open-meteo.com/v1/search"
	openMeteoForecastURL = "https://api.open-meteo.com/v1/forecast"
)

func parseWorldClockCmd(inv dsl.Invocation) (string, bool) {
	arg, ok := matchWord(inv.Msg, "time")
	if !ok {
		return "", false
	}
	trimmed := strings.TrimSpace(arg)
	if trimmed == "" {
		return arg, true
	}
	key := strings.ToLower(strings.ReplaceAll(trimmed, " ", ""))
	if _, known := cityTimezones[key]; known {
		return arg, true
	}
	if !strings.ContainsFunc(trimmed, unicode.IsSpace) {
		if _, err := time.LoadLocation(trimmed); err == nil {
			return arg, true
		}
	}
	return "", false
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

func handleTimestamp(_ context.Context, d *Deps, inv dsl.Invocation, arg string) (model.Response, error) {
	if arg == "" {
		arg = strings.TrimSpace(inv.Ref)
	}
	out, err := formatTimestampQuery(arg, d.now())
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleWorldClock(_ context.Context, d *Deps, _ dsl.Invocation, arg string) (model.Response, error) {
	out, err := formatWorldClock(arg, d.now())
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleRoll(_ context.Context, _ *Deps, _ dsl.Invocation, expr string) (model.Response, error) {
	out, err := parseAndRollDice(expr, nil)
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
	out, err := pickItems(candidates, nil)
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
		return nil, usageError("/xweather <城市名> 或 /x天气 <城市名>", "/x天气 上海")
	}

	geoURL := fmt.Sprintf("%s?name=%s&count=1&language=zh&format=json", openMeteoGeoURL, url.QueryEscape(city))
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
		return nil, model.ErrMissing("未找到城市：" + city)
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

	return textResp(formatWeatherReport(weatherForecast{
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

func handleJRRP(_ context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	return textResp(computeJRRP(inv.QQ, d.now())), nil
}

func handleJWT(_ context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	tok := strings.TrimSpace(rest)
	if tok == "" {
		tok = strings.TrimSpace(inv.Ref)
	}
	if tok == "" {
		return nil, usageError("/xjwt <Token>（或回复 Token 发送 /xjwt）", "/xjwt eyJhbGciOi...")
	}
	out, err := decodeJWTInspection(tok, d.now())
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}
