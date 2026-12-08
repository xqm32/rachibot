package command

import (
	"context"
	_ "embed"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"regexp"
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

const maxEnrichRespBytes = 15 << 20 // 15 MiB

//go:embed help.md
var helpMarkdown string

var (
	helpCmdRe = regexp.MustCompile(`(?s)^help\s*(.*)$`)
	lolCmdRe  = regexp.MustCompile(`(?s)^lol\s*(\S*)\s*(\S*)\s*(\S*)`)
	hnCmdRe   = regexp.MustCompile(`(?s)^hacker news\s*(.*)$`)
	xkcdCmdRe = regexp.MustCompile(`(?s)^xkcd\s*(\S*)\s*(.*)$`)
)

// RunEnrichers executes Stage 2 prompt enrichers (help, lol, hacker news, github trending, xkcd, ask, #links).
// If shortResp is non-nil, a tag like #gaming, #last, #image, or #raw short-circuited the request.
func RunEnrichers(ctx context.Context, d *Deps, inv *dsl.Invocation) (parts []model.Part, shortResp *model.Response, err error) {
	ctx, span := commandTracer.Start(ctx, "command.enrichers")
	defer func() {
		span.SetAttributes(
			attribute.Int("rachibot.enriched_parts", len(parts)),
			attribute.Bool("rachibot.short_circuited", shortResp != nil),
		)
		telemetry.EndSpan(span, err)
	}()
	if !inv.Escaped {
		msg := inv.Msg
		switch {
		case strings.HasPrefix(msg, "help"):
			m := helpCmdRe.FindStringSubmatch(msg)
			if m == nil {
				return nil, nil, model.ErrBadInput("invalid help command")
			}
			inv.Msg = m[1]
			inv.Tags.Add("help")
			if inv.Name == "" {
				inv.Chain = append(inv.Chain, "help")
			}
			parts = append(parts, model.Part{Type: "text", Text: helpMarkdown})

		case strings.HasPrefix(msg, "lol"):
			p, sr, err := enrichLOL(ctx, d, inv)
			if err != nil {
				return nil, nil, err
			}
			if sr != nil {
				return nil, sr, nil
			}
			parts = append(parts, p...)

		case strings.HasPrefix(msg, "hacker news"):
			m := hnCmdRe.FindStringSubmatch(msg)
			if m == nil {
				return nil, nil, model.ErrBadInput("invalid hacker news command")
			}
			inv.Msg = m[1]
			inv.Tags.Add("hacker-news")
			text, err := fetchText(ctx, d.http(), "https://news.ycombinator.com", nil)
			if err != nil {
				return nil, nil, err
			}
			parts = append(parts, model.Part{Type: "text", Text: text})

		case msg == "github trending":
			inv.Msg = ""
			inv.Tags.Add("github-trending")
			text, err := fetchText(ctx, d.http(), "https://github.com/trending", nil)
			if err != nil {
				return nil, nil, err
			}
			parts = append(parts, model.Part{Type: "text", Text: text})

		case strings.HasPrefix(msg, "xkcd"):
			p, sr, err := enrichXKCD(ctx, d, inv)
			if err != nil {
				return nil, nil, err
			}
			if sr != nil {
				return nil, sr, nil
			}
			parts = append(parts, p...)

		case msg == "ask" && inv.Ref != "":
			inv.Msg = ""
			inv.Tags.Add("ask")
			text, ok, err := d.KV.Get(ctx, store.Key("$smart-questions"))
			if err != nil {
				return nil, nil, err
			}
			if !ok {
				text, err = fetchText(ctx, d.http(), "http://www.catb.org/~esr/faqs/smart-questions.html", nil)
				if err != nil {
					return nil, nil, err
				}
				if err := d.KV.SetEX(ctx, store.Key("$smart-questions"), text, 24*time.Hour); err != nil {
					return nil, nil, err
				}
			}
			parts = append(parts, model.Part{Type: "text", Text: text})
		}
	}

	links := dsl.ExtractURLs(inv.Ref, inv.Msg)
	if inv.Tags.Has("links") && len(links) > 0 {
		inv.Tags.Delete("links")
		if inv.Tags.Has("raw") {
			r := textResp(strings.Join(links, "\n"))
			return nil, &r, nil
		}
		inv.Tags.Add("links")
		linkParts, err := fetchLinks(ctx, d, inv, links)
		if err != nil {
			return nil, nil, err
		}
		inv.Tags.Delete("cheerio")
		parts = append(parts, linkParts...)
	}

	return parts, nil, nil
}

func enrichLOL(ctx context.Context, d *Deps, inv *dsl.Invocation) ([]model.Part, *model.Response, error) {
	m := lolCmdRe.FindStringSubmatch(inv.Msg)
	if m == nil {
		return nil, nil, model.ErrBadInput("invalid lol command")
	}
	filter := strings.ToLower(m[1])
	start, end := m[2], m[3]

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
		r := textResp(strings.Join(lines, "\n"))
		return nil, &r, nil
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
	grp.SetLimit(8)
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
		r := textResp(strings.Join(lines, "\n"))
		return nil, &r, nil
	}

	inv.Msg = ""
	inv.Tags.Add("lol")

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
		r := textResp(formatMatch(*last))
		return nil, &r, nil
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
		r := textResp(strings.Join(titles, "\n"))
		return nil, &r, nil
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
		r := textResp(detail)
		return nil, &r, nil
	}
	return []model.Part{{Type: "text", Text: detail}}, nil, nil
}

