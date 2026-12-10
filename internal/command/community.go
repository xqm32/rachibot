package command

import (
	"encoding/json"
	"fmt"
	"strings"
	"time"
	"unicode"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/ui"
)

func isHanRune(r rune) bool { return unicode.Is(unicode.Han, r) }

// ---------- Bilibili Video ----------

type bilibiliVideo struct {
	BVID     string `json:"bvid"`
	Title    string `json:"title"`
	TName    string `json:"tname"`
	Desc     string `json:"desc"`
	Duration int    `json:"duration"`
	Owner    struct {
		Name string `json:"name"`
	} `json:"owner"`
	Stat struct {
		View     int `json:"view"`
		Danmaku  int `json:"danmaku"`
		Reply    int `json:"reply"`
		Favorite int `json:"favorite"`
		Coin     int `json:"coin"`
		Like     int `json:"like"`
	} `json:"stat"`
}

func isBVIDChar(b byte) bool {
	return (b >= '0' && b <= '9') || (b >= 'a' && b <= 'z') || (b >= 'A' && b <= 'Z')
}

func findBVIDSpan(s string) (id string, start, end int, ok bool) {
	for i := 0; i+12 <= len(s); i++ {
		if (s[i] == 'B' || s[i] == 'b') && (s[i+1] == 'V' || s[i+1] == 'v') && s[i+2] == '1' {
			valid := true
			for j := i + 3; j < i+12; j++ {
				if !isBVIDChar(s[j]) {
					valid = false
					break
				}
			}
			if valid && (i+12 == len(s) || !isBVIDChar(s[i+12])) {
				return "BV" + s[i+2:i+12], i, i + 12, true
			}
		}
	}
	return "", 0, 0, false
}

func stripMatchedBVSpan(s string, bvStart, bvEnd int) string {
	tokStart := bvStart
	for tokStart > 0 && !unicode.IsSpace(rune(s[tokStart-1])) {
		tokStart--
	}
	tokEnd := bvEnd
	for tokEnd < len(s) && !unicode.IsSpace(rune(s[tokEnd])) {
		tokEnd++
	}
	tok := s[tokStart:tokEnd]
	lowerTok := strings.ToLower(tok)

	stripStart, stripEnd := bvStart, bvEnd
	switch {
	case strings.Contains(lowerTok, "https://"):
		if idx := strings.Index(lowerTok, "https://"); idx >= 0 && tokStart+idx <= bvStart {
			stripStart, stripEnd = tokStart+idx, tokEnd
		}
	case strings.Contains(lowerTok, "http://"):
		if idx := strings.Index(lowerTok, "http://"); idx >= 0 && tokStart+idx <= bvStart {
			stripStart, stripEnd = tokStart+idx, tokEnd
		}
	case strings.Contains(lowerTok, "bilibili.com/") || (bvStart == tokStart && bvEnd == tokEnd):
		stripStart, stripEnd = tokStart, tokEnd
	}

	left := strings.TrimSpace(s[:stripStart])
	right := strings.TrimSpace(s[stripEnd:])
	switch {
	case left != "" && right != "":
		return left + " " + right
	case left != "":
		return left
	default:
		return right
	}
}

func resolveBVIDFromArgs(rest, ref string) (bvid, prompt string, ok bool) {
	first, tail := splitArg(rest)
	if id, _, _, valid := findBVIDSpan(first); valid {
		return id, tail, true
	}
	if id, start, end, valid := findBVIDSpan(rest); valid {
		return id, stripMatchedBVSpan(rest, start, end), true
	}
	if id, _, _, valid := findBVIDSpan(ref); valid {
		return id, strings.TrimSpace(rest), true
	}
	return "", "", false
}

func formatDurationClock(sec int) string {
	if sec < 0 {
		sec = 0
	}
	h := sec / 3600
	m := (sec % 3600) / 60
	s := sec % 60
	if h > 0 {
		return fmt.Sprintf("%d:%02d:%02d", h, m, s)
	}
	return fmt.Sprintf("%02d:%02d", m, s)
}

func formatBilibiliCardLocale(loc i18n.Locale, v bilibiliVideo) string {
	lines := []string{
		fmt.Sprintf("📺 %s (%s)", v.Title, v.BVID),
		fmt.Sprintf("👤 UP: %s · 🏷️ %s · ⏱️ %s", v.Owner.Name, v.TName, formatDurationClock(v.Duration)),
		fmt.Sprintf("▶️ %s · 💬 %s · 👍 %s · 🪙 %s · ⭐ %s",
			ui.CompactCount(loc, v.Stat.View),
			ui.CompactCount(loc, v.Stat.Danmaku),
			ui.CompactCount(loc, v.Stat.Like),
			ui.CompactCount(loc, v.Stat.Coin),
			ui.CompactCount(loc, v.Stat.Favorite),
		),
	}
	if desc := strings.TrimSpace(v.Desc); desc != "" && desc != "-" {
		lines = append(lines, modelTruncateSingleLine(desc, 140))
	}
	lines = append(lines, "🔗 https://www.bilibili.com/video/"+v.BVID)
	return strings.Join(lines, "\n")
}

