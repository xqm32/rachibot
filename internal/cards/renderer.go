// Package cards handles Genius Invokation TCG card fuzzy-matching and image rendering.
package cards

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
)

var cardsTracer = otel.Tracer("rachibot/cards")

const (
	maxCardRespBytes       = 12 << 20 // 12 MiB
	defaultVersionCacheTTL = 5 * time.Minute
)

// Renderer resolves card names and renders card preview images.
type Renderer struct {
	fuzzyMatchURL   string
	cer             string
	versionURL      string
	renderURL       string
	httpClient      *http.Client
	downloadClient  *http.Client
	versionTTL      time.Duration
	nowFn           func() time.Time
	verMu           sync.Mutex
	cachedVersion   string
	cachedVersionAt time.Time
}

// NewRenderer constructs a card Renderer.
func NewRenderer(fuzzyMatchURL, cer string, httpClient *http.Client) *Renderer {
	if httpClient == nil {
		httpClient = &http.Client{Timeout: 30 * time.Second}
	}
	return &Renderer{
		fuzzyMatchURL:  fuzzyMatchURL,
		cer:            cer,
		versionURL:     "https://beta.play.piovium.org/api/version",
		renderURL:      "https://card-img-renderer.7shengzhaohuan.online/render",
		httpClient:     httpClient,
		downloadClient: httpClient,
		versionTTL:     defaultVersionCacheTTL,
		nowFn:          time.Now,
	}
}

// WithDownloadHTTPClient configures a separate HTTP client (e.g., SSRF-safe public client)
// for downloading the rendered image URL returned by the renderer service.
func (r *Renderer) WithDownloadHTTPClient(c *http.Client) *Renderer {
	if c != nil {
		r.downloadClient = c
	}
	return r
}

type cardRenderRequest struct {
	ID             int     `json:"id"`
	Version        string  `json:"version"`
	AuthorImageURL string  `json:"authorImageUrl"`
	AuthorName     string  `json:"authorName,omitempty"`
	RenderFormat   string  `json:"renderFormat"`
	RenderQuality  float64 `json:"renderQuality"`
	Language       string  `json:"language"`
	DisplayID      bool    `json:"displayId"`
}

type fuzzyMatchResponse struct {
	Matched  bool       `json:"matched"`
	Fallback [][]string `json:"fallback"`
	Query    string     `json:"query"`
}

// RenderCard resolves query and returns either rendered WebP image bytes or fuzzy suggestions.
func (r *Renderer) RenderCard(ctx context.Context, query string, isCHS bool) (imgBytes []byte, suggestions []string, err error) {
	if r == nil || r.fuzzyMatchURL == "" {
		return nil, nil, model.ErrServiceUnavailable("FUZZY_MATCH_URL is not set")
	}
	fuzzy, err := r.fuzzyMatchCard(ctx, query)
	if err != nil {
		return nil, nil, err
	}
	if !fuzzy.Matched {
		if len(fuzzy.Fallback) == 0 {
			return nil, nil, model.ErrMissing(fmt.Sprintf("%s not found", query))
		}
		out := make([]string, 0, len(fuzzy.Fallback))
		for _, pair := range fuzzy.Fallback {
			var name string
			if isCHS && len(pair) > 0 {
				name = strings.TrimSpace(pair[0])
			} else if !isCHS && len(pair) > 1 {
				name = strings.TrimSpace(pair[1])
			}
			if name != "" {
				out = append(out, name)
			}
		}
		if len(out) == 0 {
			return nil, nil, model.ErrMissing(fmt.Sprintf("%s not found", query))
		}
		return nil, out, nil
	}

	id, err := strconv.Atoi(fuzzy.Query)
	if err != nil {
		return nil, nil, fmt.Errorf("invalid card id")
	}
	imgBytes, err = r.renderCardImage(ctx, id, isCHS)
	if err != nil {
		return nil, nil, err
	}
	return imgBytes, nil, nil
}

