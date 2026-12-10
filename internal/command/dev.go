package command

import (
	"encoding/xml"
	"fmt"
	"net/url"
	"strings"

	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/ui"
)

type githubRepoCard struct {
	FullName      string
	Description   string
	Language      string
	Stars         int
	Forks         int
	OpenIssues    int
	License       string
	LatestRelease string
	UpdatedAt     string
	HTMLURL       string
}

type arxivPaper struct {
	ID        string
	Title     string
	Authors   []string
	Summary   string
	Category  string
	Published string
	AbsURL    string
	PDFURL    string
}

func parseGitHubRepo(arg string) (owner, repo string, ok bool) {
	s := strings.TrimSpace(arg)
	if s == "" {
		return "", "", false
	}
	if strings.Contains(s, "://") || strings.Contains(strings.ToLower(s), "github.com/") {
		rawURL := s
		if !strings.Contains(s, "://") {
			rawURL = "https://" + s
		}
		u, err := url.Parse(rawURL)
		if err != nil {
			return "", "", false
		}
		if u.Scheme != "http" && u.Scheme != "https" {
			return "", "", false
		}
		host := strings.ToLower(u.Hostname())
		if host != "github.com" && host != "www.github.com" {
			return "", "", false
		}
		parts := strings.Split(strings.Trim(u.Path, "/"), "/")
		if len(parts) < 2 {
			return "", "", false
		}
		owner, repo = parts[0], strings.TrimSuffix(parts[1], ".git")
	} else {
		var found bool
		owner, repo, found = strings.Cut(s, "/")
		if !found || strings.Contains(repo, "/") {
			return "", "", false
		}
		repo = strings.TrimSuffix(repo, ".git")
	}
	if !isSafeSlug(owner) || !isSafeSlug(repo) {
		return "", "", false
	}
	return owner, repo, true
}

var tldrPlatforms = map[string]struct{}{
	"common":  {},
	"linux":   {},
	"osx":     {},
	"windows": {},
	"android": {},
	"sunos":   {},
	"freebsd": {},
	"openbsd": {},
	"netbsd":  {},
}

func parseTLDRCommand(arg string) (platform, cmd string, ok bool) {
	s := strings.ToLower(strings.TrimSpace(arg))
	if s == "" {
		return "", "", false
	}
	if strings.Contains(s, "/") {
		p, c, hasSlash := strings.Cut(s, "/")
		if !hasSlash || strings.Contains(c, "/") || !isSafeSlug(p) || !isSafeSlug(c) {
			return "", "", false
		}
		return p, c, true
	}
	fields := strings.Fields(s)
	if len(fields) >= 2 {
		if _, known := tldrPlatforms[fields[0]]; known {
			slug := strings.Join(fields[1:], "-")
			if !isSafeSlug(slug) {
				return "", "", false
			}
			return fields[0], slug, true
		}
	}
	slug := strings.Join(fields, "-")
	if !isSafeSlug(slug) {
		return "", "", false
	}
	return "", slug, true
}

func isSafeSlug(s string) bool {
	if s == "" || s == "." || s == ".." {
		return false
	}
	for i := 0; i < len(s); i++ {
		c := s[i]
		isValid := (c >= 'a' && c <= 'z') ||
			(c >= 'A' && c <= 'Z') ||
			(c >= '0' && c <= '9') ||
			c == '-' || c == '_' || c == '.'
		if !isValid {
			return false
		}
	}
	return true
}

