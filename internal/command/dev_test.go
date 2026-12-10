package command

import (
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
)

func TestParseGitHubRepoAndArxivID(t *testing.T) {
	owner, repo, ok := parseGitHubRepo("https://github.com/golang/go")
	if !ok || owner != "golang" || repo != "go" {
		t.Fatalf("parseGitHubRepo URL = (%q, %q, %v)", owner, repo, ok)
	}
	for _, raw := range []string{"github.com/golang/go", "www.github.com/golang/go"} {
		if o, r, ok := parseGitHubRepo(raw); !ok || o != "golang" || r != "go" {
			t.Fatalf("parseGitHubRepo(%q) = (%q, %q, %v)", raw, o, r, ok)
		}
	}
	for _, bad := range []string{"bad", "https://evil.com/github.com/golang/go", "evil.com/github.com/golang/go"} {
		if _, _, ok := parseGitHubRepo(bad); ok {
			t.Fatalf("parseGitHubRepo(%q) should reject non-GitHub host", bad)
		}
	}

	for _, raw := range []string{
		"2401.00001",
		"https://arxiv.org/abs/1706.03762v5",
		"https://arxiv.org/pdf/hep-th/9901001.pdf",
		"arxiv.org/abs/2401.00001",
		"www.arxiv.org/pdf/2401.00001.pdf",
	} {
		if id, ok := parseArxivID(raw); !ok || id == "" {
			t.Fatalf("parseArxivID(%q) failed", raw)
		}
	}
	for _, bad := range []string{"https://evil.com/arxiv.org/abs/2401.00001", "evil.com/arxiv.org/abs/2401.00001"} {
		if _, ok := parseArxivID(bad); ok {
			t.Fatalf("parseArxivID(%q) should reject non-arXiv host", bad)
		}
	}
}

func TestGitHubRepoAndArxivCommands(t *testing.T) {
	const atomXML = `<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom">
  <entry>
    <published>2017-06-12T18:57:33Z</published>
    <title>Attention Is
      All You Need</title>
    <summary>We propose the Transformer architecture.</summary>
    <author><name>Ashish Vaswani</name></author>
    <author><name>Noam Shazeer</name></author>
    <arxiv:primary_category term="cs.CL"/>
    <link href="https://arxiv.org/abs/1706.03762v5" rel="alternate"/>
    <link title="pdf" href="https://arxiv.org/pdf/1706.03762v5" rel="related"/>
  </entry>
</feed>`

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/gh/repos/xqm32/rachibot":
			_, _ = w.Write([]byte(`{"full_name":"xqm32/rachibot","description":"Go AI bot","language":"Go","stargazers_count":1520,"forks_count":42,"open_issues_count":3,"pushed_at":"2026-12-09T00:00:00Z","html_url":"https://github.com/xqm32/rachibot","license":{"spdx_id":"MIT"}}`))
		case "/gh/repos/xqm32/rachibot/releases/latest":
			_, _ = w.Write([]byte(`{"tag_name":"v2.0.0"}`))
		case "/arxiv":
			_, _ = w.Write([]byte(atomXML))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	origGH, origAx := githubAPIBaseURL, arxivAPIBaseURL
	githubAPIBaseURL = srv.URL + "/gh"
	arxivAPIBaseURL = srv.URL + "/arxiv"
	defer func() {
		githubAPIBaseURL = origGH
		arxivAPIBaseURL = origAx
	}()

	d := &Deps{KV: newMemKV(), HTTPClient: srv.Client()}

	// gh owner/repo
	inv, _ := dsl.Parse(model.Request{Msg: "gh xqm32/rachibot"})
	r, ok, err := RunShortCircuit(t.Context(), d, inv)
	if err != nil || !ok {
		t.Fatalf("gh = (%v, %v, %v)", r, ok, err)
	}
	if text := model.ResponseText(r); !strings.Contains(text, "1.5k") || !strings.Contains(text, "v2.0.0") || !strings.Contains(text, "MIT") {
		t.Fatalf("unexpected gh card:\n%s", text)
	}

	// Hybrid arxiv: bare request short-circuits with card; trailing question or #pdf enriches for AI.
	inv, _ = dsl.Parse(model.Request{Msg: "arxiv 1706.03762v5"})
	outcome, err := RunEnrichers(t.Context(), d, inv)
	if err != nil {
		t.Fatalf("arxiv bare enricher err=%v", err)
	}
	sc, ok := outcome.(ShortCircuitOutcome)
	if !ok {
		t.Fatalf("arxiv bare expected ShortCircuitOutcome, got %#v", outcome)
	}
	if text := model.ResponseText(sc.Response); !strings.Contains(text, "Attention Is All You Need") || !strings.Contains(text, "Ashish Vaswani") {
		t.Fatalf("unexpected arxiv card:\n%s", text)
	}

	// Hybrid arxiv with trailing question (even without /g) enters AI mode
	aiQInv, _ := dsl.Parse(model.Request{Msg: "arxiv 1706.03762v5 核心创新是什么"})
	outcomeQ, err := RunEnrichers(t.Context(), d, aiQInv)
	if err != nil {
		t.Fatalf("arxiv question err=%v", err)
	}
	erQ := outcomeQ.(ContinueOutcome).Delta
	if len(erQ.Parts) != 1 || erQ.MsgOverride == nil || *erQ.MsgOverride != "核心创新是什么" {
		t.Fatalf("arxiv trailing question = %+v", erQ)
	}

	// Stage 2: /g#pdf arxiv 1706.03762v5 summarize
	aiInv, _ := dsl.Parse(model.Request{Msg: "/g#pdf arxiv 1706.03762v5 summarize"})
	outcome, err = RunEnrichers(t.Context(), d, aiInv)
	if err != nil {
		t.Fatalf("arxiv enricher err=%v", err)
	}
	er := outcome.(ContinueOutcome).Delta
	if len(er.Parts) != 2 || er.MsgOverride == nil || *er.MsgOverride != "summarize" {
		t.Fatalf("arxiv enricher = %+v", er)
	}
	if fp, ok := er.Parts[1].(model.FilePart); !ok || fp.MediaType != "application/pdf" {
		t.Fatalf("expected attached PDF FilePart, got %#v", er.Parts[1])
	}
}

