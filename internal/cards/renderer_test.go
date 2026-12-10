package cards

import (
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/model"
)

func TestRenderCardMatchAndFallback(t *testing.T) {
	var srvURL string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/fuzzy":
			switch r.URL.Query().Get("query") {
			case "amber":
				_ = json.NewEncoder(w).Encode(fuzzyMatchResponse{Matched: true, Query: "1101"})
			default:
				_ = json.NewEncoder(w).Encode(fuzzyMatchResponse{
					Matched:  false,
					Fallback: [][]string{{"安柏", "Amber"}, {"凯亚", "Kaeya"}},
				})
			}
		case "/render":
			_ = json.NewEncoder(w).Encode(map[string]string{"url": srvURL + "/img.webp"})
		case "/img.webp":
			_, _ = w.Write([]byte("webp-bytes"))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()
	srvURL = srv.URL

	ren := NewRenderer(srv.URL+"/fuzzy", "", srv.Client())
	ren.renderURL = srv.URL + "/render"

	img, suggestions, err := ren.RenderCard(t.Context(), "amber", true)
	if err != nil || len(suggestions) != 0 || string(img) != "webp-bytes" {
		t.Fatalf("matched = (img=%q, sug=%v, err=%v)", string(img), suggestions, err)
	}

	img, suggestions, err = ren.RenderCard(t.Context(), "amb", false)
	if err != nil || img != nil || !reflect.DeepEqual(suggestions, []string{"Amber", "Kaeya"}) {
		t.Fatalf("fallback = (img=%v, sug=%v, err=%v)", img, suggestions, err)
	}
}

func TestRenderCardEdgeErrors(t *testing.T) {
	var srvURL string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/fuzzy":
			switch r.URL.Query().Get("query") {
			case "empty_fb":
				_ = json.NewEncoder(w).Encode(fuzzyMatchResponse{
					Matched:  false,
					Fallback: [][]string{{"", "  "}, {"  "}},
				})
			case "empty_url":
				_ = json.NewEncoder(w).Encode(fuzzyMatchResponse{Matched: true, Query: "1102"})
			case "empty_img":
				_ = json.NewEncoder(w).Encode(fuzzyMatchResponse{Matched: true, Query: "1103"})
			}
		case "/render_empty_url":
			_ = json.NewEncoder(w).Encode(map[string]string{"url": "  "})
		case "/render_empty_img":
			_ = json.NewEncoder(w).Encode(map[string]string{"url": srvURL + "/empty.webp"})
		case "/empty.webp":
			w.WriteHeader(http.StatusOK)
		}
	}))
	defer srv.Close()
	srvURL = srv.URL

	ren := NewRenderer(srv.URL+"/fuzzy", "", srv.Client())
	if _, _, err := ren.RenderCard(t.Context(), "empty_fb", false); !errors.Is(err, model.ErrNotFound) {
		t.Fatalf("empty fallback err = %v, want ErrNotFound", err)
	}

	ren.renderURL = srv.URL + "/render_empty_url"
	if _, _, err := ren.RenderCard(t.Context(), "empty_url", true); err == nil || !strings.Contains(err.Error(), "missing image url") {
		t.Fatalf("empty url err = %v, want missing image url", err)
	}

	ren.renderURL = srv.URL + "/render_empty_img"
	if _, _, err := ren.RenderCard(t.Context(), "empty_img", true); err == nil || !strings.Contains(err.Error(), "empty") {
		t.Fatalf("empty image err = %v, want empty body error", err)
	}
}

func TestRendererVersionCacheAndDownloadClient(t *testing.T) {
	var versionHits atomic.Int32
	var dlHits atomic.Int32

	var apiURL, dlURL string
	apiSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/fuzzy":
			_ = json.NewEncoder(w).Encode(fuzzyMatchResponse{Matched: true, Query: "1101"})
		case "/version":
			versionHits.Add(1)
			_ = json.NewEncoder(w).Encode(map[string]string{"currentGameVersion": "5.2.0"})
		case "/render":
			_ = json.NewEncoder(w).Encode(map[string]string{"url": dlURL + "/card.webp"})
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer apiSrv.Close()
	apiURL = apiSrv.URL

	dlSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/card.webp" {
			dlHits.Add(1)
			_, _ = w.Write([]byte("dl-webp"))
			return
		}
		w.WriteHeader(http.StatusNotFound)
	}))
	defer dlSrv.Close()
	dlURL = dlSrv.URL

	now := time.Date(2026, 6, 1, 12, 0, 0, 0, time.UTC)
	ren := NewRenderer(apiURL+"/fuzzy", "cer-enabled", apiSrv.Client()).
		WithDownloadHTTPClient(dlSrv.Client())
	ren.versionURL = apiURL + "/version"
	ren.renderURL = apiURL + "/render"
	ren.nowFn = func() time.Time { return now }

	for range 2 {
		img, _, err := ren.RenderCard(t.Context(), "amber", true)
		if err != nil || string(img) != "dl-webp" {
			t.Fatalf("RenderCard = (%q, %v), want dl-webp", string(img), err)
		}
		now = now.Add(time.Minute)
	}
	if got := versionHits.Load(); got != 1 {
		t.Fatalf("/version hits = %d within TTL, want 1", got)
	}
	if got := dlHits.Load(); got != 2 {
		t.Fatalf("download client hits = %d, want 2", got)
	}

	// Advancing past 5m TTL refreshes /version.
	now = now.Add(5 * time.Minute)
	if _, _, err := ren.RenderCard(t.Context(), "amber", true); err != nil {
		t.Fatalf("RenderCard after TTL = %v", err)
	}
	if got := versionHits.Load(); got != 2 {
		t.Fatalf("/version hits after TTL expiry = %d, want 2", got)
	}
}
