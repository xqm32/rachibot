package command

import (
	"fmt"
	"net/url"
	"strconv"
	"strings"

	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/ui"
)

type steamGameCard struct {
	AppID            int
	Name             string
	IsFree           bool
	Currency         string
	InitialFormatted string
	FinalFormatted   string
	DiscountPct      int
	ReviewDesc       string
	TotalPositive    int
	TotalReviews     int
	CurrentPlayers   int
}

func parseSteamQuery(arg string) (appID int, term string, ok bool) {
	s := strings.TrimSpace(arg)
	if s == "" {
		return 0, "", false
	}
	if strings.Contains(s, "store.steampowered.com/app/") {
		if u, err := url.Parse(s); err == nil {
			parts := strings.Split(strings.Trim(u.Path, "/"), "/")
			for i := 0; i+1 < len(parts); i++ {
				if parts[i] == "app" {
					if id, err := strconv.Atoi(parts[i+1]); err == nil && id > 0 {
						return id, "", true
					}
				}
			}
		}
	}
	if id, err := strconv.Atoi(s); err == nil && id > 0 {
		return id, "", true
	}
	return 0, s, true
}

func formatSteamCardLocale(loc i18n.Locale, c steamGameCard) string {
	lines := []string{
		fmt.Sprintf("🎮 %s (AppID: %d)", c.Name, c.AppID),
	}

	switch {
	case c.IsFree:
		lines = append(lines, i18n.ByLocale(loc, "💰 免费游玩", "💰 Free to Play"))
	case c.DiscountPct > 0 && c.FinalFormatted != "":
		lines = append(lines, fmt.Sprintf(i18n.ByLocale(loc, "💰 %s (-%d%%, 原价 %s)", "💰 %s (-%d%%, was %s)"), c.FinalFormatted, c.DiscountPct, c.InitialFormatted))
	case c.FinalFormatted != "":
		lines = append(lines, "💰 "+c.FinalFormatted)
	case c.InitialFormatted != "":
		lines = append(lines, "💰 "+c.InitialFormatted)
	}

	var stats []string
	if c.ReviewDesc != "" && c.TotalReviews > 0 {
		pct := float64(c.TotalPositive) / float64(c.TotalReviews) * 100
		stats = append(stats, fmt.Sprintf(i18n.ByLocale(loc, "👍 %s (%.1f%% · %s 评)", "👍 %s (%.1f%% · %s reviews)"), c.ReviewDesc, pct, ui.CompactCount(loc, c.TotalReviews)))
	} else if c.ReviewDesc != "" {
		stats = append(stats, "👍 "+c.ReviewDesc)
	}
	if c.CurrentPlayers > 0 {
		stats = append(stats, fmt.Sprintf(i18n.ByLocale(loc, "👥 在线 %s", "👥 %s online"), ui.CompactCount(loc, c.CurrentPlayers)))
	}
	if len(stats) > 0 {
		lines = append(lines, strings.Join(stats, " · "))
	}

	lines = append(lines, fmt.Sprintf("🔗 https://store.steampowered.com/app/%d/", c.AppID))
	return strings.Join(lines, "\n")
}
