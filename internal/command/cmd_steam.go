package command

import (
	"context"
	"fmt"
	"net/http"
	"net/url"
	"strconv"
	"strings"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"golang.org/x/sync/errgroup"
)

var (
	steamStoreSearchURL = "https://store.steampowered.com/api/storesearch/"
	steamAppDetailsURL  = "https://store.steampowered.com/api/appdetails"
	steamAppReviewsURL  = "https://store.steampowered.com/appreviews"
	steamPlayerCountURL = "https://api.steampowered.com/ISteamUserStats/GetNumberOfCurrentPlayers/v1/"
)

func handleSteam(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	rest, ok := matchWord(inv.Msg, "steam")
	if !ok {
		return nil, model.ErrBadInput("invalid steam command")
	}
	if strings.TrimSpace(rest) == "" {
		rest = strings.TrimSpace(inv.Ref)
	}
	appID, term, ok := parseSteamQuery(rest)
	if !ok {
		return nil, model.ErrBadInput("usage: steam <game|appid>")
	}

	headers := map[string]string{
		"User-Agent": marketBrowserUA,
		"Accept":     "application/json",
	}

	if appID == 0 {
		searchURL := fmt.Sprintf("%s?term=%s&l=schinese&cc=CN", steamStoreSearchURL, url.QueryEscape(term))
		searchResp, err := fetchJSON[struct {
			Items []struct {
				ID int `json:"id"`
			} `json:"items"`
		}](ctx, d.http(), http.MethodGet, searchURL, nil, headers, maxShortRespBytes)
		if err != nil {
			return nil, err
		}
		if len(searchResp.Items) == 0 || searchResp.Items[0].ID <= 0 {
			return nil, model.ErrMissing("steam game not found: " + term)
		}
		appID = searchResp.Items[0].ID
	}

	idStr := strconv.Itoa(appID)
	var (
		name, currency, initFmt, finalFmt string
		isFree                            bool
		discountPct                       int
		reviewDesc                        string
		totalPos, totalRev                int
		currentPlayers                    int
	)

	g, gCtx := errgroup.WithContext(ctx)
	g.SetLimit(3)
	g.Go(func() error {
		detailURL := fmt.Sprintf("%s?appids=%s&cc=CN&l=schinese", steamAppDetailsURL, idStr)
		type appDetailEntry struct {
			Success bool `json:"success"`
			Data    struct {
				Name          string `json:"name"`
				IsFree        bool   `json:"is_free"`
				PriceOverview *struct {
					Currency         string `json:"currency"`
					InitialFormatted string `json:"initial_formatted"`
					FinalFormatted   string `json:"final_formatted"`
					DiscountPercent  int    `json:"discount_percent"`
				} `json:"price_overview"`
			} `json:"data"`
		}
		rawMap, err := fetchJSON[map[string]appDetailEntry](gCtx, d.http(), http.MethodGet, detailURL, nil, headers, maxShortRespBytes)
		if err != nil {
			return err
		}
		entry, ok := rawMap[idStr]
		if !ok || !entry.Success || entry.Data.Name == "" {
			return model.ErrMissing("steam app not found: " + idStr)
		}
		name = entry.Data.Name
		isFree = entry.Data.IsFree
		if entry.Data.PriceOverview != nil {
			currency = entry.Data.PriceOverview.Currency
			initFmt = entry.Data.PriceOverview.InitialFormatted
			finalFmt = entry.Data.PriceOverview.FinalFormatted
			discountPct = entry.Data.PriceOverview.DiscountPercent
		}
		return nil
	})
	g.Go(func() error {
		revURL := fmt.Sprintf("%s/%s?json=1&language=all&purchase_type=all&num_per_page=0", steamAppReviewsURL, idStr)
		rev, err := fetchJSON[struct {
			Success      int `json:"success"`
			QuerySummary struct {
				ReviewScoreDesc string `json:"review_score_desc"`
				TotalPositive   int    `json:"total_positive"`
				TotalReviews    int    `json:"total_reviews"`
			} `json:"query_summary"`
		}](gCtx, d.http(), http.MethodGet, revURL, nil, headers, maxShortRespBytes)
		if err == nil && rev.Success == 1 {
			reviewDesc = rev.QuerySummary.ReviewScoreDesc
			totalPos = rev.QuerySummary.TotalPositive
			totalRev = rev.QuerySummary.TotalReviews
		}
		return nil
	})
	g.Go(func() error {
		playersURL := fmt.Sprintf("%s?appid=%s", steamPlayerCountURL, idStr)
		out, err := fetchJSON[struct {
			Response struct {
				PlayerCount int `json:"player_count"`
				Result      int `json:"result"`
			} `json:"response"`
		}](gCtx, d.http(), http.MethodGet, playersURL, nil, headers, maxShortRespBytes)
		if err == nil && out.Response.Result == 1 {
			currentPlayers = out.Response.PlayerCount
		}
		return nil
	})

	if err := g.Wait(); err != nil {
		return nil, err
	}
	return textResp(formatSteamCard(steamGameCard{
		AppID:            appID,
		Name:             name,
		IsFree:           isFree,
		Currency:         currency,
		InitialFormatted: initFmt,
		FinalFormatted:   finalFmt,
		DiscountPct:      discountPct,
		ReviewDesc:       reviewDesc,
		TotalPositive:    totalPos,
		TotalReviews:     totalRev,
		CurrentPlayers:   currentPlayers,
	})), nil
}
