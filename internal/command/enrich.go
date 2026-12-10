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

// PostProcessor transforms a generated AI response and may perform command-specific side effects.
// Under ComposePostProcessors, PostProcessor forms an associative Endomorphism Monoid with identity = nil.
type PostProcessor interface {
	Apply(ctx context.Context, rawText, modelLabel string) (string, error)
}

type composedPostProcessor struct {
	steps []PostProcessor
}

func (c composedPostProcessor) Apply(ctx context.Context, rawText, modelLabel string) (string, error) {
	cur := rawText
	for _, step := range c.steps {
		var err error
		cur, err = step.Apply(ctx, cur, modelLabel)
		if err != nil {
			return "", err
		}
	}
	return cur, nil
}

// ComposePostProcessors forms the associative monoid product first >=> second (identity = nil).
func ComposePostProcessors(first, second PostProcessor) PostProcessor {
	if first == nil {
		return second
	}
	if second == nil {
		return first
	}
	var steps []PostProcessor
	if c, ok := first.(composedPostProcessor); ok {
		steps = append(steps, c.steps...)
	} else {
		steps = append(steps, first)
	}
	if c, ok := second.(composedPostProcessor); ok {
		steps = append(steps, c.steps...)
	} else {
		steps = append(steps, second)
	}
	return composedPostProcessor{steps: slices.Clip(steps)}
}

// ImageHint carries optional default image generation parameters from Stage 2 enrichers.
// It forms an associative left-biased First monoid for strings and logical OR for Search.
type ImageHint struct {
	AspectRatio string
	ImageSize   string
	Background  string
	Task        string
	Search      bool
}

// IsZero reports whether all ImageHint fields equal the identity element.
func (h ImageHint) IsZero() bool {
	return h.AspectRatio == "" && h.ImageSize == "" && h.Background == "" && h.Task == "" && !h.Search
}

// Merge combines two ImageHint values using a left-biased First monoid for strings and logical OR for Search.
func (h ImageHint) Merge(other ImageHint) ImageHint {
	if h.AspectRatio == "" {
		h.AspectRatio = other.AspectRatio
	}
	if h.ImageSize == "" {
		h.ImageSize = other.ImageSize
	}
	if h.Background == "" {
		h.Background = other.Background
	}
	if h.Task == "" {
		h.Task = other.Task
	}
	h.Search = h.Search || other.Search
	return h
}

// PromptDelta captures immutable prompt enrichments and deltas produced by Stage 2
// without mutating the parsed dsl.Invocation in place. It forms an associative Monoid under Merge.
type PromptDelta struct {
	Parts              []model.Part
	ExtraTags          []string
	InlineInstructions []string
	ConsumedTags       []string
	RouteOverride      string
	MsgOverride        *string
	PostProcess        PostProcessor
	DefaultImageOpts   ImageHint
	FallbackText       string
	SkipContext        bool
}

// Merge combines two PromptDelta values associatively (identity = zero PromptDelta{}):
// Parts/ExtraTags/InlineInstructions/ConsumedTags concatenate, RouteOverride and FallbackText
// are left-biased First, MsgOverride is right-biased Last, DefaultImageOpts merges monoidally,
// SkipContext combines with logical OR, and PostProcess composes losslessly via ComposePostProcessors.
func (d PromptDelta) Merge(other PromptDelta) PromptDelta {
	out := PromptDelta{
		Parts:              concatCloned(d.Parts, other.Parts),
		ExtraTags:          concatCloned(d.ExtraTags, other.ExtraTags),
		InlineInstructions: concatCloned(d.InlineInstructions, other.InlineInstructions),
		ConsumedTags:       concatCloned(d.ConsumedTags, other.ConsumedTags),
		RouteOverride:      d.RouteOverride,
		PostProcess:        ComposePostProcessors(d.PostProcess, other.PostProcess),
		DefaultImageOpts:   d.DefaultImageOpts.Merge(other.DefaultImageOpts),
		FallbackText:       d.FallbackText,
		SkipContext:        d.SkipContext || other.SkipContext,
	}
	if out.RouteOverride == "" {
		out.RouteOverride = other.RouteOverride
	}
	if out.FallbackText == "" {
		out.FallbackText = other.FallbackText
	}
	if other.MsgOverride != nil {
		v := *other.MsgOverride
		out.MsgOverride = &v
	} else if d.MsgOverride != nil {
		v := *d.MsgOverride
		out.MsgOverride = &v
	}
	return out
}

