package cards

import (
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"testing"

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
