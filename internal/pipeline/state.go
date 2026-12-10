package pipeline

import (
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"maps"
	"strconv"
	"strings"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/provider"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel/attribute"
)

func (p *Pipeline) resolveVersus(
	ctx context.Context,
	primary provider.Target,
	tags *dsl.TagSet,
	instructions []string,
) ([]provider.Target, provider.Target, error) {
	versusTargets, err := p.resolveVersusTargets(ctx, primary, tags.Values("vs"))
	if err != nil {
		return nil, nil, err
	}
	if len(versusTargets) == 0 {
		return nil, nil, nil
	}

	loc := i18n.FromContext(ctx)
	for _, t := range versusTargets {
		if _, err := validateTarget(loc, t, instructions); err != nil {
			return nil, nil, err
		}
	}

	var judgeTarget provider.Target
	if rawJudge, ok := tags.First("judge"); ok && strings.TrimSpace(rawJudge) != "" {
		jt, jErr := p.resolveTargetSpec(ctx, rawJudge)
		if jErr != nil {
			return nil, nil, jErr
		}
		if _, isJev := jt.(provider.JevTarget); isJev {
			return nil, nil, model.ErrBadInput(i18n.Pick(ctx, "裁判模型不支持决策模型（jev）", "Judge model cannot be a decision model (jev)"))
		}
		judgeTarget = jt
	}
	return versusTargets, judgeTarget, nil
}

func (p *Pipeline) resolveTargetSpec(ctx context.Context, spec string) (provider.Target, error) {
	cleaned := strings.TrimPrefix(strings.TrimSpace(spec), "/")
	if cleaned == "" {
		return nil, model.ErrBadInput(i18n.Pick(ctx, "模型配置为空，请检查 set 别名设置", "Empty model configuration; check your set alias settings"))
	}
	if strings.Contains(cleaned, "/") {
		return provider.ParseTargetLocale(cleaned, i18n.FromContext(ctx))
	}
	resolved, _, err := p.resolveChain(ctx, []string{cleaned})
	if err != nil {
		return nil, err
	}
	return provider.ParseTargetLocale(resolved, i18n.FromContext(ctx))
}

func localizeParseError(loc i18n.Locale, err error) error {
	if pe, ok := errors.AsType[*dsl.ParseError](err); ok {
		switch pe.Code {
		case dsl.ErrContextFormat:
			return model.ErrBadInput(i18n.ByLocaleKey(loc, i18n.KeyDSLContextFormat))
		case dsl.ErrContextRange:
			return model.ErrBadInput(i18n.ByLocaleKey(loc, i18n.KeyDSLContextRange))
		}
	}
	return err
}

func peekRawHeaderLocale(msg string) (i18n.Locale, bool) {
	if msg == "" {
		return "", false
	}
	head := msg
	if idx := strings.IndexAny(head, " \t\r\n"); idx >= 0 {
		head = head[:idx]
	}
	if head == "" || (head[0] != '/' && head[0] != '#' && head[0] != '>' && head[0] != '<') {
		return "", false
	}
	hashIdx := strings.IndexByte(head, '#')
	if hashIdx < 0 {
		return "", false
	}
	tagsPart := head[hashIdx+1:]
	if ltIdx := strings.IndexAny(tagsPart, "<>"); ltIdx >= 0 {
		tagsPart = tagsPart[:ltIdx]
	}
	var tagLoc, langLoc i18n.Locale
	var hasTagLoc, hasLangLoc bool
	for seg := range strings.SplitSeq(tagsPart, "#") {
		switch seg {
		case "zh":
			tagLoc, hasTagLoc = i18n.Zh, true
		case "en":
			tagLoc, hasTagLoc = i18n.En, true
		default:
			if k, v, ok := strings.Cut(seg, ":"); ok && k == "lang" {
				if loc, parsed := i18n.ParseLocale(v); parsed {
					langLoc, hasLangLoc = loc, true
				}
			}
		}
	}
	if hasTagLoc {
		return tagLoc, true
	}
	if hasLangLoc {
		return langLoc, true
	}
	return "", false
}

