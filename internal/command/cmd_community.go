package command

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/url"
	"strings"

	"github.com/xqm32/rachibot/internal/dsl"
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
			msg = "未找到该 B站视频：" + bvid
		}
		return bilibiliVideo{}, model.ErrMissing(msg)
	}
	return payload.Data, nil
}

func handleBilibili(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	bvid, _, ok := resolveBVIDFromArgs(rest, inv.Ref)
	if !ok {
		return nil, usageError("/xbv <BV号或视频链接>", "/xbv BV1xx411c7mD")
	}
	v, err := fetchBilibiliVideo(ctx, d, bvid)
	if err != nil {
		return nil, err
	}
	return textResp(formatBilibiliCard(v)), nil
}

func handleEpicFree(ctx context.Context, d *Deps, _ dsl.Invocation) (model.Response, error) {
	raw, err := fetchBytes(ctx, d.http(), http.MethodGet, epicFreeGamesURL, nil, map[string]string{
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
	return textResp(formatEpicFreeGames(current, upcoming)), nil
}

func handleBangumi(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	keyword, err := mustNonEmptyArg(rest, inv.Ref, "/xbgm <作品关键词>", "/xbgm 葬送的芙莉莲")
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
		return nil, model.ErrMissing("未找到 Bangumi 词条：" + keyword)
	}
	return textResp(formatBangumiResults(res.Data)), nil
}

func fetchWikiSummary(ctx context.Context, d *Deps, query string, tags *dsl.TagSet) (wikiSummary, error) {
	lang := detectWikiLang(query, tags)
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
		return wikiSummary{}, model.ErrMissing("未找到维基百科词条：" + query)
	}
	summary.Lang = lang
	return summary, nil
}

func handleWiki(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	query, err := mustNonEmptyArg(rest, inv.Ref, "/xwiki <词条>（可选 #zh / #en）", "/xwiki Go (programming language)")
	if err != nil {
		return nil, err
	}
	summary, err := fetchWikiSummary(ctx, d, query, inv.Tags)
	if err != nil {
		return nil, err
	}
	return textResp(formatWikiCard(summary)), nil
}
