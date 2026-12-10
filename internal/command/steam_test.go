package command

import (
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
)

func TestParseSteamQuery(t *testing.T) {
	if id, term, ok := parseSteamQuery("2358720"); !ok || id != 2358720 || term != "" {
		t.Fatalf("parseSteamQuery(2358720) = (%d, %q, %v)", id, term, ok)
	}
	if id, _, ok := parseSteamQuery("https://store.steampowered.com/app/1245620/ELDEN_RING/"); !ok || id != 1245620 {
		t.Fatalf("parseSteamQuery(url) = (%d, %v)", id, ok)
	}
	if id, term, ok := parseSteamQuery("黑神话 悟空"); !ok || id != 0 || term != "黑神话 悟空" {
		t.Fatalf("parseSteamQuery(name) = (%d, %q, %v)", id, term, ok)
	}
	if _, _, ok := parseSteamQuery("  "); ok {
		t.Fatal("empty steam query should fail")
	}
}

func TestSteamCommandByNameWithMockAPI(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/storesearch":
			_, _ = w.Write([]byte(`{"items":[{"id":2358720,"name":"黑神话：悟空"}]}`))
		case "/appdetails":
			_, _ = w.Write([]byte(`{"2358720":{"success":true,"data":{"name":"黑神话：悟空","is_free":false,"price_overview":{"currency":"CNY","initial_formatted":"¥ 268.00","final_formatted":"¥ 214.40","discount_percent":20}}}}`))
		case "/appreviews/2358720":
			_, _ = w.Write([]byte(`{"success":1,"query_summary":{"review_score_desc":"好评如潮","total_positive":960000,"total_reviews":1000000}}`))
		case "/players":
			_, _ = w.Write([]byte(`{"response":{"player_count":85400,"result":1}}`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	origSearch, origDetail, origRev, origPlayers := steamStoreSearchURL, steamAppDetailsURL, steamAppReviewsURL, steamPlayerCountURL
	steamStoreSearchURL = srv.URL + "/storesearch"
	steamAppDetailsURL = srv.URL + "/appdetails"
	steamAppReviewsURL = srv.URL + "/appreviews"
	steamPlayerCountURL = srv.URL + "/players"
	defer func() {
		steamStoreSearchURL = origSearch
		steamAppDetailsURL = origDetail
		steamAppReviewsURL = origRev
		steamPlayerCountURL = origPlayers
	}()

	d := &Deps{KV: newMemKV(), HTTPClient: srv.Client()}
	inv, _ := dsl.Parse(model.Request{Msg: "steam 黑神话"})
	r, ok, err := RunShortCircuit(t.Context(), d, inv)
	if err != nil || !ok {
		t.Fatalf("RunShortCircuit(steam) = (%v, %v, %v)", r, ok, err)
	}
	text := model.ResponseText(r)
	for _, want := range []string{"黑神话：悟空 (AppID: 2358720)", "¥ 214.40 (-20%, 原价 ¥ 268.00)", "好评如潮 (96.0% · 100.0万 评)", "在线 8.5万"} {
		if !strings.Contains(text, want) {
			t.Fatalf("missing %q in steam card:\n%s", want, text)
		}
	}
}
