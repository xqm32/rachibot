package command

import (
	"context"
	_ "embed"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/url"
	"slices"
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
// without mutating the parsed dsl.Invocation in place. It forms an associative Monoid under Merge.
type EnrichResult struct {
	Parts              []model.Part
	ExtraTags          []string
	InlineInstructions []string
	ConsumedTags       []string
	RouteOverride      string
	MsgOverride        *string
	ShortResp          model.Response
	TodoHook           *TodoPostHook
}

// Merge combines two EnrichResult values associatively (identity = zero EnrichResult{}):
// Parts/ExtraTags/InlineInstructions/ConsumedTags concatenate, RouteOverride/ShortResp/TodoHook
// are left-biased First, and MsgOverride is right-biased Last.
func (r EnrichResult) Merge(other EnrichResult) EnrichResult {
	out := EnrichResult{
		Parts:              concatCloned(r.Parts, other.Parts),
		ExtraTags:          concatCloned(r.ExtraTags, other.ExtraTags),
		InlineInstructions: concatCloned(r.InlineInstructions, other.InlineInstructions),
		ConsumedTags:       concatCloned(r.ConsumedTags, other.ConsumedTags),
		RouteOverride:      r.RouteOverride,
		ShortResp:          r.ShortResp,
		TodoHook:           cloneTodoHook(r.TodoHook),
	}
	if out.RouteOverride == "" {
		out.RouteOverride = other.RouteOverride
	}
	if out.ShortResp == nil {
		out.ShortResp = other.ShortResp
	}
	if out.TodoHook == nil {
		out.TodoHook = cloneTodoHook(other.TodoHook)
	}
	if other.MsgOverride != nil {
		v := *other.MsgOverride
		out.MsgOverride = &v
	} else if r.MsgOverride != nil {
		v := *r.MsgOverride
		out.MsgOverride = &v
	}
	return out
}

func cloneTodoHook(h *TodoPostHook) *TodoPostHook {
	if h == nil {
		return nil
	}
	cp := *h
	return &cp
}

func concatCloned[T any](a, b []T) []T {
	if len(a) == 0 && len(b) == 0 {
		return nil
	}
	out := make([]T, 0, len(a)+len(b))
	out = append(out, a...)
	out = append(out, b...)
	return slices.Clip(out)
}

func (r EnrichResult) effectiveMsg(orig string) string {
	if r.MsgOverride != nil {
		return *r.MsgOverride
	}
	return orig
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
		primary, err := runPrimaryEnricher(ctx, span, d, inv)
		if err != nil {
			return EnrichResult{}, err
		}
		res = res.Merge(primary)
		if res.ShortResp != nil {
			return res, nil
		}
	}

	if inv.Tags.Has("links") {
		span.SetAttributes(attribute.String("rachibot.enricher", "links"))
		linkRes, err := enrichLinks(ctx, d, inv, res.effectiveMsg(inv.Msg))
		if err != nil {
			return EnrichResult{}, err
		}
		res = res.Merge(linkRes)
		if res.ShortResp != nil {
			return res, nil
		}
	}

	if !inv.Escaped {
		if tickers := extractMarketTokens(res.effectiveMsg(inv.Msg), maxEnrichTickers); len(tickers) > 0 {
			span.SetAttributes(attribute.Int("rachibot.market_tokens", len(tickers)))
			if quotes, _ := fetchMarketQuotes(ctx, d, tickers, false); len(quotes) > 0 {
				blocks := make([]string, len(quotes))
				for i, q := range quotes {
					blocks[i] = formatMarketQuote(q)
				}
				res = res.Merge(EnrichResult{
					Parts: []model.Part{model.TextPart{
						Text: "<market-quotes>\n" + strings.Join(blocks, "\n\n") + "\n</market-quotes>",
					}},
				})
			}
		}
	}

	return res, nil
}

