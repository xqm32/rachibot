package command

import (
	"context"
	"fmt"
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

func isWorldClockQuery(inv dsl.Invocation) bool {
	arg, ok := matchWord(inv.Msg, "time")
	if !ok {
		return false
	}
	trimmed := strings.TrimSpace(arg)
	if trimmed == "" {
		return true
	}
	key := strings.ToLower(strings.ReplaceAll(trimmed, " ", ""))
	if _, known := cityTimezones[key]; known {
		return true
	}
	if !strings.ContainsFunc(trimmed, unicode.IsSpace) {
		_, err := time.LoadLocation(trimmed)
		return err == nil
	}
	return false
}

func isRollQuery(inv dsl.Invocation) bool {
	expr, ok := matchWord(inv.Msg, "roll")
	if !ok {
		return false
	}
	trimmed := strings.TrimSpace(expr)
	return trimmed == "" || strings.ContainsFunc(trimmed, unicode.IsDigit)
}

func handleTimestamp(_ context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	arg, ok := matchWord(inv.Msg, "ts")
	if !ok {
		return nil, model.ErrBadInput("invalid ts command")
	}
	if arg == "" {
		arg = strings.TrimSpace(inv.Ref)
	}
	out, err := formatTimestampQuery(arg, d.now())
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleWorldClock(_ context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	arg, ok := matchWord(inv.Msg, "time")
	if !ok {
		return nil, model.ErrBadInput("invalid time command")
	}
	out, err := formatWorldClock(arg, d.now())
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleRoll(_ context.Context, _ *Deps, inv dsl.Invocation) (model.Response, error) {
	expr, ok := matchWord(inv.Msg, "roll")
	if !ok {
		return nil, model.ErrBadInput("invalid roll command")
	}
	out, err := parseAndRollDice(expr, nil)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handlePick(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	rest, ok := matchWord(inv.Msg, "pick")
	if !ok {
		return nil, model.ErrBadInput("invalid pick command")
	}
	candidates := splitPickCandidates(rest)
	if len(candidates) == 1 && d != nil && d.KV != nil {
		if stored, found, err := d.KV.Get(ctx, store.Key(candidates[0])); err == nil && found {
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

func isWeatherCommand(inv dsl.Invocation) bool {
	_, ok := matchWeatherPrefix(inv.Msg)
	return ok
}

func handleWeather(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	city, ok := matchWeatherPrefix(inv.Msg)
	if !ok {
		return nil, model.ErrBadInput("invalid weather command")
	}
	if city == "" {
		city = strings.TrimSpace(inv.Ref)
	}
	if city == "" {
		return nil, model.ErrBadInput("city is required")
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
		return nil, model.ErrMissing("city not found: " + city)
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

func handleJWT(_ context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	rest, ok := matchWord(inv.Msg, "jwt")
	if !ok {
		return nil, model.ErrBadInput("invalid jwt command")
	}
	tok := strings.TrimSpace(rest)
	if tok == "" {
		tok = strings.TrimSpace(inv.Ref)
	}
	if tok == "" {
		return nil, model.ErrBadInput("usage: jwt <token>")
	}
	out, err := decodeJWTInspection(tok, d.now())
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}