func TestNewsCommandSourcesAndAI(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/v2ex":
			_, _ = w.Write([]byte(`[{"title":"Go 1.27 发布体验","url":"https://www.v2ex.com/t/1","replies":42,"node":{"name":"go","title":"Go"}}]`))
		case "/hn/top.json":
			_, _ = w.Write([]byte(`[101]`))
		case "/hn/item/101.json":
			_, _ = w.Write([]byte(`{"id":101,"title":"Show HN: Zero-alloc Go parser","url":"https://example.test/hn","score":210,"descendants":38}`))
		case "/gh/search":
			_, _ = w.Write([]byte(`{"items":[{"full_name":"xqm32/rachibot","description":"Go AI bot","language":"Go","stargazers_count":1520,"html_url":"https://github.com/xqm32/rachibot"}]}`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	origV2EX, origHNTop, origHNItem, origGHSearch := v2exHotURL, hnTopStoriesURL, hnItemURLFmt, githubSearchURL
	v2exHotURL = srv.URL + "/v2ex"
	hnTopStoriesURL = srv.URL + "/hn/top.json"
	hnItemURLFmt = srv.URL + "/hn/item/%d.json"
	githubSearchURL = srv.URL + "/gh/search"
	defer func() {
		v2exHotURL, hnTopStoriesURL, hnItemURLFmt, githubSearchURL = origV2EX, origHNTop, origHNItem, origGHSearch
	}()

	d := &Deps{KV: newMemKV(), HTTPClient: srv.Client()}

	// Bare news -> defaults to v2ex short-circuit card
	invV2, _ := dsl.Parse(model.Request{Msg: "news"})
	outV2, err := RunEnrichers(t.Context(), d, invV2)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(model.ResponseText(outV2.(ShortCircuitOutcome).Response), "[Go] Go 1.27 发布体验 (💬 42)") {
		t.Fatalf("news bare = %#v", outV2)
	}

	// news hn card
	invHN, _ := dsl.Parse(model.Request{Msg: "news hn"})
	outHN, err := RunEnrichers(t.Context(), d, invHN)
	if err != nil {
		t.Fatal(err)
	}
	if txt := model.ResponseText(outHN.(ShortCircuitOutcome).Response); !strings.Contains(txt, "Zero-alloc Go parser") || !strings.Contains(txt, "▲210") {
		t.Fatalf("news hn = %q", txt)
	}

	// news gh card
	invGH, _ := dsl.Parse(model.Request{Msg: "news gh"})
	outGH, err := RunEnrichers(t.Context(), d, invGH)
	if err != nil {
		t.Fatal(err)
	}
	if txt := model.ResponseText(outGH.(ShortCircuitOutcome).Response); !strings.Contains(txt, "xqm32/rachibot") || !strings.Contains(txt, "⭐ 1.5k") {
		t.Fatalf("news gh = %q", txt)
	}

	// news hn <prompt> -> AI ContinueOutcome with built-in inline instruction (no extra Redis tag required)
	invAI, _ := dsl.Parse(model.Request{Msg: "/g news hn 挑两条点评"})
	outAI, err := RunEnrichers(t.Context(), d, invAI)
	if err != nil {
		t.Fatal(err)
	}
	cont := outAI.(ContinueOutcome).Delta
	if cont.ExtraTags != nil || len(cont.InlineInstructions) != 1 || *cont.MsgOverride != "挑两条点评" {
		t.Fatalf("unexpected news AI delta: %+v", cont)
	}
	if tp, ok := cont.Parts[0].(model.TextPart); !ok || !strings.Contains(tp.Text, `<news source="hn">`) {
		t.Fatalf("expected <news source=\"hn\"> part, got %#v", cont.Parts[0])
	}
}