func runPrimaryEnricher(ctx context.Context, span trace.Span, d *Deps, inv dsl.Invocation) (EnrichResult, error) {
	msg := inv.Msg
	if rest, ok := matchWord(msg, "help"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "help"))
		var route string
		if inv.Name == "" {
			route = "help"
		}
		return EnrichResult{
			MsgOverride:   &rest,
			ExtraTags:     []string{"help"},
			RouteOverride: route,
			Parts:         []model.Part{model.TextPart{Text: helpMarkdown}},
		}, nil
	}
	if rest, ok := matchWord(msg, "lol"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "lol"))
		p, sr, err := enrichLOL(ctx, d, inv, rest)
		if err != nil {
			return EnrichResult{}, err
		}
		if sr != nil {
			return EnrichResult{ShortResp: sr}, nil
		}
		empty := ""
		return EnrichResult{
			MsgOverride: &empty,
			ExtraTags:   []string{"lol"},
			Parts:       p,
		}, nil
	}
	if rest, ok := matchWord(msg, "hacker news"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "hacker_news"))
		text, err := fetchText(ctx, d.http(), "https://news.ycombinator.com", nil)
		if err != nil {
			return EnrichResult{}, err
		}
		return EnrichResult{
			MsgOverride: &rest,
			ExtraTags:   []string{"hacker-news"},
			Parts:       []model.Part{model.TextPart{Text: text}},
		}, nil
	}
	if _, ok := matchWord(msg, "github trending"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "github_trending"))
		text, err := fetchText(ctx, d.http(), "https://github.com/trending", nil)
		if err != nil {
			return EnrichResult{}, err
		}
		empty := ""
		return EnrichResult{
			MsgOverride: &empty,
			ExtraTags:   []string{"github-trending"},
			Parts:       []model.Part{model.TextPart{Text: text}},
		}, nil
	}
	if rest, ok := matchWord(msg, "v2ex"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "v2ex"))
		topics, err := fetchV2EXHot(ctx, d)
		if err != nil {
			return EnrichResult{}, err
		}
		return EnrichResult{
			MsgOverride: &rest,
			Parts: []model.Part{model.TextPart{
				Text: "<v2ex-hot>\n" + formatV2EXHot(topics, 15) + "\n</v2ex-hot>",
			}},
		}, nil
	}
	if rest, ok := matchWord(msg, "xkcd"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "xkcd"))
		p, tail, sr, err := enrichXKCD(ctx, d, inv, rest)
		if err != nil {
			return EnrichResult{}, err
		}
		if sr != nil {
			return EnrichResult{ShortResp: sr}, nil
		}
		return EnrichResult{
			MsgOverride:  &tail,
			ExtraTags:    []string{"xkcd"},
			ConsumedTags: []string{"random"},
			Parts:        p,
		}, nil
	}
	if msg == "ask" && inv.Ref != "" {
		span.SetAttributes(attribute.String("rachibot.enricher", "ask"))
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
		empty := ""
		return EnrichResult{
			MsgOverride: &empty,
			ExtraTags:   []string{"ask"},
			Parts:       []model.Part{model.TextPart{Text: text}},
		}, nil
	}
	if rest, ok := matchWord(msg, "arxiv"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "arxiv"))
		id, tail, ok := resolveArxivIDFromArgs(rest, inv.Ref)
		if !ok {
			return EnrichResult{}, usageError("/xarxiv <论文ID或链接> [提问]", "/xarxiv 2401.00001")
		}
		paper, err := fetchArxivPaper(ctx, d, id)
		if err != nil {
			return EnrichResult{}, err
		}
		if inv.Tags.Has("card") {
			return EnrichResult{ShortResp: textResp(formatArxivPaperCard(paper))}, nil
		}
		parts := []model.Part{model.TextPart{Text: formatArxivEnrichPart(paper)}}
		if inv.Tags.Has("pdf") && paper.PDFURL != "" {
			parts = append(parts, model.FilePart{MediaType: "application/pdf", URL: paper.PDFURL})
		}
		return EnrichResult{
			MsgOverride:  &tail,
			ConsumedTags: []string{"pdf", "card"},
			Parts:        parts,
		}, nil
	}
	if rest, ok := matchWord(msg, "bv"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "bv"))
		bvid, tail, ok := resolveBVIDFromArgs(rest, inv.Ref)
		if !ok {
			return EnrichResult{}, usageError("/xbv <BV号或视频链接> [提问]", "/xbv BV1xx411c7mD")
		}
		v, err := fetchBilibiliVideo(ctx, d, bvid)
		if err != nil {
			return EnrichResult{}, err
		}
		return EnrichResult{
			MsgOverride: &tail,
			Parts:       []model.Part{model.TextPart{Text: formatBilibiliEnrichPart(v)}},
		}, nil
	}
	if rest, ok := matchTodoTrigger(msg); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "todo"))
		return enrichTodo(ctx, d, inv, rest)
	}
	if rest, ok := matchWord(msg, "wiki"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "wiki"))
		query, err := mustNonEmptyArg(rest, inv.Ref, "/xwiki <词条>（可选 #zh / #en）", "/xwiki Go (programming language)")
		if err != nil {
			return EnrichResult{}, err
		}
		summary, err := fetchWikiSummary(ctx, d, query, inv.Tags)
		if err != nil {
			return EnrichResult{}, err
		}
		empty := ""
		return EnrichResult{
			MsgOverride:  &empty,
			ConsumedTags: []string{"zh", "en"},
			Parts:        []model.Part{model.TextPart{Text: formatWikiEnrichPart(summary)}},
		}, nil
	}
	return EnrichResult{}, nil
}