func formatGitHubRepoCard(loc i18n.Locale, r githubRepoCard) string {
	lines := []string{fmt.Sprintf("📦 %s", r.FullName)}
	if r.Description != "" {
		lines = append(lines, model.TruncateRunes(r.Description, 200))
	}
	stats := []string{
		fmt.Sprintf("⭐ %s", ui.CompactMetric(r.Stars)),
		fmt.Sprintf("🍴 %s", ui.CompactMetric(r.Forks)),
	}
	if r.Language != "" {
		stats = append(stats, "💻 "+r.Language)
	}
	if r.License != "" {
		stats = append(stats, "📄 "+r.License)
	}
	lines = append(lines, ui.Meta(stats...))

	meta := ui.Meta(
		maybePrefix("🏷️ ", r.LatestRelease),
		maybeIssueCount(loc, r.OpenIssues),
		maybeDatePrefix("🕒 ", r.UpdatedAt),
	)
	if meta != "" {
		lines = append(lines, meta)
	}
	if r.HTMLURL != "" {
		lines = append(lines, r.HTMLURL)
	}
	return strings.Join(lines, "\n")
}

func maybePrefix(prefix, val string) string {
	if val == "" {
		return ""
	}
	return prefix + val
}

func maybeIssueCount(loc i18n.Locale, n int) string {
	if n <= 0 {
		return ""
	}
	return fmt.Sprintf(i18n.ByLocale(loc, "🐛 %d 个议题", "🐛 %d issues"), n)
}

func maybeDatePrefix(prefix, ts string) string {
	if len(ts) < 10 {
		return ""
	}
	return prefix + ts[:10]
}

func parseArxivID(arg string) (string, bool) {
	s := strings.TrimSpace(arg)
	if s == "" {
		return "", false
	}
	if strings.HasPrefix(strings.ToLower(s), "arxiv:") {
		s = s[len("arxiv:"):]
	}
	if strings.Contains(s, "://") || strings.Contains(strings.ToLower(s), "arxiv.org/") {
		rawURL := s
		if !strings.Contains(s, "://") {
			rawURL = "https://" + s
		}
		u, err := url.Parse(rawURL)
		if err != nil {
			return "", false
		}
		if u.Scheme != "http" && u.Scheme != "https" {
			return "", false
		}
		host := strings.ToLower(u.Hostname())
		if host != "arxiv.org" && host != "www.arxiv.org" {
			return "", false
		}
		path := strings.Trim(u.Path, "/")
		switch {
		case strings.HasPrefix(path, "abs/"):
			s = strings.TrimPrefix(path, "abs/")
		case strings.HasPrefix(path, "pdf/"):
			s = strings.TrimSuffix(strings.TrimPrefix(path, "pdf/"), ".pdf")
		default:
			return "", false
		}
	}
	s = strings.TrimSpace(s)
	if isModernArxivID(s) || isLegacyArxivID(s) {
		return s, true
	}
	return "", false
}

func isModernArxivID(s string) bool {
	base, ver, hasVer := strings.Cut(s, "v")
	if hasVer && !isASCIIAlnumDigitsOnly(ver) {
		return false
	}
	yymm, num, hasDot := strings.Cut(base, ".")
	if !hasDot || len(yymm) != 4 || (len(num) != 4 && len(num) != 5) {
		return false
	}
	return isASCIIAlnumDigitsOnly(yymm) && isASCIIAlnumDigitsOnly(num)
}

func isLegacyArxivID(s string) bool {
	cat, num, hasSlash := strings.Cut(s, "/")
	if !hasSlash || cat == "" || len(num) < 7 {
		return false
	}
	for i := 0; i < len(cat); i++ {
		c := cat[i]
		if (c < 'a' || c > 'z') && c != '-' {
			return false
		}
	}
	base, ver, hasVer := strings.Cut(num, "v")
	if hasVer && !isASCIIAlnumDigitsOnly(ver) {
		return false
	}
	return len(base) == 7 && isASCIIAlnumDigitsOnly(base)
}