func (p *Pipeline) resolveLocaleForRawRequest(ctx context.Context, req model.Request) i18n.Locale {
	if loc, ok := peekRawHeaderLocale(req.Msg); ok {
		return loc
	}
	prefs := &prefLoader{kv: p.kv, qq: req.QQ, group: req.Group}
	loc, err := resolveLocaleFromPrefs(ctx, prefs)
	if err != nil {
		return i18n.Zh
	}
	return loc
}

func (p *Pipeline) resolveVersusTargets(ctx context.Context, primary provider.Target, rawSpecs []string) ([]provider.Target, error) {
	if len(rawSpecs) == 0 {
		return nil, nil
	}
	seen := map[string]struct{}{primary.RawSpec(): {}}
	var out []provider.Target
	for _, spec := range rawSpecs {
		if len(out) >= 3 {
			break
		}
		if strings.TrimSpace(spec) == "" {
			continue
		}
		t, err := p.resolveTargetSpec(ctx, spec)
		if err != nil {
			return nil, err
		}
		if _, dup := seen[t.RawSpec()]; dup {
			continue
		}
		seen[t.RawSpec()] = struct{}{}
		out = append(out, t)
	}
	return out, nil
}

type prefLoader struct {
	kv     store.KVReader
	qq     string
	group  string
	loaded bool
	vals   map[string]string
}

func (l *prefLoader) get(ctx context.Context, field string) (string, error) {
	if l == nil || l.kv == nil {
		return "", nil
	}
	if !l.loaded {
		merged := make(map[string]string)
		if l.group != "" {
			global, err := l.kv.HGetAll(ctx, store.PrefGlobalKey(l.qq))
			if err != nil {
				return "", err
			}
			maps.Copy(merged, global)
		}
		scoped, err := l.kv.HGetAll(ctx, store.PrefKey(l.qq, l.group))
		if err != nil {
			return "", err
		}
		maps.Copy(merged, scoped)
		l.vals = merged
		l.loaded = true
	}
	return l.vals[field], nil
}

func resolveLocale(ctx context.Context, inv dsl.Invocation, prefs *prefLoader) (i18n.Locale, error) {
	var tagLoc i18n.Locale
	var hasTagLoc bool
	for _, tag := range inv.Tags.BareKeys() {
		switch tag {
		case "zh":
			tagLoc, hasTagLoc = i18n.Zh, true
		case "en":
			tagLoc, hasTagLoc = i18n.En, true
		}
	}
	if hasTagLoc {
		return tagLoc, nil
	}
	if raw, ok := inv.Tags.First("lang"); ok {
		if loc, parsed := i18n.ParseLocale(raw); parsed {
			return loc, nil
		}
	}
	return resolveLocaleFromPrefs(ctx, prefs)
}

func resolveLocaleFromPrefs(ctx context.Context, prefs *prefLoader) (i18n.Locale, error) {
	rawPref, err := prefs.get(ctx, "lang")
	if err != nil {
		return i18n.Zh, err
	}
	if loc, ok := i18n.ParseLocale(rawPref); ok {
		return loc, nil
	}
	return i18n.Zh, nil
}

func (p *Pipeline) findTagRoute(ctx context.Context, tags *dsl.TagSet) (string, error) {
	if p.kv == nil {
		return "", nil
	}
	var candidateTags []string
	var keys []store.ScalarKey
	for _, tag := range tags.BareKeys() {
		if tag == "" || tag == "zh" || tag == "en" {
			continue
		}
		candidateTags = append(candidateTags, tag)
		keys = append(keys, store.AliasKey("#"+tag))
	}
	if len(keys) == 0 {
		return "", nil
	}
	_, found, err := p.kv.MGet(ctx, keys...)
	if err != nil {
		return "", err
	}
	for i, ok := range found {
		if ok {
			return "#" + candidateTags[i], nil
		}
	}
	return "", nil
}

func (p *Pipeline) resolveChain(ctx context.Context, start []string) (name string, chain []string, err error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.resolve_chain")
	defer func() {
		span.SetAttributes(
			attribute.Int("rachibot.chain_depth", len(chain)),
			attribute.String("rachibot.resolved_model", name),
		)
		telemetry.EndSpan(span, err)
	}()
	if p.kv == nil && len(start) > 0 && !strings.Contains(strings.TrimPrefix(strings.TrimSpace(start[len(start)-1]), "/"), "/") {
		return "", nil, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置存储服务（Redis/KV）", "Storage backend (Redis/KV) is not configured"))
	}
	return store.ResolveAliasChain(ctx, p.kv, start, maxContextLength)
}

