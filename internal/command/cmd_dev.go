package command

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"strconv"
	"strings"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/ui"
	"golang.org/x/sync/errgroup"
)

var (
	githubAPIBaseURL = "https://api.github.com"
	githubSearchURL  = "https://api.github.com/search/repositories"
	arxivAPIBaseURL  = "https://export.arxiv.org/api/query"
	tldrPagesBaseURL = "https://raw.githubusercontent.com/tldr-pages/tldr/main/pages"
	v2exHotURL       = "https://www.v2ex.com/api/topics/hot.json"
	hnTopStoriesURL  = "https://hacker-news.firebaseio.com/v0/topstories.json"
	hnItemURLFmt     = "https://hacker-news.firebaseio.com/v0/item/%d.json"
)

func githubHeaders(d *Deps) map[string]string {
	headers := map[string]string{
		"Accept":               "application/vnd.github+json",
		"X-GitHub-Api-Version": "2022-11-28",
		"User-Agent":           "rachibot",
	}
	if d != nil && d.GitHubToken != "" {
		headers["Authorization"] = "Bearer " + d.GitHubToken
	}
	return headers
}

type ghRepoPayload struct {
	FullName        string `json:"full_name"`
	Description     string `json:"description"`
	Language        string `json:"language"`
	StargazersCount int    `json:"stargazers_count"`
	ForksCount      int    `json:"forks_count"`
	OpenIssuesCount int    `json:"open_issues_count"`
	PushedAt        string `json:"pushed_at"`
	HTMLURL         string `json:"html_url"`
	License         *struct {
		SPDXID string `json:"spdx_id"`
		Name   string `json:"name"`
	} `json:"license"`
}

func handleGitHubRepo(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	arg := firstNonEmptyArg(rest, inv.Ref)
	if first, _ := splitArg(arg); first != "" {
		arg = first
	}
	owner, repo, ok := parseGitHubRepo(arg)
	if !ok {
		return nil, usageErrorCtx(ctx,
			"/x gh <owner/repo>（或仓库 URL）", "/x gh golang/go",
			"/x gh <owner/repo> (or repo URL)", "/x gh golang/go",
		)
	}

	headers := githubHeaders(d)

	basePath := fmt.Sprintf("%s/repos/%s/%s", githubAPIBaseURL, url.PathEscape(owner), url.PathEscape(repo))

	var repoPayload ghRepoPayload
	var latestTag string

	g, gCtx := errgroup.WithContext(ctx)
	g.Go(func() error {
		out, err := fetchJSON[ghRepoPayload](gCtx, d.http(), http.MethodGet, basePath, nil, headers, maxShortRespBytes)
		if err != nil {
			return err
		}
		repoPayload = out
		return nil
	})
	g.Go(func() error {
		rel, err := fetchJSON[struct {
			TagName string `json:"tag_name"`
		}](gCtx, d.http(), http.MethodGet, basePath+"/releases/latest", nil, headers, maxShortRespBytes)
		if err == nil {
			latestTag = rel.TagName
		}
		return nil
	})
	if err := g.Wait(); err != nil {
		return nil, err
	}

	var licenseName string
	if repoPayload.License != nil {
		licenseName = repoPayload.License.SPDXID
		if licenseName == "" || licenseName == "NOASSERTION" {
			licenseName = repoPayload.License.Name
		}
	}

	card := githubRepoCard{
		FullName:      repoPayload.FullName,
		Description:   repoPayload.Description,
		Language:      repoPayload.Language,
		Stars:         repoPayload.StargazersCount,
		Forks:         repoPayload.ForksCount,
		OpenIssues:    repoPayload.OpenIssuesCount,
		License:       licenseName,
		LatestRelease: latestTag,
		UpdatedAt:     repoPayload.PushedAt,
		HTMLURL:       repoPayload.HTMLURL,
	}
	return textResp(formatGitHubRepoCard(i18n.FromContext(ctx), card)), nil
}

func resolveArxivIDFromArgs(rest, ref string) (paperID, prompt string, ok bool) {
	first, tail := splitArg(rest)
	if id, valid := parseArxivID(first); valid {
		return id, tail, true
	}
	if id, valid := parseArxivID(ref); valid {
		return id, rest, true
	}
	return "", "", false
}

func fetchArxivPaper(ctx context.Context, d *Deps, id string) (arxivPaper, error) {
	u := fmt.Sprintf("%s?id_list=%s", arxivAPIBaseURL, url.QueryEscape(id))
	xmlData, err := fetchBytes(ctx, d.http(), u, map[string]string{
		"Accept":     "application/atom+xml,application/xml",
		"User-Agent": "rachibot",
	})
	if err != nil {
		return arxivPaper{}, err
	}
	return decodeArxivAtomLocale(i18n.FromContext(ctx), xmlData, id)
}

