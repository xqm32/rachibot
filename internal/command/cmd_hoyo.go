package command

import (
	"context"
	"fmt"
	"net/http"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"golang.org/x/sync/errgroup"
)

type mhyGameSpec struct {
	ID     hoyoGameID
	Name   string
	NameEn string
	Emoji  string
	URL    string
}

var mhyGameSpecs = []mhyGameSpec{
	{
		ID:     hoyoGenshin,
		Name:   "原神",
		NameEn: "Genshin Impact",
		Emoji:  "✨",
		URL:    "https://hk4e-ann-api.mihoyo.com/common/hk4e_cn/announcement/api/getAnnList?game=hk4e&game_biz=hk4e_cn&lang=zh-cn&bundle_id=hk4e_cn&platform=pc&region=cn_gf01&level=55&uid=100000000",
	},
	{
		ID:     hoyoHSR,
		Name:   "崩坏：星穹铁道",
		NameEn: "Honkai: Star Rail",
		Emoji:  "🚂",
		URL:    "https://hkrpg-ann-api.mihoyo.com/common/hkrpg_cn/announcement/api/getAnnList?game=hkrpg&game_biz=hkrpg_cn&lang=zh-cn&bundle_id=hkrpg_cn&platform=pc&region=prod_gf_cn&level=60&uid=100000000",
	},
	{
		ID:     hoyoZZZ,
		Name:   "绝区零",
		NameEn: "Zenless Zone Zero",
		Emoji:  "📺",
		URL:    "https://announcement-static.mihoyo.com/common/nap_cn/announcement/api/getAnnList?game=nap&game_biz=nap_cn&lang=zh-cn&bundle_id=nap_cn&channel_id=1&platform=pc&region=prod_gf_cn&level=50&uid=10000000",
	},
	{
		ID:     hoyoHYG,
		Name:   "星布谷地",
		NameEn: "Petit Planet",
		Emoji:  "🪐",
		URL:    "https://hyg-ann-api.mihoyo.com/common/hyg_cn/announcement/api/getAnnList?game=hyg&game_biz=hyg_cn&lang=zh-cn&bundle_id=hyg_cn&channel_id=1&platform=pc&region=prod_gf_cn&level=60&uid=100000000",
	},
	{
		ID:     hoyoBH3,
		Name:   "崩坏3",
		NameEn: "Honkai Impact 3rd",
		Emoji:  "☄️",
		URL:    "https://ann-api.mihoyo.com/common/bh3_cn/announcement/api/getAnnList?game=bh3&game_biz=bh3_cn&lang=zh-cn&bundle_id=bh3_cn&platform=pc&region=android01&level=80&uid=100000000",
	},
}

func handleHoyoCalendar(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	loc := i18n.FromContext(ctx)
	q, err := parseHoyoQueryLocale(loc, rest, inv)
	if err != nil {
		return nil, err
	}

	specMap := make(map[hoyoGameID]mhyGameSpec, len(mhyGameSpecs))
	for _, sp := range mhyGameSpecs {
		specMap[sp.ID] = sp
	}

	now := d.now()
	headers := map[string]string{
		"User-Agent": marketBrowserUA,
		"Accept":     "application/json",
	}

	results := make([][]hoyoEvent, len(q.Games))
	errs := make([]error, len(q.Games))

	g, gCtx := errgroup.WithContext(ctx)
	g.SetLimit(5)
	for i, gid := range q.Games {
		idx, gameID, targetURL := i, gid, specMap[gid].URL
		g.Go(func() error {
			results[idx], errs[idx] = fetchHoyoGameEvents(gCtx, d, gameID, targetURL, headers, q, now)
			return nil
		})
	}
	_ = g.Wait()

	byGame := make(map[hoyoGameID][]hoyoEvent, len(q.Games))
	var failed []hoyoGameID
	var errMsgs []string
	for i, gid := range q.Games {
		if errs[i] != nil {
			failed = append(failed, gid)
			errMsgs = append(errMsgs, fmt.Sprintf("%s: %v", gid, errs[i]))
			continue
		}
		byGame[gid] = results[i]
	}

	if len(failed) == len(q.Games) {
		return nil, model.WrapDomainError(
			model.ErrUnavailable,
			i18n.ByLocale(loc, "米哈游日历暂时不可用，请稍后再试", "HoYoverse calendar is temporarily unavailable; please retry later"),
			fmt.Errorf("%s", strings.Join(errMsgs, "; ")),
		)
	}
	if inv.Tags.Has("raw") {
		return jsonResp(byGame), nil
	}
	return textResp(formatHoyoCalendarLocale(loc, byGame, q, now, failed)), nil
}

func fetchHoyoGameEvents(ctx context.Context, d *Deps, gameID hoyoGameID, targetURL string, headers map[string]string, q hoyoQuery, now time.Time) ([]hoyoEvent, error) {
	annResp, err := fetchJSON[hoyoAnnResponse](ctx, d.http(), http.MethodGet, targetURL, nil, headers, maxShortRespBytes)
	if err != nil {
		return nil, err
	}
	if annResp.Retcode != 0 {
		return nil, fmt.Errorf("retcode %d: %s", annResp.Retcode, annResp.Message)
	}
	return filterHoyoEvents(extractHoyoEvents(gameID, annResp, now, q.IncludeAll), q, now), nil
}
