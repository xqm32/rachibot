package command

import (
	"context"
	"fmt"
	"net/http"
	"net/url"
	"strings"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"golang.org/x/sync/errgroup"
)

var (
	githubAPIBaseURL = "https://api.github.com"
	arxivAPIBaseURL  = "https://export.arxiv.org/api/query"
	tldrPagesBaseURL = "https://raw.githubusercontent.com/tldr-pages/tldr/main/pages"
	v2exHotURL       = "https://www.v2ex.com/api/topics/hot.json"
)

func handleGitHubRepo(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	rest, ok := matchWord(inv.Msg, "gh")
	if !ok {
		return nil, model.ErrBadInput("invalid gh command")
	}
	arg, _ := splitArg(rest)
	if arg == "" {
		arg = strings.TrimSpace(inv.Ref)
	}
	owner, repo, ok := parseGitHubRepo(arg)
	if !ok {
		return nil, model.ErrBadInput("usage: gh <owner/repo>")
	}

	headers := map[string]string{
		"Accept":               "application/vnd.github+json",
		"X-GitHub-Api-Version": "2022-11-28",
		"User-Agent":           "rachibot",
	}
	if d != nil && d.GitHubToken != "" {
		headers["Authorization"] = "Bearer " + d.GitHubToken
	}

	basePath := fmt.Sprintf("%s/repos/%s/%s", githubAPIBaseURL, url.PathEscape(owner), url.PathEscape(repo))

	var repoPayload struct {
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
	var latestTag string

	g, gCtx := errgroup.WithContext(ctx)
	g.Go(func() error {
		out, err := fetchJSON[struct {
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
		}](gCtx, d.http(), http.MethodGet, basePath, nil, headers, maxShortRespBytes)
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
	return textResp(formatGitHubRepoCard(card)), nil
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
	xmlData, err := fetchBytes(ctx, d.http(), http.MethodGet, u, nil, map[string]string{
		"Accept":     "application/atom+xml,application/xml",
		"User-Agent": "rachibot",
	})
	if err != nil {
		return arxivPaper{}, err
	}
	return decodeArxivAtom(xmlData, id)
}

func handleArxiv(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	rest, ok := matchWord(inv.Msg, "arxiv")
	if !ok {
		return nil, model.ErrBadInput("invalid arxiv command")
	}
	id, _, ok := resolveArxivIDFromArgs(rest, inv.Ref)
	if !ok {
		return nil, model.ErrBadInput("usage: arxiv <id|url>")
	}
	paper, err := fetchArxivPaper(ctx, d, id)
	if err != nil {
		return nil, err
	}
	return textResp(formatArxivPaperCard(paper)), nil
}

func handleTLDR(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	rest, ok := matchWord(inv.Msg, "tldr")
	if !ok {
		return nil, model.ErrBadInput("invalid tldr command")
	}
	platform, cmd, ok := parseTLDRCommand(rest)
	if !ok {
		return nil, model.ErrBadInput("usage: tldr <command>")
	}
	platforms := []string{"common", "linux", "osx"}
	if platform != "" {
		platforms = []string{platform}
	}
	var lastErr error
	for _, p := range platforms {
		u := fmt.Sprintf("%s/%s/%s.md", tldrPagesBaseURL, url.PathEscape(p), url.PathEscape(cmd))
		body, err := fetchBytes(ctx, d.http(), http.MethodGet, u, nil, map[string]string{"User-Agent": "rachibot"})
		if err == nil {
			return textResp(strings.TrimSpace(string(body))), nil
		}
		lastErr = err
	}
	if lastErr != nil {
		return nil, lastErr
	}
	return nil, model.ErrMissing("tldr page not found: " + cmd)
}

func fetchV2EXHot(ctx context.Context, d *Deps) ([]v2exTopic, error) {
	return fetchJSON[[]v2exTopic](ctx, d.http(), http.MethodGet, v2exHotURL, nil, map[string]string{
		"Accept":     "application/json",
		"User-Agent": "rachibot",
	}, maxShortRespBytes)
}

func handleV2EX(ctx context.Context, d *Deps, _ dsl.Invocation) (model.Response, error) {
	topics, err := fetchV2EXHot(ctx, d)
	if err != nil {
		return nil, err
	}
	return textResp(formatV2EXHot(topics, 10)), nil
}
