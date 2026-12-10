package command

import (
	"context"
	"encoding/json"
	"fmt"
	"maps"
	"net/url"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel/trace"
)

func handleMemo(ctx context.Context, d *Deps, inv dsl.Invocation, content string) (model.Response, error) {
	if d == nil || d.Memos == nil || !d.Memos.Configured() {
		return nil, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置 Memos 服务", "Memos service is not configured"))
	}
	if content == "" && inv.Ref != "" {
		if name, isMemoURL := parseMemoRefPath(inv.Ref, d.Memos.BaseURL()); isMemoURL {
			return pollMemoURL(ctx, d, inv, name)
		}
	}
	content, err := mustNonEmptyArgCtx(ctx, content, inv.Ref,
		"/x memo <内容>（或回复消息/Memos 链接发 /x memo）", "/x memo 明天记得更新依赖",
		"/x memo <text> (or reply to a message / Memos link)", "/x memo Upgrade Go dependencies",
	)
	if err != nil {
		return nil, err
	}
	name, err := d.Memos.Create(ctx, content)
	if err != nil {
		return nil, err
	}
	return textResp(d.Memos.MemoURL(name)), nil
}

func parseMemoRefPath(rawRef, baseURL string) (string, bool) {
	memosBase, baseErr := url.Parse(strings.TrimSpace(baseURL))
	if baseErr != nil || memosBase.Hostname() == "" {
		return "", false
	}
	if name, ok := matchMemoURL(strings.TrimSpace(rawRef), memosBase.Hostname()); ok {
		return name, true
	}
	for _, candidate := range dsl.ExtractURLs(rawRef, "") {
		if name, ok := matchMemoURL(candidate, memosBase.Hostname()); ok {
			return name, true
		}
	}
	return "", false
}

func matchMemoURL(rawURL, memosHost string) (string, bool) {
	link, err := url.Parse(strings.TrimSpace(rawURL))
	if err != nil || link.Hostname() == "" || !strings.EqualFold(link.Hostname(), memosHost) {
		return "", false
	}
	trimmed := strings.Trim(link.Path, "/")
	rest, ok := strings.CutPrefix(trimmed, "memos/")
	if !ok || rest == "" || rest == "." || rest == ".." || strings.Contains(rest, "/") {
		return "", false
	}
	return "memos/" + rest, true
}