func enrichLinks(ctx context.Context, d *Deps, inv dsl.Invocation, msg string) (EnrichResult, error) {
	links := dsl.ExtractURLs(inv.Ref, msg)
	if len(links) == 0 {
		return EnrichResult{ConsumedTags: []string{"cheerio"}}, nil
	}
	if inv.Tags.Has("raw") {
		return EnrichResult{
			ConsumedTags: []string{"cheerio"},
			ShortResp:    textResp(strings.Join(links, "\n")),
		}, nil
	}
	linkParts, err := fetchLinks(ctx, d, inv, links)
	if err != nil {
		return EnrichResult{}, err
	}
	return EnrichResult{
		ConsumedTags: []string{"cheerio"},
		Parts:        linkParts,
	}, nil
}

func enrichLOL(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) ([]model.Part, model.Response, error) {
	q, err := parseLOLQuery(rest, d.now())
	if err != nil {
		return nil, nil, err
	}

	rawBrief, err := fetchText(ctx, d.http(), "https://lpl.qq.com/web201612/data/LOL_MATCH2_GAME_LIST_BRIEF.js", nil)
	if err != nil {
		return nil, nil, err
	}
	allGames, err := decodeLOLBriefGames(rawBrief)
	if err != nil {
		return nil, nil, err
	}
	gaming := filterActiveLOLGames(allGames, q)

	if inv.Tags.Has("gaming") {
		lines := make([]string, len(gaming))
		for i, g := range gaming {
			lines[i] = fmt.Sprintf("%s %s ~ %s", g.GameName, g.SDate, g.EDate)
		}
		return nil, textResp(strings.Join(lines, "\n")), nil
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

	selected := selectLOLMatches(matches, q)
	if q.Filter == "all" {
		lines := make([]string, len(selected))
		for i, mt := range selected {
			lines[i] = formatLOLMatch(mt)
		}
		return nil, textResp(strings.Join(lines, "\n")), nil
	}
	if len(selected) == 0 {
		return nil, nil, model.ErrMissing(fmt.Sprintf("未找到匹配的 LOL 赛程：%s", q.Filter))
	}
	last := selected[0]

	if inv.Tags.Has("last") {
		return nil, textResp(formatLOLMatch(last)), nil
	}

	if inv.Tags.Has("news") {
		rawNews, err := fetchText(ctx, d.http(), fmt.Sprintf("https://lpl.qq.com/web201612/data/LOL_MATCH_DETAIL_%s.js", last.BMatchID), nil)
		if err != nil {
			return nil, nil, err
		}
		titles, err := decodeLOLNewsTitles(rawNews)
		if err != nil {
			return nil, nil, err
		}
		return nil, textResp(strings.Join(titles, "\n")), nil
	}

	auth, ok, err := d.KV.Get(ctx, store.Key("$lol"))
	if err != nil {
		return nil, nil, err
	}
	if !ok || auth == "" {
		return nil, nil, model.ErrDenied("未配置 LOL 数据接口授权（$lol）")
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

func enrichXKCD(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) ([]model.Part, string, model.Response, error) {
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
		return nil, "", nil, model.ErrServiceUnavailable("未获取到 xkcd 漫画图片")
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

	ua, _, uaErr := d.KV.Get(ctx, store.Key("$user-agent"))
	if uaErr != nil {
		slog.WarnContext(ctx, "load $user-agent failed", "err", uaErr)
	}
	featureCheerio, _, chErr := d.KV.HGet(ctx, store.FeatureKey(inv.QQ), "cheerio")
	if chErr != nil {
		slog.WarnContext(ctx, "load cheerio feature failed", "qq", inv.QQ, "err", chErr)
	}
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

			if model.NormalizeMIME(resp.Header.Get("Content-Type")) == "application/pdf" {
				linkSpan.SetAttributes(attribute.String("rachibot.link.mode", "pdf"))
				parts[i] = model.FilePart{URL: rawLink, MediaType: "application/pdf"}
				return nil
			}

			var text string
			mode := "raw"
			switch {
			case parsed.Hostname() == "mp.weixin.qq.com":
				mode = "weixin_js_content"
				extracted, err := dsl.ExtractElementTextByID(io.LimitReader(resp.Body, maxEnrichRespBytes), "js_content")
				if err != nil {
					return err
				}
				text = extracted
			case parsed.Hostname() == "tc39.es":
				mode = "compact_html"
				extracted, err := dsl.ExtractCompactText(io.LimitReader(resp.Body, maxEnrichRespBytes))
				if err != nil {
					return err
				}
				text = extracted
			case useCheerio:
				mode = "cheerio_text"
				extracted, err := dsl.ExtractText(io.LimitReader(resp.Body, maxEnrichRespBytes))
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
