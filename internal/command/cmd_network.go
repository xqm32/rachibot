package command

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/netip"
	"net/url"
	"strings"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/ui"
)

var (
	ipAPIBaseURL        = "http://ip-api.com/json"
	ipZXIncURL          = "https://ip.zxinc.org/api.php"
	dnsGoogleResolveURL = "https://dns.google/resolve"
)

func parseIPCmd(_ dsl.Invocation, rest string) (string, bool) {
	fields := strings.Fields(rest)
	switch len(fields) {
	case 0:
		return "", true
	case 1:
		raw := fields[0]
		if _, err := netip.ParseAddr(raw); err == nil || looksLikeIPAttempt(raw) {
			return raw, true
		}
		return "", false
	default:
		return "", false
	}
}

func looksLikeIPAttempt(s string) bool {
	if s == "" {
		return false
	}
	hasSep := false
	for i := range len(s) {
		c := s[i]
		switch {
		case c >= '0' && c <= '9', c >= 'a' && c <= 'f', c >= 'A' && c <= 'F':
		case c == '.', c == ':':
			hasSep = true
		default:
			return false
		}
	}
	return hasSep
}

func parseResolveCmd(_ dsl.Invocation, rest string) (string, bool) {
	fields := strings.Fields(rest)
	switch len(fields) {
	case 0:
		return "", true
	case 1:
		host := extractResolveHost(fields[0])
		if host == "" {
			return "", false
		}
		return host, true
	default:
		return "", false
	}
}

func extractResolveHost(raw string) string {
	host := raw
	if strings.Contains(raw, "://") {
		parsed, err := url.Parse(raw)
		if err != nil || parsed.Hostname() == "" {
			return ""
		}
		host = parsed.Hostname()
	}
	if host == "" || strings.ContainsAny(host, "/?#\\") {
		return ""
	}
	trimmed := strings.TrimSuffix(host, ".")
	if !strings.Contains(trimmed, ".") || strings.HasPrefix(trimmed, ".") || strings.Contains(trimmed, "..") {
		return ""
	}
	return host
}

func handleIP(ctx context.Context, d *Deps, inv dsl.Invocation, host string) (model.Response, error) {
	addr, err := netip.ParseAddr(strings.TrimSpace(host))
	if err != nil {
		return nil, usageErrorCtx(ctx,
			"/x ip <IPv4/IPv6 地址>（加 #z 使用国内库）", "/x ip 1.1.1.1",
			"/x ip <IPv4/IPv6> (add #z for CN DB)", "/x ip 1.1.1.1",
		)
	}
	target := addr.String()

	if inv.Tags != nil && inv.Tags.Has("z") {
		out, err := fetchJSON[struct {
			Data struct {
				Location string `json:"location"`
			} `json:"data"`
		}](ctx, d.http(), http.MethodGet, ipZXIncURL+"?type=json&ip="+url.QueryEscape(target), nil, nil, maxShortRespBytes)
		if err != nil {
			return nil, err
		}
		locText := strings.TrimSpace(out.Data.Location)
		if locText == "" {
			return nil, model.ErrMissing(i18n.PickF(ctx, "未查到 %s 的归属地信息", "No location found for %s", target))
		}
		return textResp(locText), nil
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
	}](ctx, d.http(), http.MethodGet, ipAPIBaseURL+"/"+url.PathEscape(target), nil, nil, maxShortRespBytes)
	if err != nil {
		return nil, err
	}
	if ip.Status != "success" {
		msg := ip.Message
		if msg == "" {
			msg = i18n.Pick(ctx, "IP 归属地查询失败", "IP lookup failed")
		}
		return nil, model.ErrBadInput(msg)
	}
	locParts := []string{
		ipWithCode(ip.Country, ip.CountryCd),
		ipWithCode(ip.RegionName, ip.Region),
		strings.TrimSpace(strings.TrimSpace(ip.City + " " + ip.Zip)),
	}
	lines := []string{
		"🧭 " + ip.Query,
		"🌍 " + ui.Meta(locParts...),
	}
	if ip.Timezone != "" {
		lines = append(lines, "🕰️ "+ip.Timezone)
	}
	if netLine := ui.Meta(ip.ISP, ip.Org); netLine != "" {
		lines = append(lines, "📡 "+netLine)
	}
	if ip.AS != "" {
		lines = append(lines, "🪪 "+ip.AS)
	}
	lines = append(lines, fmt.Sprintf("📍 https://maps.google.com/?q=%v,%v", ip.Lat, ip.Lon))
	return textResp(strings.Join(lines, "\n")), nil
}

func ipWithCode(name, code string) string {
	switch {
	case name != "" && code != "":
		return fmt.Sprintf("%s (%s)", name, code)
	case name != "":
		return name
	default:
		return code
	}
}

func handleResolve(ctx context.Context, d *Deps, inv dsl.Invocation, host string) (model.Response, error) {
	if strings.TrimSpace(host) == "" {
		return nil, usageErrorCtx(ctx,
			"/x resolve <域名或URL>", "/x resolve example.com",
			"/x resolve <domain or URL>", "/x resolve example.com",
		)
	}

	bodyBytes, err := fetchBytes(ctx, d.http(),
		dnsGoogleResolveURL+"?name="+url.QueryEscape(host), nil,
	)
	if err != nil {
		return nil, err
	}
	if inv.Tags != nil && inv.Tags.Has("raw") {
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
		if data.Comment != "" {
			return nil, model.ErrMissing(data.Comment)
		}
		msg := i18n.PickF(ctx, "未查到 %s 的 DNS 解析记录 (status %d)", "No DNS records found for %s (status %d)", host, data.Status)
		return nil, model.WrapDomainError(model.ErrNotFound, msg, errors.New(strings.TrimSpace(string(bodyBytes))))
	}
	lines := make([]string, len(data.Answer))
	for i, ans := range data.Answer {
		lines[i] = ans.Data
	}
	return textResp(strings.Join(lines, "\n")), nil
}
