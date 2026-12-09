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
	if _, _, ok := parseGitHubRepo("bad"); ok {
		t.Fatal("single segment should not parse as GitHub repo")
	}

	for _, raw := range []string{"2401.00001", "https://arxiv.org/abs/1706.03762v5", "https://arxiv.org/pdf/hep-th/9901001.pdf"} {
		if id, ok := parseArxivID(raw); !ok || id == "" {
			t.Fatalf("parseArxivID(%q) failed", raw)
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

	// Stage 1: arxiv card
	inv, _ = dsl.Parse(model.Request{Msg: "arxiv 1706.03762v5"})
	r, ok, err = RunShortCircuit(t.Context(), d, inv)
	if err != nil || !ok {
		t.Fatalf("arxiv = (%v, %v, %v)", r, ok, err)
	}
	if text := model.ResponseText(r); !strings.Contains(text, "Attention Is All You Need") || !strings.Contains(text, "Ashish Vaswani") {
		t.Fatalf("unexpected arxiv card:\n%s", text)
	}

	// Stage 2: /g#pdf arxiv 1706.03762v5 summarize
	aiInv, _ := dsl.Parse(model.Request{Msg: "/g#pdf arxiv 1706.03762v5 summarize"})
	outcome, err := RunEnrichers(t.Context(), d, aiInv)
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

func TestTLDRAndV2EXCommands(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/tldr/common/tar.md":
			_, _ = w.Write([]byte("# tar\n\n> Archiving utility.\n\n- Create an archive:\n\n`tar -cf target.tar file1 file2`"))
		case "/v2ex":
			_, _ = w.Write([]byte(`[{"title":"Go 1.27 发布体验","url":"https://www.v2ex.com/t/1","replies":42,"node":{"name":"go","title":"Go"}}]`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	origTLDR, origV2EX := tldrPagesBaseURL, v2exHotURL
	tldrPagesBaseURL = srv.URL + "/tldr"
	v2exHotURL = srv.URL + "/v2ex"
	defer func() {
		tldrPagesBaseURL = origTLDR
		v2exHotURL = origV2EX
	}()

	d := &Deps{KV: newMemKV(), HTTPClient: srv.Client()}

	// tldr common/tar
	inv, _ := dsl.Parse(model.Request{Msg: "tldr tar"})
	r, ok, err := RunShortCircuit(t.Context(), d, inv)
	if err != nil || !ok || !strings.Contains(model.ResponseText(r), "tar -cf target.tar") {
		t.Fatalf("tldr = (%q, %v, %v)", model.ResponseText(r), ok, err)
	}

	// Stage 1 v2ex
	inv, _ = dsl.Parse(model.Request{Msg: "v2ex"})
	r, ok, err = RunShortCircuit(t.Context(), d, inv)
	if err != nil || !ok || !strings.Contains(model.ResponseText(r), "[Go] Go 1.27 发布体验 (💬 42)") {
		t.Fatalf("v2ex = (%q, %v, %v)", model.ResponseText(r), ok, err)
	}

	// Stage 2 /g v2ex summarize
	aiInv, _ := dsl.Parse(model.Request{Msg: "/g v2ex 总结热议"})
	outcome, err := RunEnrichers(t.Context(), d, aiInv)
	if err != nil {
		t.Fatalf("v2ex enricher err=%v", err)
	}
	er := outcome.(ContinueOutcome).Delta
	if len(er.Parts) != 1 || er.MsgOverride == nil || *er.MsgOverride != "总结热议" {
		t.Fatalf("v2ex enricher = %+v", er)
	}
	if tp, ok := er.Parts[0].(model.TextPart); !ok || !strings.Contains(tp.Text, "<v2ex-hot>") {
		t.Fatalf("expected <v2ex-hot> TextPart, got %#v", er.Parts[0])
	}
}