func handleListModels(ctx context.Context, d *Deps, inv dsl.Invocation, filter string) (model.Response, error) {
	lowerFilter := strings.ToLower(strings.TrimSpace(filter))
	if inv.Tags.Has("gemini") {
		if d == nil || d.GoogleAPIKey == "" {
			return nil, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置 Gemini 服务（缺少 API Key）", "Gemini service not configured (missing API key)"))
		}
		bodyBytes, err := fetchBytes(ctx, d.http(),
			"https://generativelanguage.googleapis.com/v1beta/models?pageSize=100",
			map[string]string{"x-goog-api-key": d.GoogleAPIKey},
		)
		if err != nil {
			return nil, err
		}
		if inv.Tags.Has("raw") {
			var raw any
			if err := json.Unmarshal(bodyBytes, &raw); err != nil {
				return nil, err
			}
			return jsonResp(raw), nil
		}
		var out struct {
			Models []struct {
				Name string `json:"name"`
			} `json:"models"`
		}
		if err := json.Unmarshal(bodyBytes, &out); err != nil {
			return nil, err
		}
		var lines []string
		for _, gm := range out.Models {
			id := strings.TrimPrefix(gm.Name, "models/")
			if lowerFilter == "" || strings.Contains(strings.ToLower(id), lowerFilter) {
				lines = append(lines, id)
			}
		}
		if len(lines) == 0 {
			return textResp(i18n.Pick(ctx, "📭 未找到匹配的模型", "📭 No matching models found")), nil
		}
		return textResp(strings.Join(lines, "\n")), nil
	}

	if d == nil || d.OpenRouter == nil {
		return nil, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置 OpenRouter 服务（缺少 API Key）", "OpenRouter service not configured (missing API key)"))
	}
	models, err := d.OpenRouter.ListModels(ctx)
	if err != nil {
		return nil, err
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
		if lowerFilter != "" && !strings.Contains(strings.ToLower(mod.ID), lowerFilter) {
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
	if len(lines) == 0 {
		return textResp(i18n.Pick(ctx, "📭 未找到匹配的模型", "📭 No matching models found")), nil
	}
	return textResp(strings.Join(lines, "\n")), nil
}

func handleUsage(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	if err := requireKV(ctx, d); err != nil {
		return nil, err
	}
	fields, err := d.KV.HGetAll(ctx, store.UsageKey(inv.QQ, inv.Group))
	if err != nil {
		return nil, err
	}
	raw := fields["last"]
	if raw == "" {
		return nil, model.ErrMissing(i18n.Pick(ctx, "当前会话还没有用量记录（请先发起一次模型对话）", "No usage recorded in this session yet (send a model prompt first)"))
	}
	dec := json.NewDecoder(strings.NewReader(raw))
	dec.UseNumber()
	var m map[string]any
	if err := dec.Decode(&m); err != nil {
		return nil, err
	}
	if m == nil {
		m = make(map[string]any)
	}
	if inv.Tags.Has("raw") {
		if totalCalls := fields["total_calls"]; totalCalls != "" {
			m["totalCalls"] = totalCalls
		}
		if totalIn := fields["total_in"]; totalIn != "" {
			m["totalIn"] = totalIn
		}
		if totalOut := fields["total_out"]; totalOut != "" {
			m["totalOut"] = totalOut
		}
		return jsonResp(m), nil
	}
	keys := slices.Sorted(maps.Keys(m))
	lines := make([]string, 0, len(keys)+1)
	for _, k := range keys {
		lines = append(lines, fmt.Sprintf("%s: %v", k, m[k]))
	}
	if totalCalls, ok := fields["total_calls"]; ok && totalCalls != "" {
		inTot := fields["total_in"]
		if inTot == "" {
			inTot = "0"
		}
		outTot := fields["total_out"]
		if outTot == "" {
			outTot = "0"
		}
		lines = append(lines, i18n.PickF(ctx,
			"累计: %s 次调用 · 输入 %s / 输出 %s tokens",
			"Total: %s calls · %s in / %s out tokens",
			totalCalls, inTot, outTot,
		))
	}
	if len(lines) == 0 {
		return textResp(i18n.Pick(ctx, "📭 当前暂无用量字段", "📭 No usage fields available")), nil
	}
	return textResp(strings.Join(lines, "\n")), nil
}

func handleCredits(ctx context.Context, d *Deps, _ dsl.Invocation) (model.Response, error) {
	if d == nil || d.OpenRouter == nil {
		return nil, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置 OpenRouter 服务（缺少 API Key）", "OpenRouter service not configured (missing API key)"))
	}
	totalCredits, totalUsage, err := d.OpenRouter.GetCredits(ctx)
	if err != nil {
		return nil, err
	}
	return textResp(strings.Join([]string{
		fmt.Sprintf("💰 $%.2f", totalCredits),
		fmt.Sprintf("💸 $%.2f", totalUsage),
		fmt.Sprintf("🤑 $%.2f", totalCredits-totalUsage),
	}, "\n")), nil
}

func handleAliyunBalance(ctx context.Context, d *Deps, _ dsl.Invocation) (model.Response, error) {
	spanCtx, balSpan := commandTracer.Start(ctx, "aliyun.query_balance", trace.WithSpanKind(trace.SpanKindClient))
	var (
		bal string
		err error
	)
	if d != nil && d.BalanceFn != nil {
		bal, err = d.BalanceFn()
	} else {
		var creds aliyunCredentials
		if d != nil {
			creds = aliyunCredentials{
				accessKeyID:     d.AliyunAccessKeyID,
				accessKeySecret: d.AliyunAccessKeySecret,
				securityToken:   d.AliyunSecurityToken,
			}
		}
		bal, err = queryAliyunBalance(spanCtx, d.http(), creds, d.now())
	}
	telemetry.EndSpan(balSpan, err)
	if err != nil {
		return nil, err
	}
	return textResp(bal), nil
}

func handleMemoPoll(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	if d == nil || d.Memos == nil || !d.Memos.Configured() {
		return nil, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置 Memos 服务", "Memos service is not configured"))
	}
	name, ok := parseMemoRefPath(inv.Ref, d.Memos.BaseURL())
	if !ok {
		return nil, usageErrorCtx(ctx,
			"回复一条 Memos 链接发送 /xm（或 /x#now m 立即拉取）", "/xm",
			"Reply to a Memos link with /xm (or /x#now m to fetch immediately)", "/xm",
		)
	}
	return pollMemoURL(ctx, d, inv, name)
}

func pollMemoURL(ctx context.Context, d *Deps, inv dsl.Invocation, name string) (model.Response, error) {
	deadline := d.now().Add(90 * time.Second)
	var content string
	for d.now().Before(deadline) {
		raw, err := d.Memos.GetContent(ctx, name)
		if err != nil {
			return nil, err
		}
		content = strings.TrimSpace(raw)
		if inv.Tags.Has("now") || (content != "少女祈祷中..." && content != "Thinking... (pending)") {
			break
		}
		timer := time.NewTimer(3 * time.Second)
		select {
		case <-ctx.Done():
			timer.Stop()
			return nil, ctx.Err()
		case <-timer.C:
		}
	}
	return textResp(content), nil
}
