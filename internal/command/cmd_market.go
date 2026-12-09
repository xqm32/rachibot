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

const marketBrowserUA = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"

var (
	yahooChartBaseURL = "https://query1.finance.yahoo.com/v8/finance/chart"
	eastMoneyQuoteURL = "https://push2.eastmoney.com/api/qt/stock/get"
	fxRatesBaseURL    = "https://open.er-api.com/v6/latest"
)

func isMarketQuery(inv dsl.Invocation) bool {
	_, ok := parseMarketQuery(inv.Msg)
	return ok
}

func isFXQuery(inv dsl.Invocation) bool {
	_, ok := parseFXQuery(inv.Msg)
	return ok
}

func handleMarketQuotes(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	queries, ok := parseMarketQuery(inv.Msg)
	if !ok {
		return nil, model.ErrBadInput("invalid market query")
	}
	quotes, err := fetchMarketQuotes(ctx, d, queries, true)
	if err != nil {
		return nil, err
	}
	blocks := make([]string, len(quotes))
	for i, q := range quotes {
		blocks[i] = formatMarketQuote(q)
	}
	return textResp(strings.Join(blocks, "\n\n")), nil
}

func fetchMarketQuotes(ctx context.Context, d *Deps, queries []quoteQuery, strict bool) ([]marketQuote, error) {
	results := make([]marketQuote, len(queries))
	errs := make([]error, len(queries))

	g, gCtx := errgroup.WithContext(ctx)
	g.SetLimit(4)
	for i, q := range queries {
		g.Go(func() error {
			res, err := fetchSingleQuote(gCtx, d.http(), q)
			results[i] = res
			errs[i] = err
			return nil
		})
	}
	_ = g.Wait()

	var out []marketQuote
	var firstErr error
	for i, err := range errs {
		if err != nil {
			if firstErr == nil {
				firstErr = err
			}
			continue
		}
		out = append(out, results[i])
	}
	if strict && len(out) == 0 && firstErr != nil {
		return nil, firstErr
	}
	return out, nil
}

func fetchSingleQuote(ctx context.Context, client *http.Client, q quoteQuery) (marketQuote, error) {
	res, yahooErr := fetchYahooQuote(ctx, client, q)
	if yahooErr == nil {
		return res, nil
	}
	if q.EastMoneySecID != "" {
		if emRes, emErr := fetchEastMoneyQuote(ctx, client, q); emErr == nil {
			return emRes, nil
		}
	}
	return marketQuote{}, yahooErr
}

func fetchYahooQuote(ctx context.Context, client *http.Client, q quoteQuery) (marketQuote, error) {
	u := fmt.Sprintf("%s/%s?interval=1d&range=1d&includePrePost=true", yahooChartBaseURL, url.PathEscape(q.Symbol))
	payload, err := fetchJSON[struct {
		Chart struct {
			Result []struct {
				Meta struct {
					Symbol             string   `json:"symbol"`
					Currency           string   `json:"currency"`
					ShortName          string   `json:"shortName"`
					LongName           string   `json:"longName"`
					RegularMarketPrice float64  `json:"regularMarketPrice"`
					PreviousClose      float64  `json:"previousClose"`
					ChartPreviousClose float64  `json:"chartPreviousClose"`
					RegularMarketDayHi float64  `json:"regularMarketDayHigh"`
					RegularMarketDayLo float64  `json:"regularMarketDayLow"`
					PreMarketPrice     *float64 `json:"preMarketPrice"`
					PostMarketPrice    *float64 `json:"postMarketPrice"`
				} `json:"meta"`
			} `json:"result"`
			Error *struct {
				Description string `json:"description"`
			} `json:"error"`
		} `json:"chart"`
	}](ctx, client, http.MethodGet, u, nil, map[string]string{
		"User-Agent": marketBrowserUA,
		"Accept":     "application/json",
	}, maxShortRespBytes)
	if err != nil {
		return marketQuote{}, err
	}
	if payload.Chart.Error != nil && payload.Chart.Error.Description != "" {
		return marketQuote{}, model.ErrMissing(payload.Chart.Error.Description)
	}
	if len(payload.Chart.Result) == 0 {
		return marketQuote{}, model.ErrMissing("quote not found: " + q.Symbol)
	}
	m := payload.Chart.Result[0].Meta
	if m.RegularMarketPrice == 0 && m.ChartPreviousClose == 0 {
		return marketQuote{}, model.ErrMissing("quote unavailable: " + q.Symbol)
	}

	prev := m.PreviousClose
	if prev == 0 {
		prev = m.ChartPreviousClose
	}
	var chg, pct float64
	if prev > 0 {
		chg = m.RegularMarketPrice - prev
		pct = chg / prev * 100
	}
	name := q.DisplayName
	if name == "" {
		name = m.ShortName
		if name == "" {
			name = m.LongName
		}
	}
	sym := m.Symbol
	if sym == "" {
		sym = q.Symbol
	}

	return marketQuote{
		Symbol:    sym,
		Name:      name,
		Currency:  m.Currency,
		Price:     m.RegularMarketPrice,
		PrevClose: prev,
		Change:    chg,
		ChangePct: pct,
		High:      m.RegularMarketDayHi,
		Low:       m.RegularMarketDayLo,
		PrePrice:  m.PreMarketPrice,
		PostPrice: m.PostMarketPrice,
	}, nil
}