func fetchV2EXHot(ctx context.Context, d *Deps) ([]v2exTopic, error) {
	return fetchJSON[[]v2exTopic](ctx, d.http(), http.MethodGet, v2exHotURL, nil, map[string]string{
		"Accept":     "application/json",
		"User-Agent": "rachibot",
	}, maxShortRespBytes)
}

func fetchHNTop(ctx context.Context, d *Deps, limit int) (string, error) {
	if limit <= 0 {
		limit = 10
	}
	ids, err := fetchJSON[[]int](ctx, d.http(), http.MethodGet, hnTopStoriesURL, nil, nil, maxShortRespBytes)
	if err != nil {
		return "", err
	}
	if len(ids) > limit {
		ids = ids[:limit]
	}

	type hnStory struct {
		ID          int    `json:"id"`
		Title       string `json:"title"`
		URL         string `json:"url"`
		Score       int    `json:"score"`
		Descendants int    `json:"descendants"`
	}
	stories := make([]hnStory, len(ids))
	grp, grpCtx := errgroup.WithContext(ctx)
	grp.SetLimit(8)
	for i, id := range ids {
		grp.Go(func() error {
			u := fmt.Sprintf(hnItemURLFmt, id)
			item, itemErr := fetchJSON[hnStory](grpCtx, d.http(), http.MethodGet, u, nil, nil, maxShortRespBytes)
			if itemErr == nil && strings.TrimSpace(item.Title) != "" {
				if item.ID == 0 {
					item.ID = id
				}
				stories[i] = item
			}
			return nil
		})
	}
	_ = grp.Wait()

	var lines []string
	idx := 1
	for _, s := range stories {
		if strings.TrimSpace(s.Title) == "" {
			continue
		}
		link := s.URL
		if link == "" {
			link = "https://news.ycombinator.com/item?id=" + strconv.Itoa(s.ID)
		}
		lines = append(lines, fmt.Sprintf("%d. %s (▲%d · 💬%d)\n%s", idx, s.Title, s.Score, s.Descendants, link))
		idx++
	}
	if len(lines) == 0 {
		return i18n.Pick(ctx, "📭 暂无 Hacker News 热门内容", "📭 No trending Hacker News stories right now"), nil
	}
	return strings.Join(lines, "\n"), nil
}

func fetchGitHubTrending(ctx context.Context, d *Deps, limit int) (string, error) {
	if limit <= 0 {
		limit = 10
	}
	since := d.now().In(shanghaiLoc).AddDate(0, 0, -7).Format("2006-01-02")
	u := fmt.Sprintf("%s?q=%s&sort=stars&order=desc&per_page=%d", githubSearchURL, url.QueryEscape("created:>="+since), limit)
	payload, err := fetchJSON[struct {
		Items []ghRepoPayload `json:"items"`
	}](ctx, d.http(), http.MethodGet, u, nil, githubHeaders(d), maxShortRespBytes)
	if err != nil {
		return "", err
	}
	if len(payload.Items) == 0 {
		return i18n.Pick(ctx, "📭 暂无 GitHub 热门新项目", "📭 No trending GitHub repositories right now"), nil
	}
	lines := make([]string, 0, len(payload.Items))
	for i, it := range payload.Items {
		meta := ui.Meta("⭐ "+ui.CompactMetric(it.StargazersCount), it.Language)
		block := fmt.Sprintf("%d. %s (%s)", i+1, it.FullName, meta)
		if it.Description != "" {
			block += "\n   " + model.TruncateRunes(it.Description, 120)
		}
		if it.HTMLURL != "" {
			block += "\n   " + it.HTMLURL
		}
		lines = append(lines, block)
	}
	return strings.Join(lines, "\n"), nil
}

func handleTLDR(ctx context.Context, d *Deps, _ dsl.Invocation, rest string) (model.Response, error) {
	platform, cmd, ok := parseTLDRCommand(rest)
	if !ok {
		return nil, usageErrorCtx(ctx,
			"/x tldr [linux|osx|common] <命令名>", "/x tldr tar",
			"/x tldr [linux|osx|common] <command>", "/x tldr tar",
		)
	}
	platforms := []string{"common", "linux", "osx"}
	if platform != "" {
		platforms = []string{platform}
	}
	for _, p := range platforms {
		u := fmt.Sprintf("%s/%s/%s.md", strings.TrimRight(tldrPagesBaseURL, "/"), url.PathEscape(p), url.PathEscape(cmd))
		body, err := fetchBytes(ctx, d.http(), u, map[string]string{"User-Agent": "rachibot"})
		if err == nil {
			return textResp(strings.TrimSpace(string(body))), nil
		}
		if ctx.Err() != nil || !errors.Is(err, model.ErrNotFound) {
			return nil, err
		}
	}
	return nil, model.ErrMissing(i18n.Pick(ctx, "未找到命令手册：", "Command manual not found: ") + cmd)
}
