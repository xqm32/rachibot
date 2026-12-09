package command

import (
	"crypto/tls"
	"fmt"
	"net"
	"net/url"
	"strings"
	"time"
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
		if err != nil || u.Host == "" {
			return "", "", false
		}
		s = u.Host
	} else if slashIdx := strings.IndexByte(s, '/'); slashIdx >= 0 {
		s = s[:slashIdx]
	}

	if h, p, err := net.SplitHostPort(s); err == nil {
		if h == "" || p == "" {
			return "", "", false
		}
		return h, net.JoinHostPort(h, p), true
	}
	host = strings.Trim(s, "[]")
	if host == "" || strings.ContainsAny(host, " \t\r\n") {
		return "", "", false
	}
	return host, net.JoinHostPort(host, "443"), true
}

func formatTLSReport(info tlsCertInfo, now time.Time) string {
	daysLeft := int(info.NotAfter.Sub(now).Hours() / 24)
	status := fmt.Sprintf("✅ 剩余 %d 天", daysLeft)
	if daysLeft < 0 {
		status = fmt.Sprintf("❌ 已过期 %d 天", -daysLeft)
	} else if daysLeft <= 14 {
		status = fmt.Sprintf("⚠️ 仅剩 %d 天", daysLeft)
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
		fmt.Sprintf("⏳ 有效期: %s ~ %s (%s)",
			info.NotBefore.In(shanghaiLoc).Format("2006-01-02"),
			info.NotAfter.In(shanghaiLoc).Format("2006-01-02"),
			status,
		),
	}, "\n")
}

type pkgCard struct {
	Ecosystem   string
	Name        string
	Version     string
	License     string
	Description string
	PublishedAt string
	Homepage    string
}

func parsePkgQuery(raw string) (ecosystem, name string, ok bool) {
	first, rest := splitArg(raw)
	if first == "" {
		return "", "", false
	}
	pkgName, _ := splitArg(rest)
	if pkgName == "" {
		return "", "", false
	}
	switch strings.ToLower(first) {
	case "npm":
		return "npm", pkgName, true
	case "pypi", "pip", "py":
		return "pypi", pkgName, true
	case "crate", "crates", "cargo":
		return "crate", pkgName, true
	case "go", "golang":
		return "go", pkgName, true
	default:
		return "", "", false
	}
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

func modelTruncateSingleLine(s string, maxRunes int) string {
	collapsed := strings.Join(strings.Fields(s), " ")
	runes := []rune(collapsed)
	if len(runes) <= maxRunes {
		return collapsed
	}
	return string(runes[:maxRunes]) + "…"
}
