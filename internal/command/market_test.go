package command

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
)

func TestResolveQuoteSymbolAndAmountGuard(t *testing.T) {
	cases := []struct {
		raw        string
		wantOK     bool
		wantSymbol string
		wantSecID  string
	}{
		{"$NVDA", true, "NVDA", ""},
		{"$USB", true, "USB", ""},
		{"$USO", true, "USO", ""},
		{"$USFD", true, "USFD", ""},
		{"$USM", true, "USM", ""},
		{"$us:AAPL", true, "AAPL", ""},
		{"$us.BRK.B", true, "BRK-B", ""},
		{"$brk.b", true, "BRK-B", ""},
		{"$600519", true, "600519.SS", "1.600519"},
		{"$000001", true, "000001.SZ", "0.000001"},
		{"$300750", true, "300750.SZ", "0.300750"},
		{"$430047", true, "430047.BJ", "0.430047"},
		{"$920001", true, "920001.BJ", "0.920001"},
		{"$00700", true, "0700.HK", "116.00700"},
		{"$9988.hk", true, "9988.HK", "116.09988"},
		{"$hk00000", false, "", ""},
		{"$hk0", false, "", ""},
		{"$sh601318", true, "601318.SS", "1.601318"},
		{"$大盘", true, "000001.SS", "1.000001"},
		{"$纳指", true, "^IXIC", ""},
		{"$btc", true, "BTC-USD", ""},
		// Dollar amounts must NOT be misclassified as tickers.
		{"$100", false, "", ""},
		{"$50.5", false, "", ""},
		{"$1,299", false, "", ""},
		{"$", false, "", ""},
		{"NVDA", false, "", ""},
	}
	for _, tc := range cases {
		got, ok := resolveQuoteSymbol(tc.raw)
		if ok != tc.wantOK {
			t.Errorf("resolveQuoteSymbol(%q) ok = %v, want %v (got=%+v)", tc.raw, ok, tc.wantOK, got)
			continue
		}
		if ok && (got.Symbol != tc.wantSymbol || got.EastMoneySecID != tc.wantSecID) {
			t.Errorf("resolveQuoteSymbol(%q) = (sym=%q, secid=%q), want (%q, %q)",
				tc.raw, got.Symbol, got.EastMoneySecID, tc.wantSymbol, tc.wantSecID)
		}
	}

	embedded := extractMarketTokens(`compare ($NVDA), "$AAPL", [$MSFT], 「$00700」, （$600519）, 【$btc】, $BRK.B., $9988.hk. and $100.`, 12)
	wantEmbedded := []string{"NVDA", "AAPL", "MSFT", "0700.HK", "600519.SS", "BTC-USD", "BRK-B", "9988.HK"}
	if len(embedded) != len(wantEmbedded) {
		t.Fatalf("extractMarketTokens len = %d (%+v), want %d", len(embedded), embedded, len(wantEmbedded))
	}
	for i, want := range wantEmbedded {
		if embedded[i].Symbol != want {
			t.Fatalf("extractMarketTokens[%d] = %q, want %q", i, embedded[i].Symbol, want)
		}
	}
}

func TestParseFXQuery(t *testing.T) {
	cases := []struct {
		msg      string
		wantOK   bool
		wantAmt  float64
		wantFrom string
		wantTo   string
	}{
		{"100 usd", true, 100, "USD", "CNY"},
		{"5000 jpy to cny", true, 5000, "JPY", "CNY"},
		{"200USD -> HKD", true, 200, "USD", "HKD"},
		{"100 cny", true, 100, "CNY", "USD"},
		{"fx eur", true, 1, "EUR", "CNY"},
		{"fx 50 gbp jpy", true, 50, "GBP", "JPY"},
		// Bare numbers or regular sentences must not match FX.
		{"404", false, 0, "", ""},
		{"100 apples", false, 0, "", ""},
		{"usd", false, 0, "", ""},
	}
	for _, tc := range cases {
		got, ok := parseFXQuery(tc.msg)
		if ok != tc.wantOK {
			t.Errorf("parseFXQuery(%q) ok = %v, want %v (%+v)", tc.msg, ok, tc.wantOK, got)
			continue
		}
		if ok && (got.Amount != tc.wantAmt || got.From != tc.wantFrom || got.To != tc.wantTo) {
			t.Errorf("parseFXQuery(%q) = %+v, want (%v, %s, %s)", tc.msg, got, tc.wantAmt, tc.wantFrom, tc.wantTo)
		}
	}
}