func (r *Renderer) fuzzyMatchCard(ctx context.Context, query string) (fuzzy fuzzyMatchResponse, err error) {
	ctx, span := cardsTracer.Start(ctx, "cards.fuzzy_match", trace.WithSpanKind(trace.SpanKindClient))
	defer func() { telemetry.EndSpan(span, err) }()

	u, err := url.Parse(r.fuzzyMatchURL)
	if err != nil {
		return fuzzyMatchResponse{}, err
	}
	q := u.Query()
	q.Set("query", query)
	u.RawQuery = q.Encode()

	req, err := http.NewRequestWithContext(ctx, http.MethodGet, u.String(), nil)
	if err != nil {
		return fuzzyMatchResponse{}, err
	}
	resp, err := r.httpClient.Do(req)
	if err != nil {
		return fuzzyMatchResponse{}, err
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()
	if resp.StatusCode >= 400 {
		return fuzzyMatchResponse{}, fmt.Errorf("fuzzy match request failed")
	}
	if err := json.NewDecoder(io.LimitReader(resp.Body, maxCardRespBytes)).Decode(&fuzzy); err != nil {
		return fuzzyMatchResponse{}, err
	}
	return fuzzy, nil
}

func (r *Renderer) renderCardImage(ctx context.Context, id int, isCHS bool) (imgBytes []byte, err error) {
	ctx, span := cardsTracer.Start(ctx, "cards.render",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(attribute.Int("card.id", id), attribute.Bool("card.chs", isCHS)),
	)
	defer func() { telemetry.EndSpan(span, err) }()

	version := "beta"
	authorName := "Latest Beta Version"
	if r.cer != "" {
		v, err := r.resolveGameVersion(ctx)
		if err != nil {
			return nil, err
		}
		version = v
		authorName = ""
	}

	lang := "EN"
	if isCHS {
		lang = "CHS"
	}
	renderPayload, err := json.Marshal(cardRenderRequest{
		ID:             id,
		Version:        version,
		AuthorImageURL: "https://7s-1304005994.cos.ap-singapore.myqcloud.com/clezn.jpg",
		AuthorName:     authorName,
		RenderFormat:   "webp",
		RenderQuality:  0.75,
		Language:       lang,
		DisplayID:      false,
	})
	if err != nil {
		return nil, err
	}
	renderReq, err := http.NewRequestWithContext(ctx, http.MethodPost, r.renderURL, bytes.NewReader(renderPayload))
	if err != nil {
		return nil, err
	}
	renderReq.Header.Set("Content-Type", "application/json")
	renderResp, err := r.httpClient.Do(renderReq)
	if err != nil {
		return nil, err
	}
	defer func() {
		model.DrainBody(renderResp.Body)
		_ = renderResp.Body.Close()
	}()
	if renderResp.StatusCode >= 400 {
		return nil, fmt.Errorf("render request failed: status %d", renderResp.StatusCode)
	}
	var rendered struct {
		URL string `json:"url"`
	}
	if err := json.NewDecoder(io.LimitReader(renderResp.Body, maxCardRespBytes)).Decode(&rendered); err != nil {
		return nil, err
	}
	if strings.TrimSpace(rendered.URL) == "" {
		return nil, fmt.Errorf("render response missing image url")
	}

	imgReq, err := http.NewRequestWithContext(ctx, http.MethodGet, rendered.URL, nil)
	if err != nil {
		return nil, err
	}
	dlClient := r.downloadClient
	if dlClient == nil {
		dlClient = r.httpClient
	}
	imgResp, err := dlClient.Do(imgReq)
	if err != nil {
		return nil, err
	}
	defer func() {
		model.DrainBody(imgResp.Body)
		_ = imgResp.Body.Close()
	}()
	if imgResp.StatusCode >= 400 {
		return nil, fmt.Errorf("fetch rendered image failed: status %d", imgResp.StatusCode)
	}
	imgBytes, err = io.ReadAll(io.LimitReader(imgResp.Body, maxCardRespBytes))
	if err != nil {
		return nil, err
	}
	if len(imgBytes) == 0 {
		return nil, fmt.Errorf("rendered image body is empty")
	}
	return imgBytes, nil
}

func (r *Renderer) resolveGameVersion(ctx context.Context) (string, error) {
	now := r.nowFn()
	r.verMu.Lock()
	if r.cachedVersion != "" && now.Sub(r.cachedVersionAt) < r.versionTTL {
		v := r.cachedVersion
		r.verMu.Unlock()
		return v, nil
	}
	r.verMu.Unlock()

	verReq, err := http.NewRequestWithContext(ctx, http.MethodGet, r.versionURL, nil)
	if err != nil {
		return "", err
	}
	verResp, err := r.httpClient.Do(verReq)
	if err != nil {
		return "", err
	}
	defer func() {
		model.DrainBody(verResp.Body)
		_ = verResp.Body.Close()
	}()
	if verResp.StatusCode >= 400 {
		return "", fmt.Errorf("version request failed: status %d", verResp.StatusCode)
	}
	var v struct {
		CurrentGameVersion string `json:"currentGameVersion"`
	}
	if err := json.NewDecoder(io.LimitReader(verResp.Body, maxCardRespBytes)).Decode(&v); err != nil {
		return "", err
	}

	r.verMu.Lock()
	r.cachedVersion = v.CurrentGameVersion
	r.cachedVersionAt = r.nowFn()
	r.verMu.Unlock()
	return v.CurrentGameVersion, nil
}
