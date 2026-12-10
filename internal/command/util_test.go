package command

import (
	"math"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
)

func TestTimeAndWorldClock(t *testing.T) {
	fixed := time.Date(2026, time.May, 10, 4, 30, 0, 0, time.UTC)

	geoSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Query().Get("name") == "Reykjavik" {
			_, _ = w.Write([]byte(`{"results":[{"name":"Reykjavík","country":"Iceland","timezone":"Atlantic/Reykjavik"}]}`))
			return
		}
		_, _ = w.Write([]byte(`{}`))
	}))
	defer geoSrv.Close()

	origGeo := openMeteoGeoURL
	openMeteoGeoURL = geoSrv.URL
	defer func() { openMeteoGeoURL = origGeo }()

	d := &Deps{KV: newMemKV(), HTTPClient: geoSrv.Client(), Clock: func() time.Time { return fixed }}

	// bare time shows world clocks + unix timestamp
	inv, _ := dsl.Parse(model.Request{Msg: "time"})
	r, ok, err := RunShortCircuit(t.Context(), d, inv)
	if err != nil || !ok || !strings.Contains(model.ResponseText(r), "上海 ·") || !strings.Contains(model.ResponseText(r), "⏱️") {
		t.Fatalf("time bare = (%q, %v, %v)", model.ResponseText(r), ok, err)
	}

	// time milliseconds
	inv, _ = dsl.Parse(model.Request{Msg: "time 1778387400000"})
	r, ok, err = RunShortCircuit(t.Context(), d, inv)
	if err != nil || !ok || !strings.Contains(model.ResponseText(r), "(ms,") {
		t.Fatalf("time ms = (%q, %v, %v)", model.ResponseText(r), ok, err)
	}

	// time tokyo + Open-Meteo city geocoding fallback ("time Reykjavik") + false positive guard ("time to sleep")
	inv, _ = dsl.Parse(model.Request{Msg: "time tokyo"})
	r, ok, err = RunShortCircuit(t.Context(), d, inv)
	if err != nil || !ok || !strings.Contains(model.ResponseText(r), "Asia/Tokyo") {
		t.Fatalf("time tokyo = (%q, %v, %v)", model.ResponseText(r), ok, err)
	}
	inv, _ = dsl.Parse(model.Request{Msg: "time Reykjavik"})
	r, ok, err = RunShortCircuit(t.Context(), d, inv)
	if err != nil || !ok || !strings.Contains(model.ResponseText(r), "Atlantic/Reykjavik") {
		t.Fatalf("time Reykjavik = (%q, %v, %v)", model.ResponseText(r), ok, err)
	}
	inv, _ = dsl.Parse(model.Request{Msg: "time to sleep"})
	if _, handled, err := RunShortCircuit(t.Context(), d, inv); err != nil || handled {
		t.Fatalf("natural English 'time to sleep' should not trigger world clock: handled=%v err=%v", handled, err)
	}
}

func TestRollAndPick(t *testing.T) {
	out, err := parseAndRollDice("3d6+2", func(int) int { return 4 }) // rolls 5 each -> 15 + 2 = 17
	if err != nil || out != "🎲 3d6+2 = 17 ([5, 5, 5] +2)" {
		t.Fatalf("parseAndRollDice = (%q, %v)", out, err)
	}
	if _, err := parseAndRollDice("99d6", nil); err == nil {
		t.Fatal("expected error for dice count > 20")
	}
	if _, err := parseAndRollDice("1d6+999999", nil); err == nil || !strings.Contains(err.Error(), "-100000~100000") {
		t.Fatalf("expected -100000~100000 modifier error, got %v", err)
	}
	for _, bad := range []string{"1d20--5", "1d20+-5", "1d20++5", "1d20-+5", "1d20+", "1d20-", "1d20+5-3"} {
		if _, err := parseAndRollDice(bad, nil); err == nil {
			t.Fatalf("expected error for malformed dice modifier %q", bad)
		}
	}

	kv := newMemKV()
	_ = kv.Set(t.Context(), store.Key("lunch"), "火锅 | 烧烤 | 日料")
	d := &Deps{KV: kv}

	// "roll back" without digits must not falsely trigger dice roller.
	inv, _ := dsl.Parse(model.Request{Msg: "roll back deploy"})
	if _, handled, err := RunShortCircuit(t.Context(), d, inv); err != nil || handled {
		t.Fatalf("'roll back deploy' should not trigger roll: handled=%v err=%v", handled, err)
	}

	// pick with 、 delimiter
	if got := splitPickCandidates("拉面、牛肉面、乌冬"); len(got) != 3 {
		t.Fatalf("splitPickCandidates(、) = %v", got)
	}

	// pick from Redis key with | delimiters
	inv, _ = dsl.Parse(model.Request{Msg: "pick lunch"})
	r, ok, err := RunShortCircuit(t.Context(), d, inv)
	if err != nil || !ok {
		t.Fatalf("pick lunch = (%+v, %v, %v)", r, ok, err)
	}
	picked := model.ResponseText(r)
	if picked != "🎯 火锅" && picked != "🎯 烧烤" && picked != "🎯 日料" {
		t.Fatalf("unexpected pick result: %q", picked)
	}
}

