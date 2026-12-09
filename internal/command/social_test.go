package command

import (
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
)

func TestWatchlistCommands(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"chart":{"result":[{"meta":{"symbol":"NVDA","currency":"USD","shortName":"NVIDIA Corp","regularMarketPrice":145.5,"previousClose":140.0,"regularMarketDayHigh":146.0,"regularMarketDayLow":141.0}}]}}`))
	}))
	defer srv.Close()

	origYahoo := yahooChartBaseURL
	yahooChartBaseURL = srv.URL
	defer func() { yahooChartBaseURL = origYahoo }()

	d := &Deps{KV: newMemKV(), HTTPClient: srv.Client()}

	// Add
	res, err := handleWatch(t.Context(), d, dsl.Invocation{QQ: "u1"}, "add NVDA $NVDA")
	if err != nil || !strings.Contains(model.ResponseText(res), "$NVDA") {
		t.Fatalf("watch add = (%q, %v)", model.ResponseText(res), err)
	}

	// List
	res, err = handleWatch(t.Context(), d, dsl.Invocation{QQ: "u1"}, "list")
	if err != nil || !strings.Contains(model.ResponseText(res), "当前自选 (1): $NVDA") {
		t.Fatalf("watch list = (%q, %v)", model.ResponseText(res), err)
	}

	// Query quotes directly with empty arg
	res, err = handleWatch(t.Context(), d, dsl.Invocation{QQ: "u1"}, "")
	if err != nil || !strings.Contains(model.ResponseText(res), "145.50 USD") {
		t.Fatalf("watch quotes = (%q, %v)", model.ResponseText(res), err)
	}

	// Remove
	res, err = handleWatch(t.Context(), d, dsl.Invocation{QQ: "u1"}, "rm nvda")
	if err != nil || !strings.Contains(model.ResponseText(res), "已清空自选列表") {
		t.Fatalf("watch rm = (%q, %v)", model.ResponseText(res), err)
	}
}

func TestVoteLifecycle(t *testing.T) {
	fixed := time.Date(2026, 6, 1, 20, 0, 0, 0, shanghaiLoc)
	d := &Deps{
		KV:    newMemKV(),
		Clock: func() time.Time { return fixed },
	}

	// Create
	res, err := handleVote(t.Context(), d, dsl.Invocation{QQ: "u1", Group: "g1"}, "今晚吃啥 | 火锅 | 烧烤")
	if err != nil || !strings.Contains(model.ResponseText(res), "今晚吃啥") {
		t.Fatalf("vote create = (%q, %v)", model.ResponseText(res), err)
	}

	// Cast + overwrite vote from u1, second vote from u2
	if _, err := handleVote(t.Context(), d, dsl.Invocation{QQ: "u1", Group: "g1"}, "1"); err != nil {
		t.Fatal(err)
	}
	if _, err := handleVote(t.Context(), d, dsl.Invocation{QQ: "u1", Group: "g1"}, "2"); err != nil {
		t.Fatal(err)
	}
	res, err = handleVote(t.Context(), d, dsl.Invocation{QQ: "u2", Group: "g1"}, "2")
	if err != nil {
		t.Fatal(err)
	}
	txt := model.ResponseText(res)
	if !strings.Contains(txt, "共 2 票") || !strings.Contains(txt, "2. 烧烤\n   [██████████] 2票 (100%)") {
		t.Fatalf("unexpected vote tally:\n%s", txt)
	}

	// Close
	closed, err := handleVote(t.Context(), d, dsl.Invocation{QQ: "u1", Group: "g1"}, "close")
	if err != nil || !strings.Contains(model.ResponseText(closed), "投票已结束") {
		t.Fatalf("vote close = (%q, %v)", model.ResponseText(closed), err)
	}
}

func TestQuoteBoard(t *testing.T) {
	fixed := time.Date(2026, 6, 1, 20, 0, 0, 0, shanghaiLoc)
	d := &Deps{
		KV:    newMemKV(),
		Clock: func() time.Time { return fixed },
	}

	if _, err := handleQuote(t.Context(), d, dsl.Invocation{QQ: "u1", Group: "g1", Ref: "代码能跑就行"}, "add"); err != nil {
		t.Fatal(err)
	}
	if _, err := handleQuote(t.Context(), d, dsl.Invocation{QQ: "u2", Group: "g1"}, "add 需求又改了"); err != nil {
		t.Fatal(err)
	}

	searchRes, err := handleQuote(t.Context(), d, dsl.Invocation{Group: "g1"}, "代码")
	if err != nil || !strings.Contains(model.ResponseText(searchRes), "代码能跑就行") {
		t.Fatalf("quote search = (%q, %v)", model.ResponseText(searchRes), err)
	}

	listRes, err := handleQuote(t.Context(), d, dsl.Invocation{Group: "g1"}, "list")
	if err != nil || !strings.Contains(model.ResponseText(listRes), "需求又改了") {
		t.Fatalf("quote list = (%q, %v)", model.ResponseText(listRes), err)
	}

	randRes, err := handleQuote(t.Context(), d, dsl.Invocation{Group: "g1"}, "")
	if err != nil || !strings.Contains(model.ResponseText(randRes), "💬") {
		t.Fatalf("quote random = (%q, %v)", model.ResponseText(randRes), err)
	}
}