func TestMarketQuotesStage1FallbackAndStage2Enrich(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/yahoo/NVDA":
			_, _ = w.Write([]byte(`{"chart":{"result":[{"meta":{"symbol":"NVDA","currency":"USD","shortName":"NVIDIA Corp","regularMarketPrice":138.5,"previousClose":135.0,"regularMarketDayHigh":140.0,"regularMarketDayLow":134.2,"postMarketPrice":139.2}}]}}`))
		case "/yahoo/600519.SS":
			w.WriteHeader(http.StatusBadGateway)
		case "/eastmoney":
			secid := r.URL.Query().Get("secid")
			if secid != "1.600519" {
				w.WriteHeader(http.StatusNotFound)
				return
			}
			_, _ = w.Write([]byte(`{"data":{"f57":"600519","f58":"贵州茅台","f43":1520.5,"f44":1530.0,"f45":1508.0,"f60":1500.0,"f169":20.5,"f170":1.37}}`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	origYahoo, origEM := yahooChartBaseURL, eastMoneyQuoteURL
	yahooChartBaseURL = srv.URL + "/yahoo"
	eastMoneyQuoteURL = srv.URL + "/eastmoney"
	defer func() {
		yahooChartBaseURL = origYahoo
		eastMoneyQuoteURL = origEM
	}()

	d := &Deps{KV: newMemKV(), HTTPClient: srv.Client()}

	// Stage 1: batch query covering Yahoo pre/post-market + EastMoney fallback for A-share.
	inv, err := dsl.Parse(model.Request{Msg: "$NVDA $600519"})
	if err != nil {
		t.Fatal(err)
	}
	resp, handled, err := RunShortCircuit(context.Background(), d, inv)
	if err != nil || !handled {
		t.Fatalf("RunShortCircuit($NVDA $600519) = (handled=%v, err=%v)", handled, err)
	}
	text := model.ResponseText(resp)
	if !strings.Contains(text, "NVIDIA Corp (NVDA)") || !strings.Contains(text, "盘后 139.20") || !strings.Contains(text, "贵州茅台 (600519.SS)") {
		t.Fatalf("unexpected batch quote output:\n%s", text)
	}

	// Stage 2: model-prefixed prompt embeds <market-quotes> context without short-circuiting,
	// while skipping shell env vars ($PATH, $API_KEY) and markdown code blocks/inline code.
	aiInv, err := dsl.Parse(model.Request{
		Msg: "/g compare $NVDA and $100 budget with $PATH $API_KEY `$MSFT` ```bash\necho $AAPL\n```",
	})
	if err != nil {
		t.Fatal(err)
	}
	if _, h, e := RunShortCircuit(context.Background(), d, aiInv); e != nil || h {
		t.Fatalf("explicit /model must skip Stage 1 quotes: handled=%v err=%v", h, e)
	}
	outcome, err := RunEnrichers(context.Background(), d, aiInv)
	if err != nil {
		t.Fatalf("RunEnrichers err=%v", err)
	}
	cont, ok := outcome.(ContinueOutcome)
	if !ok || len(cont.Delta.Parts) != 1 {
		t.Fatalf("RunEnrichers = (%#v)", outcome)
	}
	tp, ok := cont.Delta.Parts[0].(model.TextPart)
	if !ok || !strings.Contains(tp.Text, "<market-quotes>") || !strings.Contains(tp.Text, "138.50 USD") || strings.Contains(tp.Text, "AAPL") || strings.Contains(tp.Text, "MSFT") {
		t.Fatalf("unexpected Stage 2 market part: %#v", cont.Delta.Parts[0])
	}

	// parseMarketQuery supports all 12 watchlist tickers without hitting the old 6-query cap.
	twelve, ok := parseMarketQuery("$NVDA $AAPL $MSFT $GOOG $AMZN $META $TSLA $AMD $INTC $NFLX $AVGO $BTC")
	if !ok || len(twelve) != 12 {
		t.Fatalf("expected 12 tickers parsed, got len=%d ok=%v", len(twelve), ok)
	}
}

func TestFXCommand(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/USD" {
			_, _ = w.Write([]byte(`{"result":"success","time_last_update_utc":"Wed, 09 Dec 2026 00:00:01 +0000","rates":{"CNY":7.2,"JPY":150.0}}`))
			return
		}
		w.WriteHeader(http.StatusNotFound)
	}))
	defer srv.Close()

	origFX := fxRatesBaseURL
	fxRatesBaseURL = srv.URL
	defer func() { fxRatesBaseURL = origFX }()

	d := &Deps{KV: newMemKV(), HTTPClient: srv.Client()}
	inv, _ := dsl.Parse(model.Request{Msg: "100 usd"})
	resp, handled, err := RunShortCircuit(t.Context(), d, inv)
	if err != nil || !handled {
		t.Fatalf("RunShortCircuit(100 usd) = (%v, %v, %v)", resp, handled, err)
	}
	if got := model.ResponseText(resp); !strings.Contains(got, "100 USD = 720.00 CNY") || !strings.Contains(got, "1 USD = 7.2000 CNY") {
		t.Fatalf("unexpected FX output:\n%s", got)
	}
}