// EnrichOutcome is a sealed Sum Type representing the result of Stage 2 enrichment.
// Concrete variants are ShortCircuitOutcome and ContinueOutcome.
type EnrichOutcome interface {
	isEnrichOutcome()
}

// ShortCircuitOutcome indicates Stage 2 resolved the request directly without invoking an AI model.
type ShortCircuitOutcome struct {
	Response model.Response
}

func (ShortCircuitOutcome) isEnrichOutcome() {}

// ContinueOutcome indicates Stage 2 accumulated prompt enrichments to forward to AI generation.
type ContinueOutcome struct {
	Delta PromptDelta
}

func (ContinueOutcome) isEnrichOutcome() {}

func concatCloned[T any](a, b []T) []T {
	if len(a) == 0 && len(b) == 0 {
		return nil
	}
	out := make([]T, 0, len(a)+len(b))
	out = append(out, a...)
	out = append(out, b...)
	return slices.Clip(out)
}

func (d PromptDelta) effectiveMsg(orig string) string {
	if d.MsgOverride != nil {
		return *d.MsgOverride
	}
	return orig
}

type enrichStep func(ctx context.Context, span trace.Span, d *Deps, inv dsl.Invocation, cur PromptDelta) (EnrichOutcome, error)

var defaultEnrichSteps = []enrichStep{
	func(ctx context.Context, span trace.Span, d *Deps, inv dsl.Invocation, _ PromptDelta) (EnrichOutcome, error) {
		if inv.Escaped {
			return ContinueOutcome{}, nil
		}
		return runPrimaryEnricher(ctx, span, d, inv)
	},
	func(ctx context.Context, span trace.Span, d *Deps, inv dsl.Invocation, cur PromptDelta) (EnrichOutcome, error) {
		if !inv.Tags.Has("links") {
			return ContinueOutcome{}, nil
		}
		span.SetAttributes(attribute.String("rachibot.enricher", "links"))
		return enrichLinks(ctx, d, inv, cur.effectiveMsg(inv.Msg))
	},
	func(ctx context.Context, span trace.Span, d *Deps, inv dsl.Invocation, cur PromptDelta) (EnrichOutcome, error) {
		if inv.Escaped {
			return ContinueOutcome{}, nil
		}
		tickers := extractMarketTokens(cur.effectiveMsg(inv.Msg), maxEnrichTickers)
		if len(tickers) == 0 {
			return ContinueOutcome{}, nil
		}
		span.SetAttributes(attribute.Int("rachibot.market_tokens", len(tickers)))
		quotes, _ := fetchMarketQuotes(ctx, d, tickers, false)
		if len(quotes) == 0 {
			return ContinueOutcome{}, nil
		}
		blocks := make([]string, len(quotes))
		for i, q := range quotes {
			blocks[i] = formatMarketQuote(q)
		}
		return ContinueOutcome{Delta: PromptDelta{
			Parts: []model.Part{model.TextPart{
				Text: "<market-quotes>\n" + strings.Join(blocks, "\n\n") + "\n</market-quotes>",
			}},
		}}, nil
	},
}

