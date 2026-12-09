package cards

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"reflect"
	"testing"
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
