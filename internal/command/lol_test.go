package command

import (
	"errors"
	"slices"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/model"
)

func TestParseLOLQueryAndFilters(t *testing.T) {
	now := time.Date(2026, time.May, 10, 14, 0, 0, 0, shanghaiLoc)

	if _, err := parseLOLQuery("blg bad-date", now); !errors.Is(err, model.ErrInvalidInput) {
		t.Fatalf("expected invalid start date error, got %v", err)
	}
	if _, err := parseLOLQuery("blg 2026-05-01 bad-end", now); !errors.Is(err, model.ErrInvalidInput) {
		t.Fatalf("expected invalid end date error, got %v", err)
	}

	q, err := parseLOLQuery("ALL 2026-05-09 2026-05-10", now)
	if err != nil {
		t.Fatalf("parseLOLQuery failed: %v", err)
	}
	if q.Filter != "all" || !q.HasStart {
		t.Fatalf("unexpected query: %+v", q)
	}

	games, err := decodeLOLBriefGames(`var GameList={"msg":{"sGameList":{"LPL":[{"GameId":"1","GameName":"LPL Spring","sDate":"2026-05-01","eDate":"2026-05-15"},{"GameId":"2","GameName":"Old Split","sDate":"2026-01-01","eDate":"2026-02-01"}]}}};`)
	if err != nil {
		t.Fatalf("decodeLOLBriefGames failed: %v", err)
	}
	active := filterActiveLOLGames(games, q)
	if len(active) != 1 || active[0].GameID != "1" {
		t.Fatalf("active games = %+v, want only GameId 1", active)
	}

	matches := []lolMatch{
		{BMatchID: "m1", BMatchName: "BLG vs TES", GameName: "LPL", GameModeName: "BO5", GameTypeName: "Playoffs", GameProcName: "Semis", ScoreA: "3", ScoreB: "1", MatchDate: "2026-05-09 19:00:00"},
		{BMatchID: "m2", BMatchName: "JDG vs AL", GameName: "LPL", GameModeName: "BO5", GameTypeName: "Playoffs", GameProcName: "Semis", ScoreA: "3", ScoreB: "2", MatchDate: "2026-05-10 19:00:00"},
		{BMatchID: "m3", BMatchName: "BLG vs T1", GameName: "MSI", GameModeName: "BO5", GameTypeName: "Final", GameProcName: "Final", ScoreA: "0", ScoreB: "0", MatchDate: "2026-05-20 19:00:00"},
	}

	allSelected := selectLOLMatches(matches, q)
	if len(allSelected) != 2 || allSelected[0].BMatchID != "m1" || allSelected[1].BMatchID != "m2" {
		t.Fatalf("selectLOLMatches(all) = %+v", allSelected)
	}

	qTeam, err := parseLOLQuery("blg", now)
	if err != nil {
		t.Fatal(err)
	}
	teamSelected := selectLOLMatches(matches, qTeam)
	if len(teamSelected) != 1 || teamSelected[0].BMatchID != "m1" {
		t.Fatalf("selectLOLMatches(blg) = %+v, want m1 before now", teamSelected)
	}

	formatted := formatLOLMatch(matches[0])
	const wantFormatted = "LPL Playoffs Semis (BO5)\n2026-05-09 19:00:00\nBLG 3 - 1 TES"
	if formatted != wantFormatted {
		t.Fatalf("formatLOLMatch =\n%s\nwant:\n%s", formatted, wantFormatted)
	}
}

func TestDecodeLOLNewsTitles(t *testing.T) {
	titles, err := decodeLOLNewsTitles(`var dataObj={"sExt4":"[{\"title\":\"Game 1 Recap\"},{\"title\":\"Post-Match Interview\"}]"};`)
	if err != nil {
		t.Fatalf("decodeLOLNewsTitles failed: %v", err)
	}
	if !slices.Equal(titles, []string{"Game 1 Recap", "Post-Match Interview"}) {
		t.Fatalf("titles = %v", titles)
	}

	if _, err := decodeLOLNewsTitles(`var dataObj={};`); !errors.Is(err, model.ErrNotFound) {
		t.Fatalf("expected ErrNotFound for empty sExt4, got %v", err)
	}
}
