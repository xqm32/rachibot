package command

import (
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"net/http"
	"net/url"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
	"go.yaml.in/yaml/v3"
	"golang.org/x/sync/errgroup"
)

var esportsGID = map[string]string{"lol": "2", "cs": "7", "val": "48"}

type esportsQuery struct {
	game string
	rest string
}

func handleRooms(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	if err := requireKV(ctx, d); err != nil {
		return nil, err
	}
	rawURLs, ok, err := d.KV.Get(ctx, store.Key("$urls"))
	if err != nil {
		return nil, err
	}
	if !ok {
		return nil, model.ErrMissing(i18n.Pick(ctx, "未配置房间数据源（请先用 /x set $urls 设置）", "Rooms data source is not configured (run /x set $urls first)"))
	}

	var root yaml.Node
	if err := yaml.Unmarshal([]byte(rawURLs), &root); err != nil {
		return nil, err
	}
	type namedURL struct {
		name string
		url  string
	}
	var entries []namedURL
	if len(root.Content) > 0 && root.Content[0].Kind == yaml.MappingNode {
		m := root.Content[0]
		for i := 0; i+1 < len(m.Content); i += 2 {
			entries = append(entries, namedURL{
				name: m.Content[i].Value,
				url:  m.Content[i+1].Value,
			})
		}
	}

	type roomItem struct {
		ID      int `json:"id"`
		Players []struct {
			Name string `json:"name"`
		} `json:"players"`
	}
	type sourceResult struct {
		label string
		rooms []roomItem
		raw   any
	}

	rawMode := inv.Tags.Has("raw")
	results := make([]sourceResult, len(entries))
	g, gCtx := errgroup.WithContext(ctx)
	g.SetLimit(8)
	for i, entry := range entries {
		g.Go(func() error {
			bodyBytes, err := fetchBytes(gCtx, d.publicHTTP(), entry.url, nil)
			if err != nil {
				results[i] = sourceResult{label: fmt.Sprintf("%s (%v)", entry.name, err), raw: []any{}}
				return nil
			}
			var rooms []roomItem
			var rawVal any
			if err := json.Unmarshal(bodyBytes, &rooms); err != nil {
				results[i] = sourceResult{label: fmt.Sprintf("%s (%v)", entry.name, err), raw: []any{}}
				return nil
			}
			if rawMode {
				_ = json.Unmarshal(bodyBytes, &rawVal)
			}

			label := entry.name
			if parsed, err := url.Parse(entry.url); err == nil && parsed.Hostname() == "lianyu-s1.7shengzhaohuan.online" {
				if settings, err := fetchJSON[struct {
					RegisteredCount int `json:"registeredCount"`
					Limit           int `json:"limit"`
				}](gCtx, d.http(), http.MethodGet, "https://"+parsed.Hostname()+"/api/registration/settings", nil, nil, maxShortRespBytes); err == nil {
					label = fmt.Sprintf("%s (%d/%d)", entry.name, settings.RegisteredCount, settings.Limit)
				}
			}
			results[i] = sourceResult{label: label, rooms: rooms, raw: rawVal}
			return nil
		})
	}
	_ = g.Wait()

	if rawMode {
		rawOut := make([][]any, len(results))
		for i, r := range results {
			rawOut[i] = []any{r.label, r.raw}
		}
		return jsonResp(rawOut), nil
	}

	var lines []string
	if ann, ok, err := d.KV.Get(ctx, store.TagKey("announcement")); err != nil {
		slog.WarnContext(ctx, "load rooms announcement failed", "err", err)
	} else if ok && ann != "🈚️" {
		lines = append(lines, ann)
	}
	for _, r := range results {
		if len(lines) > 0 {
			lines = append(lines, "")
		}
		lines = append(lines, "🎮 【"+r.label+"】")
		for _, room := range r.rooms {
			sides := make([]string, len(room.Players))
			for j, p := range room.Players {
				sides[j] = p.Name
			}
			lines = append(lines, fmt.Sprintf("%04d 👉 %s", room.ID, strings.Join(sides, " 🆚 ")))
		}
	}
	if len(lines) == 0 {
		return textResp(i18n.Pick(ctx, "📭 当前暂无在线房间", "📭 No active rooms right now")), nil
	}
	return textResp(strings.Join(lines, "\n")), nil
}

