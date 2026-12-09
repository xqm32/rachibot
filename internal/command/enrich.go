package command

import (
	"context"
	_ "embed"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
	"golang.org/x/sync/errgroup"
)

const (
	maxEnrichRespBytes = 4 << 20 // 4 MiB
	maxRawLinkBytes    = 2 << 20 // 2 MiB
)

//go:embed help.md
var helpMarkdown string

// EnrichResult captures immutable prompt enrichments and deltas produced by Stage 2
// without mutating the parsed dsl.Invocation in place.
type EnrichResult struct {
	Parts         []model.Part
	ExtraTags     []string
	ConsumedTags  []string
	RouteOverride string
	MsgOverride   *string
	ShortResp     model.Response
}

// RunEnrichers executes Stage 2 prompt enrichers (help, lol, hacker news, github trending, xkcd, ask, #links).
// If res.ShortResp is non-nil, a tag like #gaming, #last, #image, or #raw short-circuited the request.
func RunEnrichers(ctx context.Context, d *Deps, inv dsl.Invocation) (res EnrichResult, err error) {
	ctx, span := commandTracer.Start(ctx, "command.enrichers")
	defer func() {
		span.SetAttributes(
			attribute.Int("rachibot.enriched_parts", len(res.Parts)),
			attribute.Bool("rachibot.short_circuited", res.ShortResp != nil),
		)
		telemetry.EndSpan(span, err)
	}()
	if !inv.Escaped {
		msg := inv.Msg
		switch {
		case hasPrefixWord(msg, "help"):
			span.SetAttributes(attribute.String("rachibot.enricher", "help"))
			rest, _ := matchWord(msg, "help")
			res.MsgOverride = &rest
			res.ExtraTags = append(res.ExtraTags, "help")
			if inv.Name == "" {
				res.RouteOverride = "help"
			}
			res.Parts = append(res.Parts, model.TextPart{Text: helpMarkdown})

		case hasPrefixWord(msg, "lol"):
			span.SetAttributes(attribute.String("rachibot.enricher", "lol"))
			p, sr, err := enrichLOL(ctx, d, inv)
			if err != nil {
				return EnrichResult{}, err
			}
			if sr != nil {
				res.ShortResp = sr
				return res, nil
			}
			empty := ""
			res.MsgOverride = &empty
			res.ExtraTags = append(res.ExtraTags, "lol")
			res.Parts = append(res.Parts, p...)

		case hasPrefixWord(msg, "hacker news"):
			span.SetAttributes(attribute.String("rachibot.enricher", "hacker_news"))
			rest, _ := matchWord(msg, "hacker news")
			res.MsgOverride = &rest
			res.ExtraTags = append(res.ExtraTags, "hacker-news")
			text, err := fetchText(ctx, d.http(), "https://news.ycombinator.com", nil)
			if err != nil {
				return EnrichResult{}, err
			}
			res.Parts = append(res.Parts, model.TextPart{Text: text})

		case msg == "github trending":
			span.SetAttributes(attribute.String("rachibot.enricher", "github_trending"))
			empty := ""
			res.MsgOverride = &empty
			res.ExtraTags = append(res.ExtraTags, "github-trending")
			text, err := fetchText(ctx, d.http(), "https://github.com/trending", nil)
			if err != nil {
				return EnrichResult{}, err
			}
			res.Parts = append(res.Parts, model.TextPart{Text: text})

		case hasPrefixWord(msg, "xkcd"):
			span.SetAttributes(attribute.String("rachibot.enricher", "xkcd"))
			p, tail, sr, err := enrichXKCD(ctx, d, inv)
			if err != nil {
				return EnrichResult{}, err
			}
			if sr != nil {
				res.ShortResp = sr
				return res, nil
			}
			res.MsgOverride = &tail
			res.ExtraTags = append(res.ExtraTags, "xkcd")
			res.ConsumedTags = append(res.ConsumedTags, "random")
			res.Parts = append(res.Parts, p...)

		case msg == "ask" && inv.Ref != "":
			span.SetAttributes(attribute.String("rachibot.enricher", "ask"))
			empty := ""
			res.MsgOverride = &empty
			res.ExtraTags = append(res.ExtraTags, "ask")
			text, ok, err := d.KV.Get(ctx, store.Key("$smart-questions"))
			if err != nil {
				return EnrichResult{}, err
			}
			if !ok {
				text, err = fetchText(ctx, d.http(), "http://www.catb.org/~esr/faqs/smart-questions.html", nil)
				if err != nil {
					return EnrichResult{}, err
				}
				if err := d.KV.SetEX(ctx, store.Key("$smart-questions"), text, 24*time.Hour); err != nil {
					return EnrichResult{}, err
				}
			}
			res.Parts = append(res.Parts, model.TextPart{Text: text})
		}
	}

	if inv.Tags.Has("links") {
		span.SetAttributes(attribute.String("rachibot.enricher", "links"))
		res.ConsumedTags = append(res.ConsumedTags, "cheerio")
		msgForLinks := inv.Msg
		if res.MsgOverride != nil {
			msgForLinks = *res.MsgOverride
		}
		links := dsl.ExtractURLs(inv.Ref, msgForLinks)
		if len(links) > 0 {
			if inv.Tags.Has("raw") {
				res.ShortResp = textResp(strings.Join(links, "\n"))
				return res, nil
			}
			linkParts, err := fetchLinks(ctx, d, inv, links)
			if err != nil {
				return EnrichResult{}, err
			}
			res.Parts = append(res.Parts, linkParts...)
		}
	}

	return res, nil
}

