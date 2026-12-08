package command

import (
	"context"
	"encoding/json"
	"fmt"
	"maps"
	"net/http"
	"net/url"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel/trace"
)

var (
	memoMsgRe    = regexp.MustCompile(`(?s)^memo\s+(.+)$`)
	listModelsRe = regexp.MustCompile(`(?s)^list models\s*(.*)$`)
)

func handleMemo(ctx context.Context, d *Deps, inv *dsl.Invocation) (model.Response, error) {
	content := inv.Ref
	if content == "" {
		m := memoMsgRe.FindStringSubmatch(inv.Msg)
		if m == nil {
			return model.Response{}, model.ErrBadInput("invalid memo command")
		}
		content = m[1]
	}
	name, err := d.Memos.Create(ctx, content)
	if err != nil {
		return model.Response{}, err
	}
	return textResp(d.Memos.MemoURL(name)), nil
}

func handleListModels(ctx context.Context, d *Deps, inv *dsl.Invocation) (model.Response, error) {
	m := listModelsRe.FindStringSubmatch(inv.Msg)
	if m == nil {
		return model.Response{}, model.ErrBadInput("invalid list models command")
	}
	filter := m[1]

	if inv.Tags.Has("gemini") {
		if d.GoogleAPIKey == "" {
			return model.Response{}, model.ErrDenied("GOOGLE_GENERATIVE_AI_API_KEY is not set")
		}
		bodyBytes, err := fetchBytes(ctx, d.http(), http.MethodGet,
			"https://generativelanguage.googleapis.com/v1beta/models?pageSize=100",
			nil, map[string]string{"x-goog-api-key": d.GoogleAPIKey}, maxShortRespBytes,
		)
		if err != nil {
			return model.Response{}, err
		}
		if inv.Tags.Has("raw") {
			var raw any
			if err := json.Unmarshal(bodyBytes, &raw); err != nil {
				return model.Response{}, err
			}
			return jsonResp(raw), nil
		}
		var out struct {
			Models []struct {
				Name string `json:"name"`
			} `json:"models"`
		}
		if err := json.Unmarshal(bodyBytes, &out); err != nil {
			return model.Response{}, err
		}
		var lines []string
		for _, gm := range out.Models {
			id := strings.TrimPrefix(gm.Name, "models/")
			if strings.Contains(id, filter) {
				lines = append(lines, id)
			}
		}
		return textResp(strings.Join(lines, "\n")), nil
	}

	if d.OpenRouter == nil {
		return model.Response{}, model.ErrServiceUnavailable("openrouter is not configured")
	}
	models, err := d.OpenRouter.ListModels(ctx)
	if err != nil {
		return model.Response{}, err
	}
	if inv.Tags.Has("raw") {
		rawList := make([]any, len(models))
		for i, mod := range models {
			rawList[i] = mod.Raw
		}
		return jsonResp(rawList), nil
	}
	formatPrice := func(raw string) string {
		f, err := strconv.ParseFloat(raw, 64)
		if err != nil {
			return raw
		}
		return fmt.Sprintf("%.3g", f*1_000_000)
	}
	var lines []string
	for _, mod := range models {
		if !strings.Contains(mod.ID, filter) {
			continue
		}
		if inv.Tags.Has("price") {
			lines = append(lines, strings.Join([]string{
				mod.ID,
				"🤔 $" + formatPrice(mod.PromptPrice) + "/M",
				"🤖 $" + formatPrice(mod.CompletionPrice) + "/M",
			}, "\n"))
		} else {
			lines = append(lines, mod.ID)
		}
	}
	return textResp(strings.Join(lines, "\n")), nil
}

func handleUsage(ctx context.Context, d *Deps, inv *dsl.Invocation) (model.Response, error) {
	raw, ok, err := d.KV.Get(ctx, store.UsageKey(inv.QQ, inv.Group))
	if err != nil {
		return model.Response{}, err
	}
	if !ok {
		return model.Response{}, model.ErrMissing("usage not found")
	}
	var m map[string]any
	if err := json.Unmarshal([]byte(raw), &m); err != nil {
		return model.Response{}, err
	}
	keys := slices.Sorted(maps.Keys(m))
	lines := make([]string, len(keys))
	for i, k := range keys {
		lines[i] = fmt.Sprintf("%s: %v", k, m[k])
	}
	return textResp(strings.Join(lines, "\n")), nil
}

func handleCredits(ctx context.Context, d *Deps) (model.Response, error) {
	if d.OpenRouter == nil {
		return model.Response{}, model.ErrServiceUnavailable("openrouter is not configured")
	}
	totalCredits, totalUsage, err := d.OpenRouter.GetCredits(ctx)
	if err != nil {
		return model.Response{}, err
	}
	return textResp(strings.Join([]string{
		fmt.Sprintf("💰 $%.2f", totalCredits),
		fmt.Sprintf("💸 $%.2f", totalUsage),
		fmt.Sprintf("🤑 $%.2f", totalCredits-totalUsage),
	}, "\n")), nil
}

func handleAliyunBalance(ctx context.Context, d *Deps, _ *dsl.Invocation) (model.Response, error) {
	fn := d.BalanceFn
	if fn == nil {
		fn = QueryAliyunBalance
	}
	_, balSpan := commandTracer.Start(ctx, "aliyun.query_balance", trace.WithSpanKind(trace.SpanKindClient))
	bal, err := fn()
	telemetry.EndSpan(balSpan, err)
	if err != nil {
		return model.Response{}, err
	}
	return textResp(bal), nil
}

func handleMemoPoll(ctx context.Context, d *Deps, inv *dsl.Invocation) (model.Response, error) {
	link, err := url.Parse(inv.Ref)
	memosBase, baseErr := url.Parse(d.Memos.BaseURL())
	if err != nil || baseErr != nil || !d.Memos.Configured() ||
		link.Hostname() != memosBase.Hostname() ||
		!strings.HasPrefix(link.Path, "/memos/") {
		return model.Response{}, model.ErrBadInput("invalid m command")
	}
	name := strings.TrimLeft(link.Path, "/")
	deadline := d.now().Add(90 * time.Second)
	var content string
	for d.now().Before(deadline) {
		raw, err := d.Memos.GetContent(ctx, name)
		if err != nil {
			return model.Response{}, err
		}
		content = strings.TrimSpace(raw)
		if inv.Tags.Has("now") || content != "少女祈祷中..." {
			break
		}
		timer := time.NewTimer(3 * time.Second)
		select {
		case <-ctx.Done():
			timer.Stop()
			return model.Response{}, ctx.Err()
		case <-timer.C:
		}
	}
	return textResp(content), nil
}
