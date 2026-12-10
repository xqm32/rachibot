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
	"github.com/xqm32/rachibot/internal/netguard"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
	"golang.org/x/sync/singleflight"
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
	verGroup        singleflight.Group
	cachedVersion   string
	cachedVersionAt time.Time
}

// NewRenderer constructs a card Renderer with an SSRF-hardened default download client.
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
		downloadClient: netguard.NewSafePublicHTTPClient(20 * time.Second),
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
			switch {
			case len(pair) == 0:
			case isCHS:
				name = strings.TrimSpace(pair[0])
			case len(pair) > 1:
				name = strings.TrimSpace(pair[1])
				if name == "" {
					name = strings.TrimSpace(pair[0])
				}
			default:
				name = strings.TrimSpace(pair[0])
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

func (r *Renderer) doJSON(ctx context.Context, method, targetURL string, reqBody, dst any) error {
	var body io.Reader
	if reqBody != nil {
		payload, err := json.Marshal(reqBody)
		if err != nil {
			return err
		}
		body = bytes.NewReader(payload)
	}
	req, err := http.NewRequestWithContext(ctx, method, targetURL, body)
	if err != nil {
		return err
	}
	if reqBody != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	resp, err := r.httpClient.Do(req)
	if err != nil {
		return err
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()
	if resp.StatusCode >= 400 {
		return httpStatusDomainError("cards request", resp.StatusCode)
	}
	return json.NewDecoder(io.LimitReader(resp.Body, maxCardRespBytes)).Decode(dst)
}

func httpStatusDomainError(op string, statusCode int) error {
	msg := fmt.Sprintf("%s failed: status %d", op, statusCode)
	return model.WrapDomainError(model.DomainKindForStatus(statusCode), msg, model.NewHTTPError(statusCode, msg))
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

	if err := r.doJSON(ctx, http.MethodGet, u.String(), nil, &fuzzy); err != nil {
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
	var rendered struct {
		URL string `json:"url"`
	}
	if err := r.doJSON(ctx, http.MethodPost, r.renderURL, cardRenderRequest{
		ID:             id,
		Version:        version,
		AuthorImageURL: "https://7s-1304005994.cos.ap-singapore.myqcloud.com/clezn.jpg",
		AuthorName:     authorName,
		RenderFormat:   "webp",
		RenderQuality:  0.75,
		Language:       lang,
		DisplayID:      false,
	}, &rendered); err != nil {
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
		dlClient = netguard.NewSafePublicHTTPClient(20 * time.Second)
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
		return nil, httpStatusDomainError("fetch rendered image", imgResp.StatusCode)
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
	if err := ctx.Err(); err != nil {
		return "", err
	}
	now := r.nowFn()
	r.verMu.Lock()
	if r.cachedVersion != "" && now.Sub(r.cachedVersionAt) < r.versionTTL {
		v := r.cachedVersion
		r.verMu.Unlock()
		return v, nil
	}
	r.verMu.Unlock()

	ch := r.verGroup.DoChan("version", func() (any, error) {
		r.verMu.Lock()
		if r.cachedVersion != "" && r.nowFn().Sub(r.cachedVersionAt) < r.versionTTL {
			v := r.cachedVersion
			r.verMu.Unlock()
			return v, nil
		}
		r.verMu.Unlock()

		fetchCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 15*time.Second)
		defer cancel()
		var v struct {
			CurrentGameVersion string `json:"currentGameVersion"`
		}
		if err := r.doJSON(fetchCtx, http.MethodGet, r.versionURL, nil, &v); err != nil {
			return "", err
		}

		r.verMu.Lock()
		r.cachedVersion = v.CurrentGameVersion
		r.cachedVersionAt = r.nowFn()
		r.verMu.Unlock()
		return v.CurrentGameVersion, nil
	})

	select {
	case <-ctx.Done():
		return "", ctx.Err()
	case res := <-ch:
		if res.Err != nil {
			return "", res.Err
		}
		v, _ := res.Val.(string)
		return v, nil
	}
}