func hasPrefixWord(msg, prefix string) bool {
	_, ok := matchWord(msg, prefix)
	return ok
}

func enrichLOL(ctx context.Context, d *Deps, inv dsl.Invocation) ([]model.Part, model.Response, error) {
	rest, ok := matchWord(inv.Msg, "lol")
	if !ok {
		return nil, nil, model.ErrBadInput("invalid lol command")
	}
	fields := strings.Fields(rest)
	var filter, start, end string
	if len(fields) > 0 {
		filter = strings.ToLower(fields[0])
	}
	if len(fields) > 1 {
		start = fields[1]
	}
	if len(fields) > 2 {
		end = fields[2]
	}

	now := d.now().In(shanghaiLoc)
	stime := now
	if start != "" {
		t, err := time.ParseInLocation("2006-01-02", start, shanghaiLoc)
		if err != nil {
			return nil, nil, model.ErrBadInput("invalid start date")
		}
		stime = t
	}
	etime := stime
	if end != "" {
		t, err := time.ParseInLocation("2006-01-02", end, shanghaiLoc)
		if err != nil {
			return nil, nil, model.ErrBadInput("invalid end date")
		}
		etime = t
	}

	rawBrief, err := fetchText(ctx, d.http(), "https://lpl.qq.com/web201612/data/LOL_MATCH2_GAME_LIST_BRIEF.js", nil)
	if err != nil {
		return nil, nil, err
	}
	trimmed := strings.TrimSuffix(strings.TrimPrefix(rawBrief, "var GameList="), ";")
	var brief struct {
		Msg struct {
			SGameList map[string][]struct {
				GameID   string `json:"GameId"`
				GameName string `json:"GameName"`
				SDate    string `json:"sDate"`
				EDate    string `json:"eDate"`
			} `json:"sGameList"`
		} `json:"msg"`
	}
	if err := json.Unmarshal([]byte(trimmed), &brief); err != nil {
		return nil, nil, err
	}

	type lolGame struct {
		GameID   string
		GameName string
		SDate    string
		EDate    string
	}
	var gaming []lolGame
	sEnd := startOfDay(stime).Add(24*time.Hour - time.Nanosecond)
	eStart := startOfDay(etime)
	for _, list := range brief.Msg.SGameList {
		for _, g := range list {
			sd, err1 := time.ParseInLocation("2006-01-02", g.SDate, shanghaiLoc)
			ed, err2 := time.ParseInLocation("2006-01-02", g.EDate, shanghaiLoc)
			if err1 != nil || err2 != nil {
				continue
			}
			sDate := startOfDay(sd)
			eDate := startOfDay(ed).Add(24*time.Hour - time.Nanosecond)
			if sDate.Before(sEnd) && eDate.After(eStart) {
				gaming = append(gaming, lolGame{
					GameID:   g.GameID,
					GameName: g.GameName,
					SDate:    g.SDate,
					EDate:    g.EDate,
				})
			}
		}
	}

	if inv.Tags.Has("gaming") {
		lines := make([]string, len(gaming))
		for i, g := range gaming {
			lines[i] = fmt.Sprintf("%s %s ~ %s", g.GameName, g.SDate, g.EDate)
		}
		return nil, textResp(strings.Join(lines, "\n")), nil
	}

	type lolMatch struct {
		BMatchID     string `json:"bMatchId"`
		BMatchName   string `json:"bMatchName"`
		GameName     string `json:"GameName"`
		GameModeName string `json:"GameModeName"`
		GameTypeName string `json:"GameTypeName"`
		GameProcName string `json:"GameProcName"`
		ScoreA       string `json:"ScoreA"`
		ScoreB       string `json:"ScoreB"`
		MatchDate    string `json:"MatchDate"`
	}

	perGame := make([][]lolMatch, len(gaming))
	grp, grpCtx := errgroup.WithContext(ctx)
	grp.SetLimit(4)
	for i, g := range gaming {
		grp.Go(func() error {
			u := fmt.Sprintf("https://lpl.qq.com/web201612/data/LOL_MATCH2_MATCH_HOMEPAGE_BMATCH_LIST_%s.js", g.GameID)
			out, err := fetchJSON[struct {
				Msg []lolMatch `json:"msg"`
			}](grpCtx, d.http(), http.MethodGet, u, nil, nil, maxEnrichRespBytes)
			if err == nil {
				perGame[i] = out.Msg
			}
			return nil
		})
	}
	_ = grp.Wait()

	var matches []lolMatch
	for _, list := range perGame {
		matches = append(matches, list...)
	}

	formatMatch := func(m lolMatch) string {
		a, b, _ := strings.Cut(m.BMatchName, " vs ")
		return strings.Join([]string{
			fmt.Sprintf("%s %s %s (%s)", m.GameName, m.GameTypeName, m.GameProcName, m.GameModeName),
			m.MatchDate,
			fmt.Sprintf("%s %s - %s %s", a, m.ScoreA, m.ScoreB, b),
		}, "\n")
	}

	sDayStart := startOfDay(stime)
	eDayEnd := startOfDay(etime).Add(24*time.Hour - time.Nanosecond)
	if filter == "all" {
		var lines []string
		for _, mt := range matches {
			mDate, err := parseShanghaiDateTime(mt.MatchDate)
			if err != nil {
				continue
			}
			if mDate.After(sDayStart) && mDate.Before(eDayEnd) {
				lines = append(lines, formatMatch(mt))
			}
		}
		return nil, textResp(strings.Join(lines, "\n")), nil
	}

	var last *lolMatch
	for i := range matches {
		mt := &matches[i]
		if !strings.Contains(strings.ToLower(mt.BMatchName), filter) {
			continue
		}
		mDate, err := parseShanghaiDateTime(mt.MatchDate)
		if err != nil {
			continue
		}
		if start == "" {
			if mDate.Before(etime) {
				last = mt
			}
		} else if mDate.After(sDayStart) && mDate.Before(eDayEnd) {
			last = mt
		}
	}
	if last == nil {
		return nil, nil, model.ErrMissing(fmt.Sprintf("match %s not found", filter))
	}

	if inv.Tags.Has("last") {
		return nil, textResp(formatMatch(*last)), nil
	}

	if inv.Tags.Has("news") {
		rawNews, err := fetchText(ctx, d.http(), fmt.Sprintf("https://lpl.qq.com/web201612/data/LOL_MATCH_DETAIL_%s.js", last.BMatchID), nil)
		if err != nil {
			return nil, nil, err
		}
		trimmedNews := strings.TrimSuffix(strings.TrimPrefix(rawNews, "var dataObj="), ";")
		var detailObj struct {
			SExt4 *string `json:"sExt4"`
		}
		if err := json.Unmarshal([]byte(trimmedNews), &detailObj); err != nil {
			return nil, nil, err
		}
		if detailObj.SExt4 == nil || *detailObj.SExt4 == "" {
			return nil, nil, model.ErrMissing("news not found")
		}
		var news []struct {
			Title string `json:"title"`
		}
		if err := json.Unmarshal([]byte(*detailObj.SExt4), &news); err != nil {
			return nil, nil, err
		}
		titles := make([]string, len(news))
		for i, n := range news {
			titles[i] = n.Title
		}
		return nil, textResp(strings.Join(titles, "\n")), nil
	}

	auth, ok, err := d.KV.Get(ctx, store.Key("$lol"))
	if err != nil {
		return nil, nil, err
	}
	if !ok || auth == "" {
		return nil, nil, model.ErrDenied("lol authorization not set")
	}
	detailURL := "https://open.tjstats.com/match-auth-app/open/v1/compound/matchDetail?matchId=" + url.QueryEscape(last.BMatchID)
	detail, err := fetchText(ctx, d.http(), detailURL, map[string]string{"authorization": auth})
	if err != nil {
		return nil, nil, err
	}
	if inv.Tags.Has("detail") {
		return nil, textResp(detail), nil
	}
	return []model.Part{model.TextPart{Text: detail}}, nil, nil
}