// RunEnrichers executes Stage 2 prompt enrichers via a Kleisli fold over defaultEnrichSteps,
// stopping immediately on ShortCircuitOutcome or error while monoidally merging ContinueOutcomes.
func RunEnrichers(ctx context.Context, d *Deps, inv dsl.Invocation) (outcome EnrichOutcome, err error) {
	ctx, span := commandTracer.Start(ctx, "command.enrichers")
	var enrichedParts int
	var shortCircuited bool
	defer func() {
		span.SetAttributes(
			attribute.Int("rachibot.enriched_parts", enrichedParts),
			attribute.Bool("rachibot.short_circuited", shortCircuited),
		)
		telemetry.EndSpan(span, err)
	}()

	var delta PromptDelta
	for _, step := range defaultEnrichSteps {
		stepOut, stepErr := step(ctx, span, d, inv, delta)
		if stepErr != nil {
			return nil, stepErr
		}
		switch o := stepOut.(type) {
		case ShortCircuitOutcome:
			shortCircuited = true
			return o, nil
		case ContinueOutcome:
			delta = delta.Merge(o.Delta)
		}
	}

	enrichedParts = len(delta.Parts)
	return ContinueOutcome{Delta: delta}, nil
}

func runPrimaryEnricher(ctx context.Context, span trace.Span, d *Deps, inv dsl.Invocation) (EnrichOutcome, error) {
	msg := inv.Msg
	if rest, ok := matchWord(msg, "help"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "help"))
		return enrichHelp(ctx, d, inv, rest)
	}
	if rest, ok := matchWord(msg, "lol"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "lol"))
		p, sr, err := enrichLOL(ctx, d, inv, rest)
		if err != nil {
			return nil, err
		}
		if sr != nil {
			return ShortCircuitOutcome{Response: sr}, nil
		}
		empty := ""
		return ContinueOutcome{Delta: PromptDelta{
			MsgOverride: &empty,
			ExtraTags:   []string{"lol"},
			Parts:       p,
		}}, nil
	}
	if rest, ok := matchWord(msg, "hacker news"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "hacker_news"))
		text, err := fetchText(ctx, d.http(), "https://news.ycombinator.com", nil)
		if err != nil {
			return nil, err
		}
		return ContinueOutcome{Delta: PromptDelta{
			MsgOverride: &rest,
			ExtraTags:   []string{"hacker-news"},
			Parts:       []model.Part{model.TextPart{Text: text}},
		}}, nil
	}
	if _, ok := matchWord(msg, "github trending"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "github_trending"))
		text, err := fetchText(ctx, d.http(), "https://github.com/trending", nil)
		if err != nil {
			return nil, err
		}
		empty := ""
		return ContinueOutcome{Delta: PromptDelta{
			MsgOverride: &empty,
			ExtraTags:   []string{"github-trending"},
			Parts:       []model.Part{model.TextPart{Text: text}},
		}}, nil
	}
	if rest, ok := matchWord(msg, "v2ex"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "v2ex"))
		topics, err := fetchV2EXHot(ctx, d)
		if err != nil {
			return nil, err
		}
		return ContinueOutcome{Delta: PromptDelta{
			MsgOverride: &rest,
			Parts: []model.Part{model.TextPart{
				Text: "<v2ex-hot>\n" + formatV2EXHot(topics, 15) + "\n</v2ex-hot>",
			}},
		}}, nil
	}
	if rest, ok := matchWord(msg, "xkcd"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "xkcd"))
		p, tail, sr, err := enrichXKCD(ctx, d, inv, rest)
		if err != nil {
			return nil, err
		}
		if sr != nil {
			return ShortCircuitOutcome{Response: sr}, nil
		}
		return ContinueOutcome{Delta: PromptDelta{
			MsgOverride:  &tail,
			ExtraTags:    []string{"xkcd"},
			ConsumedTags: []string{"random"},
			Parts:        p,
		}}, nil
	}
	if msg == "ask" && inv.Ref != "" {
		span.SetAttributes(attribute.String("rachibot.enricher", "ask"))
		text, ok, err := d.KV.Get(ctx, store.Key("$smart-questions"))
		if err != nil {
			return nil, err
		}
		if !ok {
			text, err = fetchText(ctx, d.http(), "http://www.catb.org/~esr/faqs/smart-questions.html", nil)
			if err != nil {
				return nil, err
			}
			if err := d.KV.SetEX(ctx, store.Key("$smart-questions"), text, 24*time.Hour); err != nil {
				return nil, err
			}
		}
		empty := ""
		return ContinueOutcome{Delta: PromptDelta{
			MsgOverride: &empty,
			ExtraTags:   []string{"ask"},
			Parts:       []model.Part{model.TextPart{Text: text}},
		}}, nil
	}
	if rest, ok := matchWord(msg, "arxiv"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "arxiv"))
		id, tail, ok := resolveArxivIDFromArgs(rest, inv.Ref)
		if !ok {
			return nil, usageError("/xarxiv <论文ID或链接> [提问]", "/xarxiv 2401.00001")
		}
		paper, err := fetchArxivPaper(ctx, d, id)
		if err != nil {
			return nil, err
		}
		if inv.Tags.Has("card") {
			return ShortCircuitOutcome{Response: textResp(formatArxivPaperCard(paper))}, nil
		}
		parts := []model.Part{model.TextPart{Text: formatArxivEnrichPart(paper)}}
		if inv.Tags.Has("pdf") && paper.PDFURL != "" {
			parts = append(parts, model.FilePart{MediaType: "application/pdf", URL: paper.PDFURL})
		}
		return ContinueOutcome{Delta: PromptDelta{
			MsgOverride:  &tail,
			ConsumedTags: []string{"pdf", "card"},
			Parts:        parts,
		}}, nil
	}
	if rest, ok := matchWord(msg, "bv"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "bv"))
		bvid, tail, ok := resolveBVIDFromArgs(rest, inv.Ref)
		if !ok {
			return nil, usageError("/xbv <BV号或视频链接> [提问]", "/xbv BV1xx411c7mD")
		}
		v, err := fetchBilibiliVideo(ctx, d, bvid)
		if err != nil {
			return nil, err
		}
		return ContinueOutcome{Delta: PromptDelta{
			MsgOverride: &tail,
			Parts:       []model.Part{model.TextPart{Text: formatBilibiliEnrichPart(v)}},
		}}, nil
	}
	if rest, ok := matchTodoTrigger(msg); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "todo"))
		return enrichTodo(ctx, d, inv, rest)
	}
	if rest, ok := matchWord(msg, "wiki"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "wiki"))
		query, err := mustNonEmptyArg(rest, inv.Ref, "/xwiki <词条>（可选 #zh / #en）", "/xwiki Go (programming language)")
		if err != nil {
			return nil, err
		}
		summary, err := fetchWikiSummary(ctx, d, query, inv.Tags)
		if err != nil {
			return nil, err
		}
		empty := ""
		return ContinueOutcome{Delta: PromptDelta{
			MsgOverride:  &empty,
			ConsumedTags: []string{"zh", "en"},
			Parts:        []model.Part{model.TextPart{Text: formatWikiEnrichPart(summary)}},
		}}, nil
	}
	return ContinueOutcome{}, nil
}

func enrichLinks(ctx context.Context, d *Deps, inv dsl.Invocation, msg string) (EnrichOutcome, error) {
	links := dsl.ExtractURLs(inv.Ref, msg)
	if len(links) == 0 {
		return ContinueOutcome{Delta: PromptDelta{ConsumedTags: []string{"cheerio"}}}, nil
	}
	if inv.Tags.Has("raw") {
		return ShortCircuitOutcome{Response: textResp(strings.Join(links, "\n"))}, nil
	}
	linkParts, err := fetchLinks(ctx, d, inv, links)
	if err != nil {
		return nil, err
	}
	return ContinueOutcome{Delta: PromptDelta{
		ConsumedTags: []string{"cheerio"},
		Parts:        linkParts,
	}}, nil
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