func formatBilibiliEnrichPart(loc i18n.Locale, v bilibiliVideo) string {
	return fmt.Sprintf(
		"<bilibili-video bvid=\"%s\">\nTitle: %s\nUP: %s\nCategory: %s\nDuration: %s\nStats: views=%s danmaku=%s likes=%s coins=%s favorites=%s\nDescription: %s\n</bilibili-video>",
		v.BVID, v.Title, v.Owner.Name, v.TName, formatDurationClock(v.Duration),
		ui.CompactCount(loc, v.Stat.View), ui.CompactCount(loc, v.Stat.Danmaku), ui.CompactCount(loc, v.Stat.Like),
		ui.CompactCount(loc, v.Stat.Coin), ui.CompactCount(loc, v.Stat.Favorite),
		strings.TrimSpace(v.Desc),
	)
}

// ---------- Epic Free Games ----------

type epicFreeGame struct {
	Title string
	Start time.Time
	End   time.Time
	URL   string
}

type epicOfferGroup struct {
	PromotionalOffers []struct {
		StartDate       string `json:"startDate"`
		EndDate         string `json:"endDate"`
		DiscountSetting struct {
			DiscountPercentage int `json:"discountPercentage"`
		} `json:"discountSetting"`
	} `json:"promotionalOffers"`
}

func decodeEpicFreeGames(raw []byte, now time.Time) (current, upcoming []epicFreeGame, err error) {
	var payload struct {
		Data struct {
			Catalog struct {
				SearchStore struct {
					Elements []struct {
						Title       string `json:"title"`
						ProductSlug string `json:"productSlug"`
						URLSlug     string `json:"urlSlug"`
						CatalogNS   struct {
							Mappings []struct {
								PageSlug string `json:"pageSlug"`
								PageType string `json:"pageType"`
							} `json:"mappings"`
						} `json:"catalogNs"`
						Promotions *struct {
							PromotionalOffers         []epicOfferGroup `json:"promotionalOffers"`
							UpcomingPromotionalOffers []epicOfferGroup `json:"upcomingPromotionalOffers"`
						} `json:"promotions"`
					} `json:"elements"`
				} `json:"searchStore"`
			} `json:"Catalog"`
		} `json:"data"`
	}
	if err := json.Unmarshal(raw, &payload); err != nil {
		return nil, nil, err
	}

	findFreeWindow := func(groups []epicOfferGroup) (time.Time, time.Time, bool) {
		for _, g := range groups {
			for _, o := range g.PromotionalOffers {
				if o.DiscountSetting.DiscountPercentage != 0 {
					continue
				}
				st, err1 := time.Parse(time.RFC3339, o.StartDate)
				ed, err2 := time.Parse(time.RFC3339, o.EndDate)
				if err1 == nil && err2 == nil {
					return st, ed, true
				}
			}
		}
		return time.Time{}, time.Time{}, false
	}

	for _, el := range payload.Data.Catalog.SearchStore.Elements {
		if el.Promotions == nil {
			continue
		}
		slug := el.ProductSlug
		for _, mp := range el.CatalogNS.Mappings {
			if mp.PageSlug != "" {
				slug = mp.PageSlug
				if mp.PageType == "productHome" {
					break
				}
			}
		}
		if slug == "" {
			slug = el.URLSlug
		}
		slug = strings.TrimSuffix(slug, "/home")
		gameURL := "https://store.epicgames.com/p/" + slug
		if slug == "" {
			gameURL = "https://store.epicgames.com/free-games"
		}

		if st, ed, ok := findFreeWindow(el.Promotions.PromotionalOffers); ok && (now.IsZero() || ed.After(now)) {
			current = append(current, epicFreeGame{Title: el.Title, Start: st, End: ed, URL: gameURL})
			continue
		}
		if st, ed, ok := findFreeWindow(el.Promotions.UpcomingPromotionalOffers); ok {
			upcoming = append(upcoming, epicFreeGame{Title: el.Title, Start: st, End: ed, URL: gameURL})
		}
	}
	return current, upcoming, nil
}

func formatEpicFreeGamesLocale(loc i18n.Locale, current, upcoming []epicFreeGame) string {
	var blocks []string
	if len(current) > 0 {
		lines := []string{i18n.ByLocale(loc, "🎁 本周 Epic 喜加一：", "🎁 Free Now on Epic:")}
		for _, g := range current {
			lines = append(lines, fmt.Sprintf(i18n.ByLocale(loc, "• %s (截至 %s)\n  %s", "• %s (until %s)\n  %s"),
				g.Title, g.End.In(shanghaiLoc).Format("01-02 15:04"), g.URL))
		}
		blocks = append(blocks, strings.Join(lines, "\n"))
	}
	if len(upcoming) > 0 {
		lines := []string{i18n.ByLocale(loc, "🔜 下期即将免费：", "🔜 Coming Soon:")}
		for _, g := range upcoming {
			lines = append(lines, fmt.Sprintf("• %s (%s ~ %s)",
				g.Title,
				g.Start.In(shanghaiLoc).Format("01-02 15:04"),
				g.End.In(shanghaiLoc).Format("01-02 15:04"),
			))
		}
		blocks = append(blocks, strings.Join(lines, "\n"))
	}
	if len(blocks) == 0 {
		return i18n.ByLocale(loc, "📭 暂无 Epic 免费游戏信息", "📭 No Epic free games available right now")
	}
	return strings.Join(blocks, "\n\n")
}