func enrichXKCD(ctx context.Context, d *Deps, inv dsl.Invocation) ([]model.Part, string, model.Response, error) {
	rest, ok := matchWord(inv.Msg, "xkcd")
	if !ok {
		return nil, "", nil, model.ErrBadInput("invalid xkcd command")
	}
	comic, tail := splitArg(rest)

	target := "https://xkcd.com"
	if inv.Tags.Has("random") {
		target = "https://c.xkcd.com/random/comic"
	} else if comic != "" {
		target = "https://xkcd.com/" + url.PathEscape(comic)
	}

	req, err := http.NewRequestWithContext(ctx, http.MethodGet, target, nil)
	if err != nil {
		return nil, "", nil, err
	}
	resp, err := d.http().Do(req)
	if err != nil {
		return nil, "", nil, err
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()
	if resp.StatusCode >= 400 {
		return nil, "", nil, fmt.Errorf("fetch %s: status %d", target, resp.StatusCode)
	}
	imgURL, ok := dsl.ExtractOGImage(io.LimitReader(resp.Body, maxEnrichRespBytes))
	if !ok {
		return nil, "", nil, model.ErrServiceUnavailable("xkcd image not found")
	}
	if inv.Tags.Has("image") {
		return nil, tail, textResp(imgURL), nil
	}
	return []model.Part{model.FilePart{MediaType: "image", URL: imgURL}}, tail, nil, nil
}

func fetchLinks(ctx context.Context, d *Deps, inv dsl.Invocation, links []string) (outParts []model.Part, err error) {
	ctx, span := commandTracer.Start(ctx, "command.fetch_links",
		trace.WithAttributes(attribute.Int("rachibot.links_count", len(links))),
	)
	defer func() { telemetry.EndSpan(span, err) }()

	ua, _, _ := d.KV.Get(ctx, store.Key("$user-agent"))
	featureCheerio, _, _ := d.KV.HGet(ctx, store.FeatureKey(inv.QQ), "cheerio")
	useCheerio := featureCheerio == "true" || inv.Tags.Has("cheerio")

	var memosHost string
	if d.Memos != nil && d.Memos.Configured() {
		if u, err := url.Parse(d.Memos.BaseURL()); err == nil {
			memosHost = u.Hostname()
		}
	}

	parts := make([]model.Part, len(links))
	g, gCtx := errgroup.WithContext(ctx)
	g.SetLimit(4)
	for i, rawLink := range links {
		g.Go(func() (linkErr error) {
			parsed, err := url.Parse(rawLink)
			if err != nil {
				return nil
			}
			linkCtx, linkSpan := commandTracer.Start(gCtx, "command.fetch_link",
				trace.WithAttributes(attribute.String("url.domain", parsed.Hostname())),
			)
			defer func() { telemetry.EndSpan(linkSpan, linkErr) }()

			if parsed.Hostname() == "arxiv.org" && strings.HasPrefix(parsed.Path, "/pdf/") {
				linkSpan.SetAttributes(attribute.String("rachibot.link.mode", "arxiv_pdf"))
				parts[i] = model.FilePart{URL: rawLink, MediaType: "application/pdf"}
				return nil
			}
			if memosHost != "" && parsed.Hostname() == memosHost && strings.HasPrefix(parsed.Path, "/memos/") {
				linkSpan.SetAttributes(attribute.String("rachibot.link.mode", "memos"))
				content, err := d.Memos.GetContent(linkCtx, strings.TrimLeft(parsed.Path, "/"))
				if err != nil {
					return err
				}
				linkSpan.SetAttributes(attribute.Int("http.response.body.size", len(content)))
				parts[i] = model.TextPart{Text: content}
				return nil
			}

			req, err := http.NewRequestWithContext(linkCtx, http.MethodGet, rawLink, nil)
			if err != nil {
				return err
			}
			if ua != "" {
				req.Header.Set("User-Agent", ua)
			}
			resp, err := d.publicHTTP().Do(req)
			if err != nil {
				return err
			}
			defer func() {
				model.DrainBody(resp.Body)
				_ = resp.Body.Close()
			}()
			if resp.StatusCode >= 400 {
				return fmt.Errorf("fetch %s: status %d", rawLink, resp.StatusCode)
			}

			if resp.Header.Get("Content-Type") == "application/pdf" {
				linkSpan.SetAttributes(attribute.String("rachibot.link.mode", "pdf"))
				parts[i] = model.FilePart{URL: rawLink, MediaType: "application/pdf"}
				return nil
			}

			limited := io.LimitReader(resp.Body, maxEnrichRespBytes)
			var text string
			mode := "raw"
			switch {
			case parsed.Hostname() == "mp.weixin.qq.com":
				mode = "weixin_js_content"
				extracted, err := dsl.ExtractElementTextByID(limited, "js_content")
				if err != nil {
					return err
				}
				text = extracted
			case parsed.Hostname() == "tc39.es":
				mode = "compact_html"
				extracted, err := dsl.ExtractCompactText(limited)
				if err != nil {
					return err
				}
				text = extracted
			case useCheerio:
				mode = "cheerio_text"
				extracted, err := dsl.ExtractText(limited)
				if err != nil {
					return err
				}
				text = extracted
			default:
				bodyBytes, err := io.ReadAll(io.LimitReader(resp.Body, maxRawLinkBytes))
				if err != nil {
					return err
				}
				text = string(bodyBytes)
			}
			linkSpan.SetAttributes(
				attribute.String("rachibot.link.mode", mode),
				attribute.Int("http.response.body.size", len(text)),
			)

			parts[i] = model.TextPart{
				Text: fmt.Sprintf("<resource uri=\"%s\">\n%s\n</resource>", rawLink, text),
			}
			return nil
		})
	}
	if err := g.Wait(); err != nil {
		return nil, err
	}

	out := make([]model.Part, 0, len(parts))
	for _, p := range parts {
		if p != nil {
			out = append(out, p)
		}
	}
	return out, nil
}

func fetchText(ctx context.Context, client *http.Client, targetURL string, headers map[string]string) (string, error) {
	data, err := fetchBytes(ctx, client, http.MethodGet, targetURL, nil, headers)
	if err != nil {
		return "", err
	}
	return string(data), nil
}

func startOfDay(t time.Time) time.Time {
	y, m, d := t.Date()
	return time.Date(y, m, d, 0, 0, 0, 0, t.Location())
}

func parseShanghaiDateTime(s string) (time.Time, error) {
	for _, layout := range []string{"2006-01-02 15:04:05", "2006-01-02 15:04", "2006-01-02", time.RFC3339} {
		if t, err := time.ParseInLocation(layout, s, shanghaiLoc); err == nil {
			return t, nil
		}
	}
	return time.Time{}, fmt.Errorf("invalid match date: %s", s)
}