func decodeArxivAtomLocale(loc i18n.Locale, xmlData []byte, fallbackID string) (arxivPaper, error) {
	var feed struct {
		Entries []struct {
			ID        string `xml:"id"`
			Published string `xml:"published"`
			Title     string `xml:"title"`
			Summary   string `xml:"summary"`
			Authors   []struct {
				Name string `xml:"name"`
			} `xml:"author"`
			PrimaryCategory struct {
				Term string `xml:"term,attr"`
			} `xml:"primary_category"`
			Links []struct {
				Href  string `xml:"href,attr"`
				Rel   string `xml:"rel,attr"`
				Title string `xml:"title,attr"`
			} `xml:"link"`
		} `xml:"entry"`
	}
	if err := xml.Unmarshal(xmlData, &feed); err != nil {
		return arxivPaper{}, err
	}
	if len(feed.Entries) == 0 {
		return arxivPaper{}, model.ErrMissing(i18n.ByLocale(loc, "未找到该 arXiv 论文", "arXiv paper not found"))
	}
	e := feed.Entries[0]
	title := collapseWhitespace(e.Title)
	summary := collapseWhitespace(e.Summary)
	if title == "" {
		return arxivPaper{}, model.ErrMissing(i18n.ByLocale(loc, "未找到 arXiv 论文：", "arXiv paper not found: ") + fallbackID)
	}

	authors := make([]string, 0, len(e.Authors))
	for _, a := range e.Authors {
		if n := collapseWhitespace(a.Name); n != "" {
			authors = append(authors, n)
		}
	}

	absURL := "https://arxiv.org/abs/" + fallbackID
	pdfURL := "https://arxiv.org/pdf/" + fallbackID
	for _, l := range e.Links {
		switch {
		case l.Title == "pdf" && l.Href != "":
			pdfURL = l.Href
		case l.Rel == "alternate" && l.Href != "":
			absURL = l.Href
		}
	}

	return arxivPaper{
		ID:        fallbackID,
		Title:     title,
		Authors:   authors,
		Summary:   summary,
		Category:  e.PrimaryCategory.Term,
		Published: e.Published,
		AbsURL:    absURL,
		PDFURL:    pdfURL,
	}, nil
}

func collapseWhitespace(s string) string {
	return strings.Join(strings.Fields(s), " ")
}

func formatArxivPaperCard(p arxivPaper) string {
	lines := []string{fmt.Sprintf("📑 %s", p.Title)}
	if len(p.Authors) > 0 {
		shown := p.Authors
		suffix := ""
		if len(shown) > 5 {
			shown = shown[:5]
			suffix = fmt.Sprintf(" (+%d)", len(p.Authors)-5)
		}
		lines = append(lines, "✍️ "+strings.Join(shown, ", ")+suffix)
	}
	var meta []string
	if p.Category != "" {
		meta = append(meta, "🏷️ "+p.Category)
	}
	if len(p.Published) >= 10 {
		meta = append(meta, "📅 "+p.Published[:10])
	}
	if len(meta) > 0 {
		lines = append(lines, strings.Join(meta, " | "))
	}
	if p.Summary != "" {
		lines = append(lines, model.TruncateRunes(p.Summary, 420))
	}
	if p.AbsURL != "" {
		lines = append(lines, p.AbsURL)
	}
	return strings.Join(lines, "\n")
}

func formatArxivEnrichPart(p arxivPaper) string {
	return fmt.Sprintf("<arxiv-paper id=\"%s\">\nTitle: %s\nAuthors: %s\nCategory: %s\nPublished: %s\nAbstract: %s\n</arxiv-paper>",
		p.ID, p.Title, strings.Join(p.Authors, ", "), p.Category, p.Published, p.Summary,
	)
}

type v2exTopic struct {
	Title   string `json:"title"`
	URL     string `json:"url"`
	Replies int    `json:"replies"`
	Node    struct {
		Name  string `json:"name"`
		Title string `json:"title"`
	} `json:"node"`
}

func formatV2EXHot(topics []v2exTopic, limit int) string {
	if limit <= 0 || limit > len(topics) {
		limit = len(topics)
	}
	lines := make([]string, 0, limit)
	for i := range limit {
		t := topics[i]
		node := t.Node.Title
		if node == "" {
			node = t.Node.Name
		}
		lines = append(lines, fmt.Sprintf("%d. [%s] %s (💬 %d)\n%s", i+1, node, t.Title, t.Replies, t.URL))
	}
	return strings.Join(lines, "\n")
}
