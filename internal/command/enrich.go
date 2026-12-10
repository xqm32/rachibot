package command

import (
	"context"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/url"
	"slices"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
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

// PromptDelta captures immutable prompt enrichments and deltas produced by Stage 2
// without mutating the parsed dsl.Invocation in place. It forms an associative Monoid under Merge.
type PromptDelta struct {
	Parts              []model.Part
	ExtraTags          *dsl.TagSet
	InlineInstructions []string
	ConsumedTags       []string
	RouteOverride      string
	MsgOverride        *string
	PostProcess        PostProcessor
	SkipContext        bool
}

// Merge combines two PromptDelta values associatively (identity = zero PromptDelta{}):
// Parts/InlineInstructions/ConsumedTags concatenate, ExtraTags merges as a TagSet monoid,
// RouteOverride is left-biased First, MsgOverride is right-biased Last,
// SkipContext combines with logical OR, and PostProcess composes losslessly via ComposePostProcessors.
func (d PromptDelta) Merge(other PromptDelta) PromptDelta {
	var extraTags *dsl.TagSet
	switch {
	case d.ExtraTags == nil:
		extraTags = other.ExtraTags
	case other.ExtraTags == nil:
		extraTags = d.ExtraTags
	default:
		extraTags = d.ExtraTags.Merge(other.ExtraTags)
	}
	out := PromptDelta{
		Parts:              concatCloned(d.Parts, other.Parts),
		ExtraTags:          extraTags,
		InlineInstructions: concatCloned(d.InlineInstructions, other.InlineInstructions),
		ConsumedTags:       concatCloned(d.ConsumedTags, other.ConsumedTags),
		RouteOverride:      d.RouteOverride,
		PostProcess:        ComposePostProcessors(d.PostProcess, other.PostProcess),
		SkipContext:        d.SkipContext || other.SkipContext,
	}
	if out.RouteOverride == "" {
		out.RouteOverride = other.RouteOverride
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
		if inv.Escaped || !inv.Tags.Has("links") {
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
		return ContinueOutcome{Delta: PromptDelta{
			Parts: []model.Part{model.TextPart{
				Text: "<market-quotes>\n" + formatMarketQuoteLines(i18n.FromContext(ctx), quotes) + "\n</market-quotes>",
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
	if rest, ok := matchWord(msg, "match"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "match"))
		return enrichMatch(ctx, d, inv, rest)
	}
	if rest, ok := matchWord(msg, "lol"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "lol"))
		return enrichLOLOutcome(ctx, d, inv, rest)
	}
	if rest, ok := matchWord(msg, "news"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "news"))
		return enrichNews(ctx, d, inv, rest)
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
		var kv store.KVStore
		if d != nil {
			kv = d.KV
		}
		delta := PromptDelta{
			MsgOverride:  &tail,
			ConsumedTags: []string{"random", "image"},
			Parts:        p,
		}
		if custom, err := getOptionalKV(ctx, kv, store.TagKey("xkcd")); err != nil {
			return nil, err
		} else if strings.TrimSpace(custom) != "" {
			delta.ExtraTags = dsl.TagSetFromBare("xkcd")
		} else {
			delta.InlineInstructions = []string{i18n.Pick(ctx,
				"请用简洁有趣的中文解释这幅 xkcd 漫画的科学/技术/文化梗，并简要回答用户的提问。",
				"Briefly explain the science, tech, or cultural joke behind this xkcd comic and answer the user's question.",
			)}
			delta.ConsumedTags = append(delta.ConsumedTags, "xkcd")
		}
		return ContinueOutcome{Delta: delta}, nil
	}
	if rest, ok := matchWord(msg, "arxiv"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "arxiv"))
		id, tail, ok := resolveArxivIDFromArgs(rest, inv.Ref)
		if !ok {
			return nil, usageErrorCtx(ctx,
				"/x arxiv <论文ID或链接> [提问]", "/x arxiv 2401.00001",
				"/x arxiv <paper ID or URL> [question]", "/x arxiv 2401.00001",
			)
		}
		paper, err := fetchArxivPaper(ctx, d, id)
		if err != nil {
			return nil, err
		}
		if inv.Tags.Has("card") || (inv.Name == "" && strings.TrimSpace(tail) == "" && !inv.Tags.Has("pdf")) {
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
			return nil, usageErrorCtx(ctx,
				"/x bv <BV号或视频链接> [提问]", "/x bv BV1xx411c7mD",
				"/x bv <BV ID or video URL> [question]", "/x bv BV1xx411c7mD",
			)
		}
		v, err := fetchBilibiliVideo(ctx, d, bvid)
		if err != nil {
			return nil, err
		}
		if inv.Tags.Has("card") || (inv.Name == "" && strings.TrimSpace(tail) == "") {
			return ShortCircuitOutcome{Response: textResp(formatBilibiliCardLocale(i18n.FromContext(ctx), v))}, nil
		}
		return ContinueOutcome{Delta: PromptDelta{
			MsgOverride:  &tail,
			ConsumedTags: []string{"card"},
			Parts:        []model.Part{model.TextPart{Text: formatBilibiliEnrichPart(i18n.FromContext(ctx), v)}},
		}}, nil
	}
	if rest, ok := matchTodoTrigger(msg); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "todo"))
		return enrichTodo(ctx, d, inv, rest)
	}
	if rest, ok := matchWord(msg, "wiki"); ok {
		span.SetAttributes(attribute.String("rachibot.enricher", "wiki"))
		rawTopic, rawQuestion, hasQ := strings.Cut(strings.ReplaceAll(rest, "｜", "|"), "|")
		query, err := mustNonEmptyArgCtx(ctx, rawTopic, inv.Ref,
			"/x wiki <词条> [| 提问]（可选 /x#zh / /x#en）", "/x wiki Go (programming language)",
			"/x wiki <topic> [| question] (optional /x#zh / /x#en)", "/x wiki Go (programming language)",
		)
		if err != nil {
			return nil, err
		}
		summary, err := fetchWikiSummary(ctx, d, query, inv.Tags)
		if err != nil {
			return nil, err
		}
		question := strings.TrimSpace(rawQuestion)
		if inv.Tags.Has("card") || (inv.Name == "" && !hasQ) {
			return ShortCircuitOutcome{Response: textResp(formatWikiCard(summary))}, nil
		}
		return ContinueOutcome{Delta: PromptDelta{
			MsgOverride:  &question,
			ConsumedTags: []string{"zh", "en", "card"},
			Parts:        []model.Part{model.TextPart{Text: formatWikiEnrichPart(summary)}},
		}}, nil
	}
	return ContinueOutcome{}, nil
}

