package command

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"reflect"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
)

func TestParseHoyoQuery(t *testing.T) {
	q, err := parseHoyoQuery("", dsl.Invocation{Tags: dsl.NewTagSet()})
	if err != nil {
		t.Fatalf("parseHoyoQuery empty err: %v", err)
	}
	if !reflect.DeepEqual(q.Games, []hoyoGameID{hoyoGenshin, hoyoHSR, hoyoZZZ, hoyoHYG, hoyoBH3}) {
		t.Fatalf("default games = %v", q.Games)
	}

	tags := dsl.NewTagSet()
	tags.AddBare("all")
	q, err = parseHoyoQuery("原神 星铁 星布谷地 xbgd bp 14d", dsl.Invocation{
		Tags: tags,
	})
	if err != nil {
		t.Fatalf("parseHoyoQuery err: %v", err)
	}
	if !reflect.DeepEqual(q.Games, []hoyoGameID{hoyoGenshin, hoyoHSR, hoyoHYG}) {
		t.Fatalf("games = %v", q.Games)
	}
	if q.Category != hoyoCatBP || q.MaxDays != 14 || !q.IncludeAll {
		t.Fatalf("unexpected query: %+v", q)
	}

	if _, err := parseHoyoQuery("unknown", dsl.Invocation{Tags: dsl.NewTagSet()}); err == nil {
		t.Fatal("expected error for unknown token")
	}
}

