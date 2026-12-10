package command

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/url"
	"strings"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
)

var (
	bilibiliViewURL  = "https://api.bilibili.com/x/web-interface/view"
	epicFreeGamesURL = "https://store-site-backend-static.ak.epicgames.com/freeGamesPromotions?locale=zh-CN&country=US&allowCountries=US"
	bangumiSearchURL = "https://api.bgm.tv/v0/search/subjects?limit=4"
	wikiAPIBaseFmt   = "https://%s.wikipedia.org/api/rest_v1/page/summary"
)

func fetchBilibiliVideo(ctx context.Context, d *Deps, bvid string) (bilibiliVideo, error) {
	u := bilibiliViewURL + "?bvid=" + url.QueryEscape(bvid)
	payload, err := fetchJSON[struct {
		Code    int           `json:"code"`
		Message string        `json:"message"`
		Data    bilibiliVideo `json:"data"`
	}](ctx, d.http(), http.MethodGet, u, nil, map[string]string{
		"User-Agent": marketBrowserUA,
		"Referer":    "https://www.bilibili.com/",
		"Accept":     "application/json",
	}, maxShortRespBytes)
	if err != nil {
		return bilibiliVideo{}, err
	}
	if payload.Code != 0 || payload.Data.BVID == "" {
		msg := strings.TrimSpace(payload.Message)
		if msg == "" {
			msg = i18n.Pick(ctx, "未找到该 B站视频：", "Bilibili video not found: ") + bvid
		}
		return bilibiliVideo{}, model.ErrMissing(msg)
	}
	return payload.Data, nil
}

func handleEpicFree(ctx context.Context, d *Deps, _ dsl.Invocation) (model.Response, error) {
	loc := i18n.FromContext(ctx)
	epicURL := epicFreeGamesURL
	if loc == i18n.En {
		epicURL = strings.Replace(epicURL, "locale=zh-CN", "locale=en-US", 1)
	}
	raw, err := fetchBytes(ctx, d.http(), epicURL, map[string]string{
		"Accept":     "application/json",
		"User-Agent": marketBrowserUA,
	})
	if err != nil {
		return nil, err
	}
	current, upcoming, err := decodeEpicFreeGames(raw, d.now())
	if err != nil {
		return nil, err
	}
	return textResp(formatEpicFreeGamesLocale(loc, current, upcoming)), nil
}

func handleBangumi(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	keyword, err := mustNonEmptyArgCtx(ctx, rest, inv.Ref,
		"/x bgm <作品关键词>", "/x bgm 葬送的芙莉莲",
		"/x bgm <title keyword>", "/x bgm Frieren",
	)
	if err != nil {
		return nil, err
	}
	body, err := json.Marshal(map[string]string{"keyword": keyword})
	if err != nil {
		return nil, err
	}
	res, err := fetchJSON[struct {
		Data []bgmSubject `json:"data"`
	}](ctx, d.http(), http.MethodPost, bangumiSearchURL, body, map[string]string{
		"Content-Type": "application/json",
		"Accept":       "application/json",
		"User-Agent":   "rachibot/1.0 (https://github.com/xqm32/rachibot)",
	}, maxShortRespBytes)
	if err != nil {
		return nil, err
	}
	if len(res.Data) == 0 {
		return nil, model.ErrMissing(i18n.Pick(ctx, "未找到 Bangumi 词条：", "Bangumi entry not found: ") + keyword)
	}
	return textResp(formatBangumiResultsLocale(i18n.FromContext(ctx), res.Data)), nil
}

func fetchWikiSummary(ctx context.Context, d *Deps, query string, tags *dsl.TagSet) (wikiSummary, error) {
	lang := detectWikiLang(query, tags)
	if !tags.Has("zh") && !tags.Has("en") && i18n.FromContext(ctx) == i18n.En && !strings.ContainsFunc(query, isHanRune) {
		lang = "en"
	}
	slug := strings.ReplaceAll(strings.TrimSpace(query), " ", "_")
	base := fmt.Sprintf(wikiAPIBaseFmt, lang)
	u := strings.TrimRight(base, "/") + "/" + url.PathEscape(slug)
	summary, err := fetchJSON[wikiSummary](ctx, d.http(), http.MethodGet, u, nil, map[string]string{
		"Accept":          "application/json",
		"Accept-Language": "zh-CN,zh;q=0.9,en;q=0.8",
		"User-Agent":      "rachibot/1.0 (https://github.com/xqm32/rachibot)",
	}, maxShortRespBytes)
	if err != nil {
		return wikiSummary{}, err
	}
	if summary.Title == "" && summary.Extract == "" {
		return wikiSummary{}, model.ErrMissing(i18n.Pick(ctx, "未找到维基百科词条：", "Wikipedia article not found: ") + query)
	}
	summary.Lang = lang
	return summary, nil
}
