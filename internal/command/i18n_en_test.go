package command

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
	"unicode"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
)

func assertNoHan(t *testing.T, label, s string) {
	t.Helper()
	for _, r := range s {
		if unicode.Is(unicode.Han, r) {
			t.Fatalf("%s unexpectedly contains Han rune %q:\n%s", label, r, s)
		}
	}
}

func TestEnglishI18nEndToEndCoverage(t *testing.T) {
	enCtx := i18n.WithLocale(t.Context(), i18n.En)
	fixedNow := time.Date(2026, 6, 1, 12, 0, 0, 0, time.UTC)

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/steam/search":
			_, _ = w.Write([]byte(`{"items":[{"id":730,"name":"Counter-Strike 2"}]}`))
		case "/steam/details":
			_, _ = w.Write([]byte(`{"730":{"success":true,"data":{"steam_appid":730,"name":"Counter-Strike 2","is_free":true}}}`))
		case "/steam/reviews":
			_, _ = w.Write([]byte(`{"success":1,"query_summary":{"review_score_desc":"Very Positive","total_positive":850000,"total_reviews":1000000}}`))
		case "/steam/players":
			_, _ = w.Write([]byte(`{"response":{"result":1,"player_count":1254000}}`))
		case "/epic/free":
			_, _ = w.Write([]byte(`{"data":{"Catalog":{"searchStore":{"elements":[{"title":"Celeste","productSlug":"celeste","promotions":{"promotionalOffers":[{"promotionalOffers":[{"startDate":"2026-05-28T15:00:00Z","endDate":"2026-06-04T15:00:00Z","discountSetting":{"discountPercentage":0}}]}]}}]}}}}`))
		case "/bgm/search":
			_, _ = w.Write([]byte(`{"data":[{"id":428735,"type":2,"name":"Frieren","name_cn":"葬送的芙莉莲","summary":"An elf mage journey.","date":"2023-09-29","eps":28,"rating":{"rank":5,"total":25000,"score":9.1}}]}`))
		case "/gh/repos/golang/go":
			_, _ = w.Write([]byte(`{"full_name":"golang/go","description":"The Go programming language","language":"Go","stargazers_count":128500,"forks_count":18200,"open_issues_count":9000,"license":{"spdx_id":"BSD-3-Clause"},"updated_at":"2026-06-01T10:00:00Z","html_url":"https://github.com/golang/go"}`))
		case "/yahoo/NVDA":
			_, _ = w.Write([]byte(`{"chart":{"result":[{"meta":{"symbol":"NVDA","currency":"USD","shortName":"NVIDIA Corp","regularMarketPrice":145.5,"previousClose":140.0,"regularMarketDayHigh":146.0,"regularMarketDayLow":141.0}}]}}`))
		case "/hn/top":
			_, _ = w.Write([]byte(`[1]`))
		case "/hn/item/1.json":
			_, _ = w.Write([]byte(`{"id":1,"title":"Go 1.27 Released","url":"https://go.dev","score":420,"descendants":99}`))
		case "/ipapi/1.1.1.1":
			_, _ = w.Write([]byte(`{"status":"success","query":"1.1.1.1","country":"Australia","countryCode":"AU","regionName":"Queensland","region":"QLD","city":"South Brisbane","zip":"4101","timezone":"Australia/Brisbane","isp":"Cloudflare","org":"APNIC","as":"AS13335 Cloudflare, Inc.","lat":-27.47,"lon":153.02}`))
		case "/dns/resolve":
			_, _ = w.Write([]byte(`{"Status":0,"Answer":[{"data":"93.184.216.34"}]}`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	origSteamSearch, origSteamDet, origSteamRev, origSteamPly := steamStoreSearchURL, steamAppDetailsURL, steamAppReviewsURL, steamPlayerCountURL
	origEpic, origBGM := epicFreeGamesURL, bangumiSearchURL
	origGH, origYahoo, origHNTop, origHNItem := githubAPIBaseURL, yahooChartBaseURL, hnTopStoriesURL, hnItemURLFmt
	origIPAPI, origDNS := ipAPIBaseURL, dnsGoogleResolveURL
	steamStoreSearchURL = srv.URL + "/steam/search"
	steamAppDetailsURL = srv.URL + "/steam/details"
	steamAppReviewsURL = srv.URL + "/steam/reviews"
	steamPlayerCountURL = srv.URL + "/steam/players"
	epicFreeGamesURL = srv.URL + "/epic/free"
	bangumiSearchURL = srv.URL + "/bgm/search"
	githubAPIBaseURL = srv.URL + "/gh"
	yahooChartBaseURL = srv.URL + "/yahoo"
	hnTopStoriesURL = srv.URL + "/hn/top"
	hnItemURLFmt = srv.URL + "/hn/item/%d.json"
	ipAPIBaseURL = srv.URL + "/ipapi"
	dnsGoogleResolveURL = srv.URL + "/dns/resolve"
	defer func() {
		steamStoreSearchURL, steamAppDetailsURL, steamAppReviewsURL, steamPlayerCountURL = origSteamSearch, origSteamDet, origSteamRev, origSteamPly
		epicFreeGamesURL, bangumiSearchURL = origEpic, origBGM
		githubAPIBaseURL, yahooChartBaseURL, hnTopStoriesURL, hnItemURLFmt = origGH, origYahoo, origHNTop, origHNItem
		ipAPIBaseURL, dnsGoogleResolveURL = origIPAPI, origDNS
	}()

	d := &Deps{
		KV:         newMemKV(),
		HTTPClient: srv.Client(),
		Clock:      func() time.Time { return fixedNow },
	}

	runCmd := func(ctx context.Context, msg string) (string, error) {
		inv, err := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: msg})
		if err != nil {
			return "", err
		}
		if r, handled, err := RunShortCircuit(ctx, d, inv); err != nil || handled {
			return model.ResponseText(r), err
		}
		out, err := RunEnrichers(ctx, d, inv)
		if err != nil {
			return "", err
		}
		if sc, ok := out.(ShortCircuitOutcome); ok {
			return model.ResponseText(sc.Response), nil
		}
		return "", nil
	}

	// 1. Short-circuit & enrich commands producing normal responses in En
	okCases := []struct {
		name       string
		msg        string
		wantSubstr string
	}{
		{"util_time", "time", "Shanghai"},
		{"util_roll", "roll 20", "🎲"},
		{"util_pick", "pick ramen pizza", "🎯"},
		{"util_jrrp", "jrrp", "Daily Luck"},
		{"util_jwt", "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1MSIsImV4cCI6MTc4MDM1ODQwMH0.sig", "alg=HS256"},
		{"geek_cidr", "cidr 192.168.1.0/24", "254 usable"},
		{"geek_cron", "cron @daily", "Next 5 runs"},
		{"geek_b64e", "b64e hello", "aGVsbG8="},
		{"geek_b64d", "b64d aGVsbG8=", "hello"},
		{"geek_hash", "hash abc", "ba7816bf"},
		{"geek_uuid", "uuid v7 2", "-"},
		{"http_cat", "404", "https://http.cat/404.jpg"},
		{"market_nvda", "$NVDA", "NVIDIA Corp"},
		{"steam_card", "steam cs2", "Free to Play"},
		{"epic_free", "free", "Free Now on Epic:"},
		{"bgm_card", "bgm Frieren", "Anime Frieren"},
		{"todo_add", "todo add Ship v2", "Added:"},
		{"todo_list", "todo", "Todo List"},
		{"todo_done", "todo done 1", "#1 Ship v2"},
		{"todo_help", "todo help", "Todo List"},
		{"watch_empty", "watch list", "Watchlist is empty"},
		{"vote_create", "vote Lunch | Ramen | Tacos", "Poll: Lunch"},
		{"vote_cast", "vote 1", "1 votes"},
		{"vote_close", "vote close", "Poll Closed"},
		{"kv_set", "set demo hello", "demo"},
		{"kv_get", "get demo", "hello"},
		{"kv_features", "features", "No custom toggles set"},
		{"kv_lang_status", "lang", "Current language: en"},
		{"kv_lang_switch", "lang en", "Language switched to: en"},
		{"dev_gh", "gh golang/go", "golang/go"},
		{"dev_news_hn", "news hn", "Go 1.27 Released"},
		{"net_ip", "ip 1.1.1.1", "Cloudflare"},
		{"net_resolve", "resolve example.com", "93.184.216.34"},
		{"help_text", "help text", "rachibot Quick Guide"},
	}
	for _, tc := range okCases {
		t.Run(tc.name, func(t *testing.T) {
			out, err := runCmd(enCtx, tc.msg)
			if err != nil {
				t.Fatalf("%s(%q) unexpected error: %v", tc.name, tc.msg, err)
			}
			if !strings.Contains(out, tc.wantSubstr) {
				t.Fatalf("%s(%q) missing %q in:\n%s", tc.name, tc.msg, tc.wantSubstr, out)
			}
			assertNoHan(t, tc.name, out)
		})
	}

	// Bangumi English card formats English title first without Japanese/Han leakage when English title exists.
	invBGM, _ := dsl.Parse(model.Request{Msg: "bgm Frieren"})
	bgmRes, handled, err := RunShortCircuit(enCtx, d, invBGM)
	if err != nil || !handled {
		t.Fatalf("bgm en failed: handled=%v err=%v", handled, err)
	}
	if !strings.Contains(model.ResponseText(bgmRes), "Anime Frieren") {
		t.Fatalf("unexpected bgm en output: %s", model.ResponseText(bgmRes))
	}

	// 2. Error paths in En must contain zero Han runes.
	errCases := []struct {
		name       string
		msg        string
		wantSubstr string
	}{
		{"calc_bad", "calc 1 / 0", "Division by zero"},
		{"market_missing", "$NONE", "status 404"},
		{"steam_usage", "steam", "Usage"},
		{"bgm_usage", "bgm", "Usage"},
		{"hoyo_bad_arg", "hoyo unknown", "Usage"},
		{"quote_empty", "quote", "No quotes saved yet"},
		{"todo_ai_nomodel", "todo ai plan tomorrow", "set /todo"},
		{"ip_usage", "ip", "Usage"},
		{"resolve_usage", "resolve", "Usage"},
		{"jwt_usage", "jwt", "Usage"},
		{"tldr_usage", "tldr", "Usage"},
		{"tls_usage", "tls", "Usage"},
		{"pkg_usage", "pkg", "Usage"},
		{"cidr_usage", "cidr", "Usage"},
		{"cron_usage", "cron", "Usage"},
		{"b64e_usage", "b64e", "Usage"},
		{"b64d_usage", "b64d", "Usage"},
		{"hash_usage", "hash", "Usage"},
		{"uuid_bad", "uuid 99", "Usage"},
		{"logs_no_s3", "logs prod", "not configured"},
		{"lang_invalid", "lang fr", "Usage"},
	}
	for _, tc := range errCases {
		t.Run(tc.name, func(t *testing.T) {
			_, err := runCmd(enCtx, tc.msg)
			if err == nil {
				t.Fatalf("%s(%q) expected error, got nil", tc.name, tc.msg)
			}
			if !strings.Contains(err.Error(), tc.wantSubstr) {
				t.Fatalf("%s(%q) error missing %q: %v", tc.name, tc.msg, tc.wantSubstr, err)
			}
			assertNoHan(t, tc.name+" error", err.Error())
		})
	}
}

func TestHelpDocsPlainTextAndCleanEn(t *testing.T) {
	for _, tc := range []struct {
		name string
		doc  string
	}{
		{"help_zh.md", helpMarkdownZh},
		{"help_en.md", helpMarkdownEn},
	} {
		for _, bad := range []string{"|---", "```", "## ", "**", "`"} {
			if strings.Contains(tc.doc, bad) {
				t.Fatalf("%s contains raw Markdown token %q", tc.name, bad)
			}
		}
		if strings.Contains(strings.ToLower(tc.doc), "telegram") {
			t.Fatalf("%s must not mention telegram", tc.name)
		}
	}
	assertNoHan(t, "help_en.md", helpMarkdownEn)
}