// ---------- Bangumi ACG Subject ----------

type bgmSubject struct {
	ID      int    `json:"id"`
	Type    int    `json:"type"`
	Name    string `json:"name"`
	NameCN  string `json:"name_cn"`
	Summary string `json:"summary"`
	Date    string `json:"date"`
	Eps     int    `json:"eps"`
	Rating  struct {
		Rank  int     `json:"rank"`
		Total int     `json:"total"`
		Score float64 `json:"score"`
	} `json:"rating"`
}

func bgmTypeLabel(loc i18n.Locale, t int) string {
	switch t {
	case 1:
		return i18n.ByLocale(loc, "📚 书籍", "📚 Book")
	case 2:
		return i18n.ByLocale(loc, "🎬 动画", "🎬 Anime")
	case 3:
		return i18n.ByLocale(loc, "🎵 音乐", "🎵 Music")
	case 4:
		return i18n.ByLocale(loc, "🎮 游戏", "🎮 Game")
	case 6:
		return i18n.ByLocale(loc, "📺 三次元", "📺 Real")
	default:
		return i18n.ByLocale(loc, "🔖 条目", "🔖 Entry")
	}
}

func formatBangumiResultsLocale(loc i18n.Locale, items []bgmSubject) string {
	top := items[0]
	title := top.NameCN
	if title == "" {
		title = top.Name
	}
	if top.Name != "" && top.Name != title {
		title += " (" + top.Name + ")"
	}
	if loc == i18n.En && top.Name != "" {
		title = top.Name
	}
	lines := []string{
		fmt.Sprintf("%s %s", bgmTypeLabel(loc, top.Type), title),
	}
	var meta []string
	if top.Rating.Score > 0 {
		meta = append(meta, fmt.Sprintf(i18n.ByLocale(loc, "⭐ %.1f (%d评)", "⭐ %.1f (%d votes)"), top.Rating.Score, top.Rating.Total))
	}
	if top.Rating.Rank > 0 {
		meta = append(meta, fmt.Sprintf("🏆 #%d", top.Rating.Rank))
	}
	if top.Eps > 0 {
		meta = append(meta, fmt.Sprintf(i18n.ByLocale(loc, "📀 %d话", "📀 %d eps"), top.Eps))
	}
	if top.Date != "" {
		meta = append(meta, "📅 "+top.Date)
	}
	if len(meta) > 0 {
		lines = append(lines, strings.Join(meta, " · "))
	}
	if s := strings.TrimSpace(top.Summary); s != "" {
		lines = append(lines, modelTruncateSingleLine(s, 140))
	}
	lines = append(lines, fmt.Sprintf("🔗 https://bgm.tv/subject/%d", top.ID))

	if len(items) > 1 {
		var others []string
		for _, it := range items[1:min(len(items), 4)] {
			name := it.NameCN
			if name == "" || (loc == i18n.En && it.Name != "") {
				name = it.Name
			}
			others = append(others, fmt.Sprintf("• %s (⭐ %.1f) https://bgm.tv/subject/%d", name, it.Rating.Score, it.ID))
		}
		lines = append(lines, i18n.ByLocale(loc, "相关条目：", "Related:")+"\n"+strings.Join(others, "\n"))
	}
	return strings.Join(lines, "\n")
}

// ---------- Wikipedia Summary ----------

type wikiSummary struct {
	Lang        string
	Title       string `json:"title"`
	Description string `json:"description"`
	Extract     string `json:"extract"`
	ContentURLs struct {
		Desktop struct {
			Page string `json:"page"`
		} `json:"desktop"`
	} `json:"content_urls"`
}

func detectWikiLang(query string, tags *dsl.TagSet) string {
	if tags.Has("en") {
		return "en"
	}
	if tags.Has("zh") {
		return "zh"
	}
	for _, r := range query {
		if unicode.Is(unicode.Han, r) {
			return "zh"
		}
	}
	return "en"
}

func formatWikiCard(w wikiSummary) string {
	lines := []string{"📖 " + w.Title}
	if w.Description != "" {
		lines = append(lines, "🏷️ "+w.Description)
	}
	if ext := strings.TrimSpace(w.Extract); ext != "" {
		lines = append(lines, modelTruncateSingleLine(ext, 320))
	}
	if w.ContentURLs.Desktop.Page != "" {
		lines = append(lines, "🔗 "+w.ContentURLs.Desktop.Page)
	}
	return strings.Join(lines, "\n")
}

func formatWikiEnrichPart(w wikiSummary) string {
	return fmt.Sprintf("<wikipedia lang=\"%s\" title=\"%s\">\n%s\n%s\n</wikipedia>",
		w.Lang, w.Title, w.Description, strings.TrimSpace(w.Extract))
}
