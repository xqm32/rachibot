package command

import (
	"encoding/json"
	"fmt"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
)

type lolQuery struct {
	Filter    string
	HasStart  bool
	StartTime time.Time
	EndTime   time.Time
}

type lolGame struct {
	GameID   string `json:"GameId"`
	GameName string `json:"GameName"`
	SDate    string `json:"sDate"`
	EDate    string `json:"eDate"`
}

type lolMatch struct {
	BMatchID     string `json:"bMatchId"`
	BMatchName   string `json:"bMatchName"`
	GameName     string `json:"GameName"`
	GameModeName string `json:"GameModeName"`
	GameTypeName string `json:"GameTypeName"`
	GameProcName string `json:"GameProcName"`
	ScoreA       string `json:"ScoreA"`
	ScoreB       string `json:"ScoreB"`
	MatchDate    string `json:"MatchDate"`
}

func parseLOLQuery(rest string, now time.Time) (lolQuery, error) {
	return parseLOLQueryLocale(i18n.Zh, rest, now)
}

func parseLOLQueryLocale(loc i18n.Locale, rest string, now time.Time) (lolQuery, error) {
	fields := strings.Fields(rest)
	var filter, start, end string
	if len(fields) > 0 {
		filter = strings.ToLower(fields[0])
	}
	if len(fields) > 1 {
		start = fields[1]
	}
	if len(fields) > 2 {
		end = fields[2]
	}

	stime := now.In(shanghaiLoc)
	if start != "" {
		t, err := time.ParseInLocation("2006-01-02", start, shanghaiLoc)
		if err != nil {
			return lolQuery{}, model.ErrBadInput(i18n.ByLocale(loc,
				"开始日期格式有误，请用 YYYY-MM-DD（如 2026-12-10）",
				"Invalid start date format; use YYYY-MM-DD (e.g. 2026-12-10)",
			))
		}
		stime = t
	}
	etime := stime
	if end != "" {
		t, err := time.ParseInLocation("2006-01-02", end, shanghaiLoc)
		if err != nil {
			return lolQuery{}, model.ErrBadInput(i18n.ByLocale(loc,
				"结束日期格式有误，请用 YYYY-MM-DD（如 2026-12-10）",
				"Invalid end date format; use YYYY-MM-DD (e.g. 2026-12-10)",
			))
		}
		etime = t
	}

	return lolQuery{
		Filter:    filter,
		HasStart:  start != "",
		StartTime: stime,
		EndTime:   etime,
	}, nil
}

func decodeLOLBriefGames(rawBrief string) ([]lolGame, error) {
	trimmed := strings.TrimSuffix(strings.TrimPrefix(rawBrief, "var GameList="), ";")
	var brief struct {
		Msg struct {
			SGameList map[string][]lolGame `json:"sGameList"`
		} `json:"msg"`
	}
	if err := json.Unmarshal([]byte(trimmed), &brief); err != nil {
		return nil, err
	}
	var games []lolGame
	for _, list := range brief.Msg.SGameList {
		games = append(games, list...)
	}
	return games, nil
}

func filterActiveLOLGames(games []lolGame, q lolQuery) []lolGame {
	sEnd := startOfDay(q.StartTime).Add(24*time.Hour - time.Nanosecond)
	eStart := startOfDay(q.EndTime)
	var active []lolGame
	for _, g := range games {
		sd, err1 := time.ParseInLocation("2006-01-02", g.SDate, shanghaiLoc)
		ed, err2 := time.ParseInLocation("2006-01-02", g.EDate, shanghaiLoc)
		if err1 != nil || err2 != nil {
			continue
		}
		sDate := startOfDay(sd)
		eDate := startOfDay(ed).Add(24*time.Hour - time.Nanosecond)
		if sDate.Before(sEnd) && eDate.After(eStart) {
			active = append(active, g)
		}
	}
	return active
}

func selectLOLMatches(matches []lolMatch, q lolQuery) []lolMatch {
	sDayStart := startOfDay(q.StartTime)
	eDayEnd := startOfDay(q.EndTime).Add(24*time.Hour - time.Nanosecond)
	if q.Filter == "all" {
		var matched []lolMatch
		for _, mt := range matches {
			mDate, err := parseShanghaiDateTime(mt.MatchDate)
			if err != nil {
				continue
			}
			if mDate.After(sDayStart) && mDate.Before(eDayEnd) {
				matched = append(matched, mt)
			}
		}
		return matched
	}

	var last *lolMatch
	for i := range matches {
		mt := &matches[i]
		if !strings.Contains(strings.ToLower(mt.BMatchName), q.Filter) {
			continue
		}
		mDate, err := parseShanghaiDateTime(mt.MatchDate)
		if err != nil {
			continue
		}
		if !q.HasStart {
			if mDate.Before(q.EndTime) {
				last = mt
			}
		} else if mDate.After(sDayStart) && mDate.Before(eDayEnd) {
			last = mt
		}
	}
	if last == nil {
		return nil
	}
	return []lolMatch{*last}
}

func formatLOLMatch(m lolMatch) string {
	a, b, _ := strings.Cut(m.BMatchName, " vs ")
	return strings.Join([]string{
		fmt.Sprintf("%s %s %s (%s)", m.GameName, m.GameTypeName, m.GameProcName, m.GameModeName),
		m.MatchDate,
		fmt.Sprintf("%s %s - %s %s", a, m.ScoreA, m.ScoreB, b),
	}, "\n")
}

func decodeLOLNewsTitles(rawNews string) ([]string, error) {
	return decodeLOLNewsTitlesLocale(i18n.Zh, rawNews)
}

func decodeLOLNewsTitlesLocale(loc i18n.Locale, rawNews string) ([]string, error) {
	trimmedNews := strings.TrimSuffix(strings.TrimPrefix(rawNews, "var dataObj="), ";")
	var detailObj struct {
		SExt4 *string `json:"sExt4"`
	}
	if err := json.Unmarshal([]byte(trimmedNews), &detailObj); err != nil {
		return nil, err
	}
	if detailObj.SExt4 == nil || *detailObj.SExt4 == "" {
		return nil, model.ErrMissing(i18n.ByLocale(loc, "暂无该场比赛的战报资讯", "No post-match news available for this match"))
	}
	var news []struct {
		Title string `json:"title"`
	}
	if err := json.Unmarshal([]byte(*detailObj.SExt4), &news); err != nil {
		return nil, err
	}
	titles := make([]string, len(news))
	for i, n := range news {
		titles[i] = n.Title
	}
	return titles, nil
}

func startOfDay(t time.Time) time.Time {
	y, m, d := t.Date()
	return time.Date(y, m, d, 0, 0, 0, 0, t.Location())
}

func parseShanghaiDateTime(s string) (time.Time, error) {
	for _, layout := range []string{"2006-01-02 15:04:05", "2006-01-02 15:04", "2006-01-02", time.RFC3339} {
		if t, err := time.ParseInLocation(layout, s, shanghaiLoc); err == nil {
			return t, nil
		}
	}
	return time.Time{}, fmt.Errorf("invalid match date: %s", s)
}