func TestWeatherCommand(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/geo":
			_, _ = w.Write([]byte(`{"results":[{"name":"上海","country":"中国","admin1":"上海市","latitude":31.2222,"longitude":121.4581}]}`))
		case "/forecast":
			_, _ = w.Write([]byte(`{"current":{"temperature_2m":23.5,"relative_humidity_2m":60,"apparent_temperature":24.1,"weather_code":1,"wind_speed_10m":12.3},"daily":{"time":["2026-05-10","2026-05-11"],"weather_code":[1,61],"temperature_2m_max":[26,22],"temperature_2m_min":[18,16],"precipitation_probability_max":[10,80]}}`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	origGeo, origFC := openMeteoGeoURL, openMeteoForecastURL
	openMeteoGeoURL = srv.URL + "/geo"
	openMeteoForecastURL = srv.URL + "/forecast"
	defer func() {
		openMeteoGeoURL = origGeo
		openMeteoForecastURL = origFC
	}()

	d := &Deps{KV: newMemKV(), HTTPClient: srv.Client()}
	inv, _ := dsl.Parse(model.Request{Msg: "天气 上海"})
	r, ok, err := RunShortCircuit(t.Context(), d, inv)
	if err != nil || !ok {
		t.Fatalf("天气 上海 = (%v, %v, %v)", r, ok, err)
	}
	text := model.ResponseText(r)
	if !strings.Contains(text, "上海, 上海市") || !strings.Contains(text, "23.5°C") || !strings.Contains(text, "☔80%") {
		t.Fatalf("unexpected weather output:\n%s", text)
	}

	// Long city query (>= 42 runes) must still match weather prefix command via PrefixWords.
	longCity := strings.Repeat("a", 50)
	invLong, _ := dsl.Parse(model.Request{Msg: "weather " + longCity})
	if rLong, okLong, errLong := RunShortCircuit(t.Context(), d, invLong); errLong != nil || !okLong || !strings.Contains(model.ResponseText(rLong), "上海") {
		t.Fatalf("long weather command bypassed short-circuit: (%v, %v, %v)", rLong, okLong, errLong)
	}
}

func TestFormatRelativeTimeLocaleAndMinInt64(t *testing.T) {
	if got := formatRelativeTime(i18n.Zh, 0); got != "刚刚" {
		t.Fatalf("Zh(0) = %q, want 刚刚", got)
	}
	if got := formatRelativeTime(i18n.En, 0); got != "just now" {
		t.Fatalf("En(0) = %q, want just now", got)
	}
	if got := formatRelativeTime(i18n.Zh, 5*time.Second); got != "5s前" {
		t.Fatalf("Zh(5s) = %q, want 5s前", got)
	}
	if got := formatRelativeTime(i18n.En, -5*time.Second); got != "in 5s" {
		t.Fatalf("En(-5s) = %q, want in 5s", got)
	}
	minGot := formatRelativeTime(i18n.En, math.MinInt64)
	if !strings.HasPrefix(minGot, "in ") || strings.Contains(minGot, "-") {
		t.Fatalf("MinInt64 overflowed: %q", minGot)
	}
}

func TestJRRPCommand(t *testing.T) {
	fixed := time.Date(2026, time.May, 10, 4, 0, 0, 0, time.UTC)
	d := &Deps{KV: newMemKV(), Clock: func() time.Time { return fixed }}

	// JRRP determinism per user per Shanghai day
	inv1, _ := dsl.Parse(model.Request{QQ: "user123", Msg: "jrrp"})
	r1, ok, err := RunShortCircuit(t.Context(), d, inv1)
	if err != nil || !ok {
		t.Fatalf("jrrp = (%v, %v, %v)", r1, ok, err)
	}
	r2, _, _ := RunShortCircuit(t.Context(), d, inv1)
	if model.ResponseText(r1) != model.ResponseText(r2) || !strings.Contains(model.ResponseText(r1), "/100") {
		t.Fatalf("jrrp not deterministic or malformed: %q vs %q", model.ResponseText(r1), model.ResponseText(r2))
	}
}