func TestExtractAndFormatHoyoEvents(t *testing.T) {
	now := time.Date(2026, time.December, 10, 12, 0, 0, 0, shanghaiLoc)
	resp := hoyoAnnResponse{
		Retcode: 0,
		Message: "OK",
	}
	resp.Data.List = []hoyoAnnGroup{
		{
			TypeID:    2,
			TypeLabel: "游戏公告",
			List: []hoyoAnnItem{
				{
					AnnID:     1,
					Title:     `<p style="white-space: pre-wrap;">3.4版本「丽都城募」说明 &amp; 预告</p>`,
					StartTime: "2026-12-01 16:00:00",
					EndTime:   "2026-12-12 04:00:00",
					TagLabel:  "活动公告",
				},
				{
					AnnID:     2,
					Title:     "防沉迷系统公告",
					StartTime: "2024-07-03 00:00:00",
					EndTime:   "2035-07-03 00:00:00",
					TagLabel:  "常规公告",
				},
				{
					AnnID:     3,
					Title:     "已过期活动",
					StartTime: "2026-11-01 00:00:00",
					EndTime:   "2026-12-09 00:00:00",
					TagLabel:  "活动",
				},
				{
					AnnID:     4,
					Title:     "已知问题及游戏优化说明",
					StartTime: "2026-12-02 06:00:00",
					EndTime:   "2027-01-13 06:00:00",
					TagLabel:  "重要公告",
				},
			},
		},
	}
	resp.Data.PicList = []hoyoPicAnnGroup{
		{
			TypeID: 1,
			TypeList: []hoyoAnnGroup{
				{
					List: []hoyoAnnItem{
						{
							AnnID:     1, // duplicate ann_id should be ignored
							Title:     "duplicate bp",
							StartTime: "2026-12-01 16:00:00",
							EndTime:   "2026-12-12 04:00:00",
						},
						{
							AnnID:     5,
							Title:     "3.4版本限时频段",
							StartTime: "2026-12-11 12:00:00",
							EndTime:   "2027-01-01 15:00:00",
						},
					},
				},
			},
		},
	}

	filtered := extractHoyoEvents(hoyoZZZ, resp, now, false)
	if len(filtered) != 2 {
		t.Fatalf("filtered events = %+v, want 2 items", filtered)
	}
	// AnnID 5 starts Dec 11 12:00 (24h from now), AnnID 1 ends Dec 12 04:00 (40h from now) -> AnnID 5 first
	if filtered[0].AnnID != 5 || filtered[0].Category != hoyoCatBanner {
		t.Fatalf("first event = %+v, want AnnID=5 banner", filtered[0])
	}
	if filtered[1].AnnID != 1 || filtered[1].Category != hoyoCatBP || filtered[1].Title != "3.4版本「丽都城募」说明 & 预告" {
		t.Fatalf("second event = %+v, want cleaned AnnID=1 bp", filtered[1])
	}

	all := extractHoyoEvents(hoyoZZZ, resp, now, true)
	if len(all) != 4 {
		t.Fatalf("includeAll len = %d, want 4", len(all))
	}

	bpOnly := filterHoyoEvents(filtered, hoyoQuery{Games: []hoyoGameID{hoyoZZZ}, Category: hoyoCatBP}, now)
	if len(bpOnly) != 1 || bpOnly[0].AnnID != 1 {
		t.Fatalf("bpOnly = %+v", bpOnly)
	}

	// Ensure BP/version events survive overview truncation (cap=6) even if later in timeline
	many := make([]hoyoEvent, 0, 8)
	for i := range 7 {
		many = append(many, hoyoEvent{
			Game:     hoyoGenshin,
			AnnID:    100 + i,
			Title:    "普通活动",
			Category: hoyoCatEvent,
			EndTime:  now.Add(time.Duration(i+1) * 24 * time.Hour),
		})
	}
	many = append(many, hoyoEvent{
		Game:     hoyoGenshin,
		AnnID:    200,
		Title:    "「灵圣纪行」活动说明",
		Category: hoyoCatBP,
		EndTime:  now.Add(15 * 24 * time.Hour),
	})
	selected := selectOverviewEvents(many, 6)
	if len(selected) != 6 || !slices.ContainsFunc(selected, func(e hoyoEvent) bool { return e.Category == hoyoCatBP }) {
		t.Fatalf("expected BP event preserved under overview cap: %+v", selected)
	}

	hygResp := hoyoAnnResponse{}
	hygResp.Data.List = []hoyoAnnGroup{
		{
			List: []hoyoAnnItem{
				{AnnID: 456, Title: "《星布谷地》公测常见问题答疑（12月4日更新）", StartTime: "2026-12-01 08:00:00", EndTime: "2027-01-31 00:00:00"},
				{AnnID: 501, Title: "关于近期外挂违规行为的处理公示", StartTime: "2026-12-09 15:00:00", EndTime: "2027-04-30 00:00:00"},
				{AnnID: 487, Title: "「致种星人的一封信」活动说明", StartTime: "2026-12-04 09:00:00", EndTime: "2027-01-03 05:59:59"},
				{AnnID: 499, Title: "旅行季卡「络米足迹」上线说明", StartTime: "2026-12-04 09:00:00", EndTime: "2027-01-13 05:59:59"},
			},
		},
	}
	hygEvents := extractHoyoEvents(hoyoHYG, hygResp, now, false)
	if len(hygEvents) != 2 {
		t.Fatalf("hyg filtered events = %+v, want 2", hygEvents)
	}
	if hygEvents[0].AnnID != 487 || hygEvents[1].Category != hoyoCatBP {
		t.Fatalf("unexpected hyg events: %+v", hygEvents)
	}
}