func enrichNews(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (EnrichOutcome, error) {
	first, tail := splitArg(rest)
	src := "v2ex"
	prompt := rest
	switch strings.ToLower(first) {
	case "v2ex", "hn", "gh":
		src = strings.ToLower(first)
		prompt = tail
	}

	wantsAI := inv.Name != "" || strings.TrimSpace(prompt) != ""
	limit := 10
	if wantsAI {
		limit = 15
	}

	var formatted string
	var err error
	switch src {
	case "v2ex":
		var topics []v2exTopic
		topics, err = fetchV2EXHot(ctx, d)
		if err == nil {
			if len(topics) == 0 {
				formatted = i18n.Pick(ctx, "📭 暂无 V2EX 热门主题", "📭 No trending V2EX topics right now")
			} else {
				formatted = formatV2EXHot(topics, limit)
			}
		}
	case "hn":
		formatted, err = fetchHNTop(ctx, d, limit)
	case "gh":
		formatted, err = fetchGitHubTrending(ctx, d, limit)
	}
	if err != nil {
		return nil, err
	}
	if !wantsAI {
		return ShortCircuitOutcome{Response: textResp(formatted)}, nil
	}
	trimmedPrompt := strings.TrimSpace(prompt)
	return ContinueOutcome{Delta: PromptDelta{
		MsgOverride: &trimmedPrompt,
		InlineInstructions: []string{i18n.Pick(ctx,
			"你是精炼高效的科技资讯主编。请结合下方 <news> 中的实时热门列表与用户的关注点，用清晰、客观、分点精炼的中文提炼核心看点与关键链接；不要输出 Markdown 表格。",
			"You are a concise tech news editor. Synthesize key takeaways and notable links from the <news> feed below, tailored to the user's focus, using clean bullet points without Markdown tables.",
		)},
		Parts: []model.Part{model.TextPart{
			Text: fmt.Sprintf("<news source=%q>\n%s\n</news>", src, formatted),
		}},
	}}, nil
}

func enrichMatch(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (EnrichOutcome, error) {
	first, tail := splitArg(rest)
	game := "lol"
	gameRest := rest
	switch strings.ToLower(first) {
	case "lol", "cs", "val":
		game = strings.ToLower(first)
		gameRest = tail
	}

	useLOLDetail := false
	if game == "lol" && !inv.Tags.Has("grade") {
		if inv.Tags.Has("gaming") || inv.Tags.Has("last") || inv.Tags.Has("news") || inv.Tags.Has("detail") {
			useLOLDetail = true
		} else if arg1, _ := splitArg(gameRest); arg1 != "" {
			if _, dateErr := time.ParseInLocation("2006-01-02", arg1, shanghaiLoc); dateErr != nil {
				useLOLDetail = true
			}
		}
	}

	if useLOLDetail {
		return enrichLOLOutcome(ctx, d, inv, gameRest)
	}

	resp, err := handleEsportsMatches(ctx, d, inv, esportsQuery{game: game, rest: gameRest})
	if err != nil {
		return nil, err
	}
	return ShortCircuitOutcome{Response: resp}, nil
}

func enrichLOLOutcome(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (EnrichOutcome, error) {
	parts, sr, err := enrichLOL(ctx, d, inv, rest)
	if err != nil {
		return nil, err
	}
	if sr != nil {
		return ShortCircuitOutcome{Response: sr}, nil
	}
	empty := ""
	delta := PromptDelta{
		MsgOverride:  &empty,
		ConsumedTags: []string{"gaming", "last", "news", "detail", "grade"},
		Parts:        parts,
	}
	var kv store.KVStore
	if d != nil {
		kv = d.KV
	}
	if custom, err := getOptionalKV(ctx, kv, store.TagKey("lol")); err != nil {
		return nil, err
	} else if strings.TrimSpace(custom) != "" {
		delta.ExtraTags = dsl.TagSetFromBare("lol")
	} else {
		delta.InlineInstructions = []string{i18n.Pick(ctx,
			"你是专业的英雄联盟赛事数据分析师。请结合下方对战明细数据，从阵容节奏、对线优劣、关键团战节点与选手表现做简洁专业的中文复盘，使用清晰分点列表，不要输出 Markdown 表格。",
			"You are a professional League of Legends esports analyst. Provide a concise English post-match breakdown of draft tempo, laning phase, decisive teamfights, and player performance using clean bullet points without Markdown tables.",
		)}
		delta.ConsumedTags = append(delta.ConsumedTags, "lol")
	}
	return ContinueOutcome{Delta: delta}, nil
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
	loc := i18n.FromContext(ctx)
	q, err := parseLOLQueryLocale(loc, rest, d.now())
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
		if len(gaming) == 0 {
			return nil, textResp(i18n.ByLocale(loc, "📭 当前暂无进行中的 LOL 赛事", "📭 No active LOL tournaments right now")), nil
		}
		lines := make([]string, len(gaming))
		for i, g := range gaming {
			lines[i] = fmt.Sprintf("%s %s ~ %s", g.GameName, g.SDate, g.EDate)
		}
		return nil, textResp(strings.Join(lines, "\n")), nil
	}

	perGame := make([][]lolMatch, len(gaming))
	errs := make([]error, len(gaming))
	grp, grpCtx := errgroup.WithContext(ctx)
	grp.SetLimit(4)
	for i, g := range gaming {
		grp.Go(func() error {
			u := fmt.Sprintf("https://lpl.qq.com/web201612/data/LOL_MATCH2_MATCH_HOMEPAGE_BMATCH_LIST_%s.js", url.PathEscape(g.GameID))
			out, fetchErr := fetchJSON[struct {
				Msg []lolMatch `json:"msg"`
			}](grpCtx, d.http(), http.MethodGet, u, nil, nil, maxEnrichRespBytes)
			errs[i] = fetchErr
			if fetchErr == nil {
				perGame[i] = out.Msg
			}
			return nil
		})
	}
	_ = grp.Wait()

	var matches []lolMatch
	var firstErr error
	anyOK := false
	for i, list := range perGame {
		if errs[i] != nil {
			if firstErr == nil {
				firstErr = errs[i]
			}
			continue
		}
		anyOK = true
		matches = append(matches, list...)
	}
	if len(gaming) > 0 && !anyOK && firstErr != nil {
		return nil, nil, firstErr
	}

	selected := selectLOLMatches(matches, q)
	if q.Filter == "all" {
		if len(selected) == 0 {
			return nil, textResp(i18n.ByLocale(loc, "📭 当日暂无 LOL 赛程", "📭 No LOL matches scheduled for that date")), nil
		}
		lines := make([]string, len(selected))
		for i, mt := range selected {
			lines[i] = formatLOLMatch(mt)
		}
		return nil, textResp(strings.Join(lines, "\n")), nil
	}
	if len(selected) == 0 {
		return nil, nil, model.ErrMissing(i18n.ByLocaleF(loc, "未找到匹配的 LOL 赛程：%s", "No matching LOL match found: %s", q.Filter))
	}
	last := selected[0]

	if inv.Tags.Has("last") {
		return nil, textResp(formatLOLMatch(last)), nil
	}

	if inv.Tags.Has("news") {
		rawNews, err := fetchText(ctx, d.http(), fmt.Sprintf("https://lpl.qq.com/web201612/data/LOL_MATCH_DETAIL_%s.js", url.PathEscape(last.BMatchID)), nil)
		if err != nil {
			return nil, nil, err
		}
		titles, err := decodeLOLNewsTitlesLocale(loc, rawNews)
		if err != nil {
			return nil, nil, err
		}
		return nil, textResp(strings.Join(titles, "\n")), nil
	}

	var auth string
	if d != nil {
		auth = strings.TrimSpace(d.LOLAPIToken)
	}
	if auth == "" && d != nil && d.KV != nil {
		val, ok, kvErr := d.KV.Get(ctx, store.Key("$lol"))
		if kvErr != nil {
			return nil, nil, kvErr
		}
		if ok {
			auth = strings.TrimSpace(val)
		}
	}
	if auth == "" {
		return nil, nil, model.ErrDenied(i18n.ByLocale(loc, "未配置 LOL 数据接口授权（LOL_API_TOKEN 或 $lol）", "LOL match API token is not configured (LOL_API_TOKEN)"))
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

var (
	xkcdBaseURL   = "https://xkcd.com"
	xkcdRandomURL = "https://c.xkcd.com/random/comic"
)

func enrichXKCD(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) ([]model.Part, string, model.Response, error) {
	first, restAfterFirst := splitArg(rest)
	var comic string
	tail := strings.TrimSpace(rest)
	if !inv.Tags.Has("random") && isASCIIAlnumDigitsOnly(first) {
		comic = first
		tail = restAfterFirst
	}

	target := xkcdBaseURL
	if inv.Tags.Has("random") {
		target = xkcdRandomURL
	} else if comic != "" {
		target = strings.TrimRight(xkcdBaseURL, "/") + "/" + url.PathEscape(comic)
	}

	var imgURL string
	var ok bool
	err := fetchStream(ctx, d.http(), http.MethodGet, target, nil, nil, maxEnrichRespBytes, func(_ *http.Response, body io.Reader) error {
		imgURL, ok = dsl.ExtractOGImage(body)
		return nil
	})
	if err != nil {
		return nil, "", nil, err
	}
	if !ok {
		return nil, "", nil, model.ErrServiceUnavailable(i18n.Pick(ctx, "未获取到 xkcd 漫画图片", "Failed to extract xkcd comic image"))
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

	var ua string
	var featureCheerio string
	if d != nil && d.KV != nil {
		var uaErr error
		ua, _, uaErr = d.KV.Get(ctx, store.Key("$user-agent"))
		if uaErr != nil {
			slog.WarnContext(ctx, "load $user-agent failed", "err", uaErr)
		}
		var hasCheerio bool
		var chErr error
		featureCheerio, hasCheerio, chErr = d.KV.HGet(ctx, store.PrefKey(inv.QQ, inv.Group), "cheerio")
		if chErr != nil {
			slog.WarnContext(ctx, "load cheerio feature failed", "qq", inv.QQ, "err", chErr)
		} else if !hasCheerio && inv.Group != "" {
			featureCheerio, _, chErr = d.KV.HGet(ctx, store.PrefGlobalKey(inv.QQ), "cheerio")
			if chErr != nil {
				slog.WarnContext(ctx, "load global cheerio feature failed", "qq", inv.QQ, "err", chErr)
			}
		}
	}
	useCheerio := featureCheerio == "true" || inv.Tags.Has("cheerio")

	var memosHost string
	if d != nil && d.Memos != nil && d.Memos.Configured() {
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

			var linkHeaders map[string]string
			if ua != "" {
				linkHeaders = map[string]string{"User-Agent": ua}
			}
			return fetchStream(linkCtx, d.publicHTTP(), http.MethodGet, rawLink, nil, linkHeaders, maxEnrichRespBytes, func(resp *http.Response, body io.Reader) error {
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
					extracted, err := dsl.ExtractElementTextByID(body, "js_content")
					if err != nil {
						return err
					}
					text = extracted
				case parsed.Hostname() == "tc39.es":
					mode = "compact_html"
					extracted, err := dsl.ExtractCompactText(body)
					if err != nil {
						return err
					}
					text = extracted
				case useCheerio:
					mode = "cheerio_text"
					extracted, err := dsl.ExtractText(body)
					if err != nil {
						return err
					}
					text = extracted
				default:
					bodyBytes, err := io.ReadAll(io.LimitReader(body, maxRawLinkBytes))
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
	data, err := fetchBytes(ctx, client, targetURL, headers)
	if err != nil {
		return "", err
	}
	return string(data), nil
}