func fetchEastMoneyQuote(ctx context.Context, client *http.Client, q quoteQuery) (marketQuote, error) {
	u := eastMoneyQuoteURL + "?ut=fa5fd1943c7b386f172d6893dbfba10b&fltt=2&invt=2&fields=f57,f58,f43,f44,f45,f60,f169,f170&secid=" + url.QueryEscape(q.EastMoneySecID)
	payload, err := fetchJSON[struct {
		Data *struct {
			Code      string `json:"f57"`
			Name      string `json:"f58"`
			Price     any    `json:"f43"`
			High      any    `json:"f44"`
			Low       any    `json:"f45"`
			PrevClose any    `json:"f60"`
			Change    any    `json:"f169"`
			ChangePct any    `json:"f170"`
		} `json:"data"`
	}](ctx, client, http.MethodGet, u, nil, map[string]string{
		"User-Agent": marketBrowserUA,
		"Referer":    "https://quote.eastmoney.com/",
	}, maxShortRespBytes)
	if err != nil {
		return marketQuote{}, err
	}
	if payload.Data == nil {
		return marketQuote{}, model.ErrMissing("quote not found: " + q.Symbol)
	}
	price, ok := asFloat64(payload.Data.Price)
	if !ok || price == 0 {
		return marketQuote{}, model.ErrMissing("quote unavailable: " + q.Symbol)
	}
	prev, _ := asFloat64(payload.Data.PrevClose)
	chg, _ := asFloat64(payload.Data.Change)
	pct, _ := asFloat64(payload.Data.ChangePct)
	hi, _ := asFloat64(payload.Data.High)
	lo, _ := asFloat64(payload.Data.Low)

	currency := "CNY"
	if strings.HasPrefix(q.EastMoneySecID, "116.") {
		currency = "HKD"
	}
	name := q.DisplayName
	if name == "" {
		name = payload.Data.Name
	}
	return marketQuote{
		Symbol:    q.Symbol,
		Name:      name,
		Currency:  currency,
		Price:     price,
		PrevClose: prev,
		Change:    chg,
		ChangePct: pct,
		High:      hi,
		Low:       lo,
	}, nil
}

func asFloat64(v any) (float64, bool) {
	switch x := v.(type) {
	case float64:
		return x, true
	case int64:
		return float64(x), true
	case string:
		f, err := strconv.ParseFloat(strings.TrimSpace(x), 64)
		return f, err == nil
	default:
		return 0, false
	}
}

func handleFX(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	q, ok := parseFXQuery(inv.Msg)
	if !ok {
		return nil, model.ErrBadInput("invalid fx query")
	}
	if q.From == q.To {
		return textResp(formatFXResult(q, 1.0, "")), nil
	}
	u := fxRatesBaseURL + "/" + url.PathEscape(q.From)
	payload, err := fetchJSON[struct {
		Result         string             `json:"result"`
		TimeLastUpdate string             `json:"time_last_update_utc"`
		Rates          map[string]float64 `json:"rates"`
	}](ctx, d.http(), http.MethodGet, u, nil, map[string]string{
		"Accept": "application/json",
	}, maxShortRespBytes)
	if err != nil {
		return nil, err
	}
	rate, ok := payload.Rates[q.To]
	if !ok || rate <= 0 {
		return nil, model.ErrMissing("fx rate not found for " + q.To)
	}
	dateTag := ""
	if fields := strings.Fields(payload.TimeLastUpdate); len(fields) >= 4 {
		dateTag = strings.Join(fields[1:4], " ")
	}
	return textResp(formatFXResult(q, rate, dateTag)), nil
}