func enrichXKCD(ctx context.Context, d *Deps, inv *dsl.Invocation) ([]model.Part, *model.Response, error) {
	m := xkcdCmdRe.FindStringSubmatch(inv.Msg)
	if m == nil {
		return nil, nil, model.ErrBadInput("invalid xkcd command")
	}
	comic := m[1]
	inv.Msg = m[2]
	inv.Tags.Add("xkcd")

	target := "https://xkcd.com"
	if inv.Tags.Has("random") {
		target = "https://c.xkcd.com/random/comic"
		inv.Tags.Delete("random")
	} else if comic != "" {
		target = "https://xkcd.com/" + url.PathEscape(comic)
	}

	req, err := http.NewRequestWithContext(ctx, http.MethodGet, target, nil)
	if err != nil {
		return nil, nil, err
	}
	resp, err := d.http().Do(req)
	if err != nil {
		return nil, nil, err
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()
	if resp.StatusCode >= 400 {
		return nil, nil, fmt.Errorf("fetch %s: status %d", target, resp.StatusCode)
	}
	imgURL, ok := dsl.ExtractOGImage(io.LimitReader(resp.Body, maxEnrichRespBytes))
	if !ok {
		return nil, nil, model.ErrServiceUnavailable("xkcd image not found")
	}
	if inv.Tags.Has("image") {
		r := textResp(imgURL)
		return nil, &r, nil
	}
	return []model.Part{{Type: "file", MediaType: "image", URL: imgURL}}, nil, nil
}

func fetchLinks(ctx context.Context, d *Deps, inv *dsl.Invocation, links []string) (outParts []model.Part, err error) {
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
	g.SetLimit(8)
	for i, rawLink := range links {
		g.Go(func() error {
			parsed, err := url.Parse(rawLink)
			if err != nil {
				return nil
			}
			if parsed.Hostname() == "arxiv.org" && strings.HasPrefix(parsed.Path, "/pdf/") {
				parts[i] = model.Part{Type: "file", URL: rawLink, MediaType: "application/pdf"}
				return nil
			}
			if memosHost != "" && parsed.Hostname() == memosHost && strings.HasPrefix(parsed.Path, "/memos/") {
				content, err := d.Memos.GetContent(gCtx, strings.TrimLeft(parsed.Path, "/"))
				if err != nil {
					return err
				}
				parts[i] = model.Part{Type: "text", Text: content}
				return nil
			}

			req, err := http.NewRequestWithContext(gCtx, http.MethodGet, rawLink, nil)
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
				parts[i] = model.Part{Type: "file", URL: rawLink, MediaType: "application/pdf"}
				return nil
			}

			limited := io.LimitReader(resp.Body, maxEnrichRespBytes)
			var text string
			switch {
			case parsed.Hostname() == "mp.weixin.qq.com":
				extracted, err := dsl.ExtractElementTextByID(limited, "js_content")
				if err != nil {
					return err
				}
				text = extracted
			case parsed.Hostname() == "tc39.es":
				extracted, err := dsl.ExtractCompactText(limited)
				if err != nil {
					return err
				}
				text = extracted
			case useCheerio:
				extracted, err := dsl.ExtractText(limited)
				if err != nil {
					return err
				}
				text = extracted
			default:
				bodyBytes, err := io.ReadAll(limited)
				if err != nil {
					return err
				}
				text = string(bodyBytes)
			}

			parts[i] = model.Part{
				Type: "text",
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
		if p.Type != "" {
			out = append(out, p)
		}
	}
	return out, nil
}

func fetchText(ctx context.Context, client *http.Client, targetURL string, headers map[string]string) (string, error) {
	data, err := fetchBytes(ctx, client, http.MethodGet, targetURL, nil, headers, maxEnrichRespBytes)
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
