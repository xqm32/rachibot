package command

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"net"
	"net/http"
	"net/url"
	"strings"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
)

func handleCompile(ctx context.Context, d *Deps, inv dsl.Invocation, source string) (model.Response, error) {
	if source == "" {
		return nil, usageError("/xcompile [#compiler:<id>] [#args:<参数>] <源代码>", "/x#compiler:g142 compile int main(){return 0;}")
	}

	compiler, ok := inv.Tags.First("compiler")
	if !ok || compiler == "" {
		val, found, err := d.KV.Get(ctx, store.Key("$compiler"))
		if err != nil {
			return nil, err
		}
		if found {
			compiler = val
		}
	}
	if compiler == "" {
		return nil, model.ErrMissing("未指定编译器（请加 #compiler:<id> 或用 /xset $compiler <id>）")
	}

	options := map[string]any{
		"compilerOptions": map[string]any{
			"executorRequest": true,
		},
	}
	if vals := inv.Tags.Values("args"); len(vals) > 0 {
		options["userArguments"] = strings.Join(vals, " ")
	} else {
		args, ok, err := d.KV.Get(ctx, store.Key("$args"))
		if err != nil {
			slog.WarnContext(ctx, "load default compiler args failed", "err", err)
		} else if ok && args != "" {
			options["userArguments"] = args
		}
	}

	payload, err := json.Marshal(map[string]any{
		"source":  source,
		"options": options,
	})
	if err != nil {
		return nil, err
	}
	bodyBytes, err := fetchBytes(ctx, d.http(), http.MethodPost,
		"https://godbolt.org/api/compiler/"+url.PathEscape(compiler)+"/compile",
		payload,
		map[string]string{"Content-Type": "application/json", "Accept": "application/json"},
	)
	if err != nil {
		return nil, err
	}
	if inv.Tags.Has("raw") {
		return textResp(string(bodyBytes)), nil
	}

	var data struct {
		Code   int `json:"code"`
		Stdout []struct {
			Text string `json:"text"`
		} `json:"stdout"`
		BuildResult struct {
			Stderr []struct {
				Text string `json:"text"`
			} `json:"stderr"`
		} `json:"buildResult"`
	}
	if err := json.Unmarshal(bodyBytes, &data); err != nil {
		return nil, err
	}
	if data.Code < 0 {
		errs := make([]string, len(data.BuildResult.Stderr))
		for i, e := range data.BuildResult.Stderr {
			errs[i] = e.Text
		}
		return nil, model.ErrUnprocessableEntity(model.StripANSI(strings.Join(errs, "\n")))
	}
	lines := make([]string, len(data.Stdout))
	for i, e := range data.Stdout {
		lines[i] = e.Text
	}
	return textResp(strings.Join(lines, "\n")), nil
}

func handleGuyu(ctx context.Context, d *Deps, _ dsl.Invocation) (model.Response, error) {
	headers := map[string]string{
		"Accept":               "application/vnd.github+json",
		"X-GitHub-Api-Version": "2022-11-28",
	}
	if d.GitHubToken != "" {
		headers["Authorization"] = "Bearer " + d.GitHubToken
	}
	pulls, err := fetchJSON[[]struct {
		Title   string `json:"title"`
		HTMLURL string `json:"html_url"`
	}](ctx, d.http(), http.MethodGet,
		"https://api.github.com/repos/genius-invokation/genius-invokation/pulls?state=all&sort=updated&direction=desc",
		nil, headers, maxShortRespBytes,
	)
	if err != nil {
		return nil, err
	}
	if len(pulls) == 0 {
		return nil, model.ErrMissing("暂无匹配的 Pull Request")
	}
	return textResp(pulls[0].Title + "\n" + pulls[0].HTMLURL), nil
}

func handleIP(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	host, _ := splitArg(rest)
	if net.ParseIP(host) == nil {
		return nil, usageError("/x.ip <IPv4/IPv6 地址>（加 #z 使用国内库）", "/x.ip 1.1.1.1")
	}

	if inv.Tags.Has("z") {
		out, err := fetchJSON[struct {
			Data struct {
				Location string `json:"location"`
			} `json:"data"`
		}](ctx, d.http(), http.MethodGet, "https://ip.zxinc.org/api.php?type=json&ip="+url.QueryEscape(host), nil, nil, maxShortRespBytes)
		if err != nil {
			return nil, err
		}
		return textResp(out.Data.Location), nil
	}

	ip, err := fetchJSON[struct {
		AS         string  `json:"as"`
		City       string  `json:"city"`
		Country    string  `json:"country"`
		CountryCd  string  `json:"countryCode"`
		ISP        string  `json:"isp"`
		Lat        float64 `json:"lat"`
		Lon        float64 `json:"lon"`
		Org        string  `json:"org"`
		Query      string  `json:"query"`
		Region     string  `json:"region"`
		RegionName string  `json:"regionName"`
		Status     string  `json:"status"`
		Timezone   string  `json:"timezone"`
		Zip        string  `json:"zip"`
		Message    string  `json:"message"`
	}](ctx, d.http(), http.MethodGet, "http://ip-api.com/json/"+url.PathEscape(host), nil, nil, maxShortRespBytes)
	if err != nil {
		return nil, err
	}
	if ip.Status != "success" {
		msg := ip.Message
		if msg == "" {
			msg = "IP 归属地查询失败"
		}
		return nil, model.ErrBadInput(msg)
	}
	return textResp(strings.Join([]string{
		"🧭 " + ip.Query,
		fmt.Sprintf("🌍 %s (%s) / %s (%s) / %s %s", ip.Country, ip.CountryCd, ip.RegionName, ip.Region, ip.City, ip.Zip),
		"🕰️ " + ip.Timezone,
		fmt.Sprintf("📡 %s | %s", ip.ISP, ip.Org),
		"🪪 " + ip.AS,
		fmt.Sprintf("📍 https://maps.google.com/?q=%v,%v", ip.Lat, ip.Lon),
	}, "\n")), nil
}

func handleResolve(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	name, _ := splitArg(rest)
	if name == "" {
		return nil, usageError("/x.resolve <域名或URL>", "/x.resolve example.com")
	}
	if parsed, err := url.Parse(name); err == nil && parsed.Hostname() != "" {
		name = parsed.Hostname()
	}

	bodyBytes, err := fetchBytes(ctx, d.http(), http.MethodGet,
		"https://dns.google/resolve?name="+url.QueryEscape(name), nil, nil,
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
	var data struct {
		Status int `json:"Status"`
		Answer []struct {
			Data string `json:"data"`
		} `json:"Answer"`
		Comment string `json:"Comment"`
	}
	if err := json.Unmarshal(bodyBytes, &data); err != nil {
		return nil, err
	}
	if len(data.Answer) == 0 {
		msg := data.Comment
		if msg == "" {
			msg = fmt.Sprintf("未查到 %s 的 DNS 解析记录 (status %d)", name, data.Status)
			return nil, model.WrapDomainError(model.ErrNotFound, msg, errors.New(strings.TrimSpace(string(bodyBytes))))
		}
		return nil, model.ErrMissing(msg)
	}
	lines := make([]string, len(data.Answer))
	for i, ans := range data.Answer {
		lines[i] = ans.Data
	}
	return textResp(strings.Join(lines, "\n")), nil
}