func (p *Pipeline) loadContext(ctx context.Context, inv dsl.Invocation, prefs *prefLoader, forceInspect bool) (out []model.Message, explicitLen int, hasExplicitLen bool, err error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.load_context")
	defer func() {
		span.SetAttributes(attribute.Int("rachibot.context_messages", len(out)))
		telemetry.EndSpan(span, err)
	}()

	out = []model.Message{}
	hasExplicit := forceInspect || inv.Context.Enabled() || inv.Tags.Has("context")
	if !hasExplicit {
		featCtx, err := prefs.get(ctx, "context")
		if err != nil {
			return nil, 0, false, err
		}
		if featCtx != "true" {
			return out, 0, false, nil
		}
	}

	var length int
	if n, ok := inv.Context.Length(); ok {
		length = n
		explicitLen = n
		hasExplicitLen = true
	} else if v, ok := inv.Tags.First("context"); ok {
		parsed, convErr := strconv.Atoi(strings.TrimSpace(v))
		if convErr != nil {
			return nil, 0, false, model.ErrBadInput(i18n.T(ctx, i18n.KeyDSLContextFormat))
		}
		if parsed < 0 || parsed > maxContextLength {
			return nil, 0, false, model.ErrBadInput(i18n.T(ctx, i18n.KeyDSLContextRange))
		}
		length = parsed
		explicitLen = parsed
		hasExplicitLen = true
	} else {
		featLen, err := prefs.get(ctx, "length")
		if err != nil {
			return nil, 0, false, err
		}
		length, _ = parseContextLength(featLen, defaultContext)
	}

	if length <= 0 || p.kv == nil {
		return out, explicitLen, hasExplicitLen, nil
	}

	rawItems, err := p.kv.LRange(ctx, store.ContextKey(inv.QQ, inv.Group), -int64(length), -1)
	if err != nil {
		return nil, 0, false, err
	}
	for _, item := range rawItems {
		var turn []model.Message
		if err := json.Unmarshal([]byte(item), &turn); err != nil {
			slog.WarnContext(ctx, "skip corrupt context entry", "qq", inv.QQ, "group", inv.Group, "err", err)
			continue
		}
		out = append(out, turn...)
	}
	return out, explicitLen, hasExplicitLen, nil
}

func (p *Pipeline) loadInstructions(
	ctx context.Context,
	tags *dsl.TagSet,
	consumedTags []string,
) (instructions []string, err error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.load_instructions")
	defer func() {
		span.SetAttributes(attribute.Int("rachibot.instructions_count", len(instructions)))
		telemetry.EndSpan(span, err)
	}()

	activeTags, keys := planInstructionTags(tags, consumedTags)
	if len(keys) == 0 {
		return nil, nil
	}
	if p.kv == nil {
		return nil, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置存储服务（Redis/KV）", "Storage backend (Redis/KV) is not configured"))
	}

	vals, found, err := p.kv.MGet(ctx, keys...)
	if err != nil {
		return nil, err
	}
	instructions = make([]string, 0, len(keys))
	for i, tag := range activeTags {
		if !found[i] {
			return nil, model.ErrMissing(i18n.PickF(ctx, "未找到提示词标签 #%s，可用 /x set #%s <提示词内容> 设置", "Prompt tag #%s not found; set it with /x set #%s <prompt>", tag, tag))
		}
		instructions = append(instructions, vals[i])
	}
	return instructions, nil
}

func (p *Pipeline) inspectContext(ctx context.Context, inv dsl.Invocation, prefs *prefLoader) (model.Response, string, error) {
	convContext, _, _, err := p.loadContext(ctx, inv, prefs, true)
	if err != nil {
		return nil, "error", err
	}
	if inv.Tags.Has("raw") {
		return model.JSONResponse{Value: convContext}, "builtin", nil
	}
	if len(convContext) == 0 {
		return textResp(i18n.T(ctx, i18n.KeyContextEmpty)), "builtin", nil
	}
	return textResp(formatContextSummary(convContext)), "builtin", nil
}