func TestHandleHoyoCalendarIntegration(t *testing.T) {
	origSpecs := slices.Clone(mhyGameSpecs)
	t.Cleanup(func() { mhyGameSpecs = origSpecs })

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/ys":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"retcode": 0,
				"message": "OK",
				"data": map[string]any{
					"list": []map[string]any{
						{
							"type_id": 1,
							"list": []map[string]any{
								{
									"ann_id":     101,
									"title":      "「灵圣纪行」活动说明",
									"start_time": "2026-11-02 12:00:00",
									"end_time":   "2026-12-14 03:59:59",
									"tag_label":  "活动",
								},
								{
									"ann_id":     102,
									"title":      "「地脉移涌」双倍掉落",
									"start_time": "2026-12-05 12:00:00",
									"end_time":   "2026-12-14 03:59:59",
									"tag_label":  "活动",
								},
							},
						},
					},
				},
			})
		case "/sr":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"retcode": 0,
				"message": "OK",
				"data": map[string]any{
					"list": []map[string]any{
						{
							"type_id": 4,
							"list": []map[string]any{
								{
									"ann_id":     201,
									"title":      "4.7版本「无名勋礼」更新",
									"start_time": "2026-11-07 12:00:00",
									"end_time":   "2026-12-21 03:59:00",
									"tag_label":  "重要",
								},
							},
						},
					},
				},
			})
		case "/zzz":
			w.WriteHeader(http.StatusInternalServerError)
		case "/hyg":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"retcode": 0,
				"message": "OK",
				"data": map[string]any{
					"list": []map[string]any{
						{
							"type_id": 6,
							"list": []map[string]any{
								{
									"ann_id":     301,
									"title":      "「致种星人的一封信」活动说明",
									"start_time": "2026-12-04 09:00:00",
									"end_time":   "2027-01-03 05:59:59",
								},
							},
						},
					},
				},
			})
		case "/bh3":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"retcode": 0,
				"message": "OK",
				"data": map[string]any{
					"list": []map[string]any{
						{
							"type_id": 8000020,
							"list": []map[string]any{
								{
									"ann_id":     401,
									"title":      "V9.2作战凭证开启",
									"start_time": "2026-11-25 18:00:00",
									"end_time":   "2027-01-28 06:00:00",
								},
							},
						},
					},
				},
			})
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	mhyGameSpecs = []mhyGameSpec{
		{ID: hoyoGenshin, Name: "原神", Emoji: "✨", URL: srv.URL + "/ys"},
		{ID: hoyoHSR, Name: "崩坏：星穹铁道", Emoji: "🚂", URL: srv.URL + "/sr"},
		{ID: hoyoZZZ, Name: "绝区零", Emoji: "📺", URL: srv.URL + "/zzz"},
		{ID: hoyoHYG, Name: "星布谷地", Emoji: "🪐", URL: srv.URL + "/hyg"},
		{ID: hoyoBH3, Name: "崩坏3", Emoji: "☄️", URL: srv.URL + "/bh3"},
	}

	fixedNow := time.Date(2026, time.December, 10, 0, 0, 0, 0, shanghaiLoc)
	d := &Deps{
		KV:         newMemKV(),
		HTTPClient: srv.Client(),
		Clock:      func() time.Time { return fixedNow },
	}

	// Overview with one partial failure (/zzz returns 500)
	inv, err := dsl.Parse(model.Request{Msg: "米哈游日历"})
	if err != nil {
		t.Fatal(err)
	}
	resp, handled, err := RunShortCircuit(t.Context(), d, inv)
	if err != nil || !handled {
		t.Fatalf("RunShortCircuit = (%+v, handled=%v, err=%v)", resp, handled, err)
	}
	textRespVal := model.ResponseText(resp)
	for _, want := range []string{"原神", "灵圣纪行", "崩坏：星穹铁道", "无名勋礼", "⚠️ 公告拉取失败", "星布谷地", "致种星人的一封信", "V9.2作战凭证开启"} {
		if !strings.Contains(textRespVal, want) {
			t.Fatalf("overview missing %q in:\n%s", want, textRespVal)
		}
	}

	// BP filter across games
	invBP, err := dsl.Parse(model.Request{Msg: "hoyo bp"})
	if err != nil {
		t.Fatal(err)
	}
	respBP, handled, err := RunShortCircuit(t.Context(), d, invBP)
	if err != nil || !handled {
		t.Fatalf("hoyo bp = (%+v, handled=%v, err=%v)", respBP, handled, err)
	}
	bpText := model.ResponseText(respBP)
	if !strings.Contains(bpText, "灵圣纪行") || strings.Contains(bpText, "地脉移涌") {
		t.Fatalf("unexpected bp filtered output:\n%s", bpText)
	}

	// #raw JSON output
	invRaw, err := dsl.Parse(model.Request{Msg: "#raw hoyo ys"})
	if err != nil {
		t.Fatal(err)
	}
	respRaw, handled, err := RunShortCircuit(t.Context(), d, invRaw)
	if err != nil || !handled {
		t.Fatalf("#raw hoyo ys = (%+v, handled=%v, err=%v)", respRaw, handled, err)
	}
	if _, ok := respRaw.(model.JSONResponse); !ok {
		t.Fatalf("expected model.JSONResponse, got %T", respRaw)
	}
}
