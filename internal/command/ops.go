package command

import (
	"crypto/tls"
	"fmt"
	"net"
	"net/url"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/i18n"
)

type tlsCertInfo struct {
	Host        string
	Subject     string
	Issuer      string
	SANs        []string
	NotBefore   time.Time
	NotAfter    time.Time
	TLSVersion  uint16
	CipherSuite uint16
}

func parseTLSTarget(raw string) (host, addr string, ok bool) {
	s := strings.TrimSpace(raw)
	if s == "" {
		return "", "", false
	}
	if strings.Contains(s, "://") {
		u, err := url.Parse(s)
		if err != nil || u.User != nil || u.Host == "" {
			return "", "", false
		}
		host = u.Hostname()
		port := u.Port()
		if host == "" || strings.ContainsAny(host, " \t\r\n") {
			return "", "", false
		}
		if port == "" {
			port = "443"
		} else if !isValidTCPPort(port) {
			return "", "", false
		}
		return host, net.JoinHostPort(host, port), true
	}

	if slashIdx := strings.IndexByte(s, '/'); slashIdx >= 0 {
		s = s[:slashIdx]
	}
	if strings.Contains(s, "@") {
		return "", "", false
	}

	if h, p, err := net.SplitHostPort(s); err == nil {
		if h == "" || strings.ContainsAny(h, " \t\r\n") || !isValidTCPPort(p) {
			return "", "", false
		}
		return h, net.JoinHostPort(h, p), true
	}

	host = strings.Trim(s, "[]")
	if host == "" || strings.ContainsAny(host, " \t\r\n") {
		return "", "", false
	}
	// Reject bare IPv6 with trailing garbage or unbracketed host:badport.
	if strings.Count(host, ":") == 1 {
		return "", "", false
	}
	return host, net.JoinHostPort(host, "443"), true
}

func isValidTCPPort(raw string) bool {
	p, err := strconv.Atoi(raw)
	return err == nil && p >= 1 && p <= 65535
}

func formatTLSReportLocale(loc i18n.Locale, info tlsCertInfo, now time.Time) string {
	var status string
	if info.NotAfter.Before(now) {
		expiredDays := int(now.Sub(info.NotAfter).Hours() / 24)
		if expiredDays == 0 {
			status = i18n.ByLocale(loc, "❌ 已过期", "❌ Expired")
		} else {
			status = i18n.ByLocaleF(loc, "❌ 已过期 %d 天", "❌ Expired %d days ago", expiredDays)
		}
	} else {
		daysLeft := int(info.NotAfter.Sub(now).Hours() / 24)
		status = i18n.ByLocaleF(loc, "✅ 剩余 %d 天", "✅ %d days left", daysLeft)
		if daysLeft <= 14 {
			status = i18n.ByLocaleF(loc, "⚠️ 仅剩 %d 天", "⚠️ Only %d days left", daysLeft)
		}
	}

	sanText := "—"
	if len(info.SANs) > 0 {
		limit := min(len(info.SANs), 8)
		sanText = strings.Join(info.SANs[:limit], ", ")
		if len(info.SANs) > limit {
			sanText += fmt.Sprintf(" (+%d more)", len(info.SANs)-limit)
		}
	}

	subject := info.Subject
	if subject == "" {
		subject = info.Host
	}
	return strings.Join([]string{
		fmt.Sprintf("🔒 %s (%s · %s)", info.Host, tls.VersionName(info.TLSVersion), tls.CipherSuiteName(info.CipherSuite)),
		fmt.Sprintf("📜 Subject: %s", subject),
		fmt.Sprintf("🏛️ Issuer: %s", info.Issuer),
		fmt.Sprintf("🌐 SANs: %s", sanText),
		fmt.Sprintf(
			i18n.ByLocale(loc, "⏳ 有效期: %s ~ %s (%s)", "⏳ Valid: %s ~ %s (%s)"),
			info.NotBefore.In(shanghaiLoc).Format("2006-01-02"),
			info.NotAfter.In(shanghaiLoc).Format("2006-01-02"),
			status,
		),
	}, "\n")
}

type pkgEcosystem uint8

const (
	pkgNPM pkgEcosystem = iota + 1
	pkgPyPI
	pkgCrate
	pkgGo
)

type pkgCard struct {
	Ecosystem   string
	Name        string
	Version     string
	License     string
	Description string
	PublishedAt string
	Homepage    string
}

func parsePkgQuery(raw string) (eco pkgEcosystem, name string, ok bool) {
	first, rest := splitArg(raw)
	if first == "" {
		return 0, "", false
	}
	pkgName, _ := splitArg(rest)
	if pkgName == "" {
		return 0, "", false
	}
	switch strings.ToLower(first) {
	case "npm":
		eco = pkgNPM
	case "pypi", "pip", "py":
		eco = pkgPyPI
	case "crate", "crates", "cargo":
		eco = pkgCrate
	case "go", "golang":
		eco = pkgGo
	default:
		return 0, "", false
	}
	if !isSafePackageName(eco, pkgName) {
		return 0, "", false
	}
	return eco, pkgName, true
}

func isSafePackageName(eco pkgEcosystem, name string) bool {
	if name == "" || strings.ContainsAny(name, " \t\r\n?#\\") {
		return false
	}
	if eco == pkgGo {
		if strings.HasPrefix(name, "/") || strings.HasSuffix(name, "/") {
			return false
		}
		for seg := range strings.SplitSeq(name, "/") {
			if !isSafeSlug(seg) {
				return false
			}
		}
		return true
	}
	if strings.Contains(name, "..") {
		return false
	}
	if strings.HasPrefix(name, "@") {
		scope, pkg, hasSlash := strings.Cut(name[1:], "/")
		return hasSlash && scope != "" && pkg != "" && !strings.Contains(pkg, "/")
	}
	return !strings.Contains(name, "/")
}

func goModuleEscape(mod string) string {
	var b strings.Builder
	b.Grow(len(mod))
	for i := 0; i < len(mod); i++ {
		c := mod[i]
		if c >= 'A' && c <= 'Z' {
			b.WriteByte('!')
			b.WriteByte(c + ('a' - 'A'))
		} else {
			b.WriteByte(c)
		}
	}
	return b.String()
}

func formatPkgCard(c pkgCard) string {
	ver := c.Version
	if ver == "" {
		ver = "—"
	}
	lines := []string{
		fmt.Sprintf("📦 [%s] %s @ %s", c.Ecosystem, c.Name, ver),
	}
	var meta []string
	if c.License != "" {
		meta = append(meta, "⚖️ "+c.License)
	}
	if c.PublishedAt != "" {
		if t, err := time.Parse(time.RFC3339, c.PublishedAt); err == nil {
			meta = append(meta, "⏱️ "+t.In(shanghaiLoc).Format("2006-01-02"))
		} else if len(c.PublishedAt) >= 10 {
			meta = append(meta, "⏱️ "+c.PublishedAt[:10])
		}
	}
	if len(meta) > 0 {
		lines = append(lines, strings.Join(meta, " · "))
	}
	if desc := strings.TrimSpace(c.Description); desc != "" {
		lines = append(lines, modelTruncateSingleLine(desc, 180))
	}
	if c.Homepage != "" {
		lines = append(lines, "🔗 "+c.Homepage)
	}
	return strings.Join(lines, "\n")
}