func handleEsportsMatches(ctx context.Context, d *Deps, inv dsl.Invocation, eq esportsQuery) (model.Response, error) {
	fields := strings.Fields(eq.rest)
	var start, end string
	if len(fields) > 0 {
		start = fields[0]
	}
	if len(fields) > 1 {
		end = fields[1]
	}
	if start == "" {
		start = d.now().In(shanghaiLoc).Format("2006-01-02")
	}
	if end == "" {
		end = start
	}
	gid := esportsGID[eq.game]
	u, err := url.Parse("https://api.bilibili.com/x/esports/matchs/list")
	if err != nil {
		return nil, err
	}
	q := u.Query()
	q.Set("mid", "0")
	q.Set("gid", gid)
	q.Set("tid", "0")
	q.Set("pn", "1")
	q.Set("ps", "10")
	q.Set("contest_status", "")
	q.Set("stime", start)
	q.Set("etime", end)
	u.RawQuery = q.Encode()

	type playerGrade struct {
		Nickname   string `json:"nickname"`
		GradeUsers int    `json:"grade_users"`
		AvgGrade   string `json:"avg_grade"`
		Position   string `json:"position"`
	}
	payload, err := fetchJSON[struct {
		Data struct {
			List []struct {
				GameStage string `json:"game_stage"`
				Stime     int64  `json:"stime"`
				Etime     int64  `json:"etime"`
				HomeScore int    `json:"home_score"`
				AwayScore int    `json:"away_score"`
				Season    struct {
					Title string `json:"title"`
				} `json:"season"`
				Home struct {
					Name              string        `json:"name"`
					PlayerGradeDetail []playerGrade `json:"player_grade_detail"`
				} `json:"home"`
				Away struct {
					Name              string        `json:"name"`
					PlayerGradeDetail []playerGrade `json:"player_grade_detail"`
				} `json:"away"`
			} `json:"list"`
		} `json:"data"`
	}](ctx, d.http(), http.MethodGet, u.String(), nil, nil, maxShortRespBytes)
	if err != nil {
		return nil, err
	}

	out := make([]string, 0, len(payload.Data.List))
	for _, match := range payload.Data.List {
		st := time.Unix(match.Stime, 0).In(shanghaiLoc).Format("2006-01-02 15:04:05")
		et := time.Unix(match.Etime, 0).In(shanghaiLoc).Format("2006-01-02 15:04:05")
		lines := []string{
			match.Season.Title + " " + match.GameStage,
			st + " ~ " + et,
			fmt.Sprintf("%s %d - %d %s", match.Home.Name, match.HomeScore, match.AwayScore, match.Away.Name),
		}
		if inv.Tags.Has("grade") {
			for _, g := range match.Home.PlayerGradeDetail {
				lines = append(lines, fmt.Sprintf("%s %s %s %s (%d)", match.Home.Name, g.Nickname, g.Position, g.AvgGrade, g.GradeUsers))
			}
			for _, g := range match.Away.PlayerGradeDetail {
				lines = append(lines, fmt.Sprintf("%s %s %s %s (%d)", match.Away.Name, g.Nickname, g.Position, g.AvgGrade, g.GradeUsers))
			}
		}
		out = append(out, strings.Join(lines, "\n"))
	}
	if len(out) == 0 {
		return textResp(i18n.Pick(ctx, "📭 当日暂无该赛事赛程", "📭 No matches scheduled for that date")), nil
	}
	return textResp(strings.Join(out, "\n")), nil
}

func handleDecks(ctx context.Context, d *Deps, _ dsl.Invocation) (model.Response, error) {
	out, err := fetchJSON[struct {
		Data struct {
			List []struct {
				Nickname string   `json:"nickname"`
				Title    string   `json:"title"`
				Tags     []string `json:"tags"`
				CardCode string   `json:"card_code"`
			} `json:"list"`
		} `json:"data"`
	}](ctx, d.http(), http.MethodPost, "https://api-takumi.mihoyo.com/event/cardsquare/index", nil, nil, maxShortRespBytes)
	if err != nil {
		return nil, err
	}
	blocks := make([]string, len(out.Data.List))
	for i, deck := range out.Data.List {
		blocks[i] = strings.Join([]string{
			"🎴 " + deck.Title,
			fmt.Sprintf("🎮 %s 🏷️ %s", deck.Nickname, strings.Join(deck.Tags, ", ")),
			"🃏 " + deck.CardCode,
		}, "\n")
	}
	if len(blocks) == 0 {
		return textResp(i18n.Pick(ctx, "📭 暂无推荐牌组", "📭 No recommended decks available")), nil
	}
	return textResp(strings.Join(blocks, "\n\n")), nil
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
		return nil, model.ErrMissing(i18n.Pick(ctx, "暂无匹配的 Pull Request", "No matching Pull Requests found"))
	}
	return textResp(pulls[0].Title + "\n" + pulls[0].HTMLURL), nil
}
