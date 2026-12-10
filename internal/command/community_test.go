package command

import (
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
)

func TestCommunityCommandsAndEnrichers(t *testing.T) {
	fixedNow := time.Date(2026, 6, 1, 12, 0, 0, 0, time.UTC)

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.URL.Path == "/bili/view":
			_, _ = w.Write([]byte(`{"code":0,"data":{"bvid":"BV1xx411c7mD","title":"Go 调度器源码剖析","tname":"计算机技术","desc":"深入 GMP 模型","duration":615,"owner":{"name":"GopherUP"},"stat":{"view":125000,"danmaku":850,"like":9200,"coin":4300,"favorite":6100}}}`))
		case r.URL.Path == "/epic/free":
			_, _ = w.Write([]byte(`{"data":{"Catalog":{"searchStore":{"elements":[{"title":"Celeste","productSlug":"celeste","catalogNs":{"mappings":[{"pageSlug":"celeste","pageType":"productHome"}]},"promotions":{"promotionalOffers":[{"promotionalOffers":[{"startDate":"2026-05-28T15:00:00Z","endDate":"2026-06-04T15:00:00Z","discountSetting":{"discountPercentage":0}}]}]}},{"title":"Hades","urlSlug":"hades","promotions":{"upcomingPromotionalOffers":[{"promotionalOffers":[{"startDate":"2026-06-04T15:00:00Z","endDate":"2026-06-11T15:00:00Z","discountSetting":{"discountPercentage":0}}]}]}}]}}}}`))
		case r.URL.Path == "/bgm/search":
			_, _ = w.Write([]byte(`{"data":[{"id":428735,"type":2,"name":"葬送のフリーレン","name_cn":"葬送的芙莉莲","summary":"魔法使的漫长旅途。","date":"2023-09-29","eps":28,"rating":{"rank":5,"total":25000,"score":9.1}}]}`))
		case strings.HasPrefix(r.URL.Path, "/wiki/zh/"):
			_, _ = w.Write([]byte(`{"title":"Go语言","description":"Google开发的编程语言","extract":"Go（又称Golang）是Google开发的一种静态强类型、编译型、并发型编程语言。","content_urls":{"desktop":{"page":"https://zh.wikipedia.org/wiki/Go"}}}`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	origBili, origEpic, origBGM, origWiki := bilibiliViewURL, epicFreeGamesURL, bangumiSearchURL, wikiAPIBaseFmt
	bilibiliViewURL = srv.URL + "/bili/view"
	epicFreeGamesURL = srv.URL + "/epic/free"
	bangumiSearchURL = srv.URL + "/bgm/search"
	wikiAPIBaseFmt = srv.URL + "/wiki/%s"
	defer func() {
		bilibiliViewURL, epicFreeGamesURL, bangumiSearchURL, wikiAPIBaseFmt = origBili, origEpic, origBGM, origWiki
	}()

	d := &Deps{
		KV:         newMemKV(),
		HTTPClient: srv.Client(),
		Clock:      func() time.Time { return fixedNow },
	}

	bvCardInv, _ := dsl.Parse(model.Request{Msg: "bv https://www.bilibili.com/video/BV1xx411c7mD/?spm=1"})
	bvCardOutcome, err := RunEnrichers(t.Context(), d, bvCardInv)
	if err != nil {
		t.Fatal(err)
	}
	bvOut := bvCardOutcome.(ShortCircuitOutcome).Response
	if !strings.Contains(model.ResponseText(bvOut), "Go 调度器源码剖析") || !strings.Contains(model.ResponseText(bvOut), "12.5万") {
		t.Fatalf("unexpected bv card: %s", model.ResponseText(bvOut))
	}

	epicOut, err := handleEpicFree(t.Context(), d, dsl.Invocation{})
	if err != nil {
		t.Fatal(err)
	}
	epicText := model.ResponseText(epicOut)
	if !strings.Contains(epicText, "Celeste") || !strings.Contains(epicText, "Hades") {
		t.Fatalf("unexpected epic card: %s", epicText)
	}

	bgmOut, err := handleBangumi(t.Context(), d, dsl.Invocation{}, "芙莉莲")
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(model.ResponseText(bgmOut), "葬送的芙莉莲") || !strings.Contains(model.ResponseText(bgmOut), "9.1") {
		t.Fatalf("unexpected bgm card: %s", model.ResponseText(bgmOut))
	}

	wikiCardInv, _ := dsl.Parse(model.Request{Msg: "#zh wiki Go语言"})
	wikiCardOutcome, err := RunEnrichers(t.Context(), d, wikiCardInv)
	if err != nil {
		t.Fatal(err)
	}
	wikiOut := wikiCardOutcome.(ShortCircuitOutcome).Response
	if !strings.Contains(model.ResponseText(wikiOut), "Go语言") || !strings.Contains(model.ResponseText(wikiOut), "静态强类型") {
		t.Fatalf("unexpected wiki card: %s", model.ResponseText(wikiOut))
	}

	// Stage 2 enrichers with trailing question or /g
	bvInv, err := dsl.Parse(model.Request{Msg: "bv BV1xx411c7mD 总结一下核心观点"})
	if err != nil {
		t.Fatal(err)
	}
	bvOutcome, err := RunEnrichers(t.Context(), d, bvInv)
	if err != nil {
		t.Fatal(err)
	}
	bvER := bvOutcome.(ContinueOutcome).Delta
	if bvER.effectiveMsg("") != "总结一下核心观点" || len(bvER.Parts) != 1 {
		t.Fatalf("unexpected bv enrich result: %#v", bvER)
	}

	wikiInv, err := dsl.Parse(model.Request{Msg: "#zh wiki Go语言 | 用一句话概括"})
	if err != nil {
		t.Fatal(err)
	}
	wikiOutcome, err := RunEnrichers(t.Context(), d, wikiInv)
	if err != nil {
		t.Fatal(err)
	}
	wikiER := wikiOutcome.(ContinueOutcome).Delta
	if len(wikiER.Parts) != 1 || wikiER.effectiveMsg("") != "用一句话概括" || len(wikiER.ConsumedTags) != 3 {
		t.Fatalf("unexpected wiki enrich result: %#v", wikiER)
	}

	// BV URL/token mid-sentence preserves surrounding prompt text and uses CompactCount in En.
	bvMidInv, err := dsl.Parse(model.Request{Msg: "bv 总结一下 https://www.bilibili.com/video/BV1xx411c7mD/?spm=1 核心观点"})
	if err != nil {
		t.Fatal(err)
	}
	bvMidOut, err := RunEnrichers(i18n.WithLocale(t.Context(), i18n.En), d, bvMidInv)
	if err != nil {
		t.Fatal(err)
	}
	bvMidDelta := bvMidOut.(ContinueOutcome).Delta
	if bvMidDelta.effectiveMsg("") != "总结一下 核心观点" {
		t.Fatalf("resolveBVIDFromArgs dropped surrounding prompt: %q", bvMidDelta.effectiveMsg(""))
	}
	if tp, ok := bvMidDelta.Parts[0].(model.TextPart); !ok || !strings.Contains(tp.Text, "views=125.0k") {
		t.Fatalf("expected English CompactCount in bilibili enrich part, got %#v", bvMidDelta.Parts[0])
	}
}
