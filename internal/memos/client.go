// Package memos provides a REST client for Memos unversioned /api endpoints.
package memos

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
)

var memosTracer = otel.Tracer("rachibot/memos")

// ErrNotConfigured is returned when MEMOS_URL is empty.
var ErrNotConfigured = model.ErrServiceUnavailable("memos is not configured")

// Client communicates with a Memos instance via its unversioned /api REST endpoints.
type Client struct {
	baseURL    string
	token      string
	httpClient *http.Client
}

// NewClient constructs a Memos client.
func NewClient(baseURL, token string, httpClient *http.Client) *Client {
	if httpClient == nil {
		httpClient = &http.Client{Timeout: 30 * time.Second}
	}
	return &Client{
		baseURL:    strings.TrimRight(baseURL, "/"),
		token:      token,
		httpClient: httpClient,
	}
}

// BaseURL returns the configured Memos base URL without a trailing slash.
func (c *Client) BaseURL() string {
	return c.baseURL
}

// Configured reports whether Memos integration is configured.
func (c *Client) Configured() bool {
	return c != nil && c.baseURL != ""
}

// MemoURL builds the full web URL for a memo resource name (e.g. "memos/abc").
func (c *Client) MemoURL(name string) string {
	if c.baseURL == "" || name == "" {
		return ""
	}
	return c.baseURL + "/" + strings.TrimLeft(name, "/")
}

type memoPayload struct {
	State      string `json:"state,omitempty"`
	Content    string `json:"content"`
	Visibility string `json:"visibility,omitempty"`
}

type memoResponse struct {
	Name    string `json:"name"`
	Content string `json:"content"`
}

// Create creates a new public memo and returns its resource name (e.g. "memos/123").
func (c *Client) Create(ctx context.Context, content string) (name string, err error) {
	if !c.Configured() {
		return "", ErrNotConfigured
	}
	ctx, span := memosTracer.Start(ctx, "memos.create", trace.WithSpanKind(trace.SpanKindClient))
	defer func() {
		if name != "" {
			span.SetAttributes(attribute.String("memos.name", name))
		}
		telemetry.EndSpan(span, err)
	}()
	var out memoResponse
	err = c.doJSON(ctx, http.MethodPost, "/api/memos", memoPayload{
		State:      "NORMAL",
		Content:    content,
		Visibility: "PUBLIC",
	}, &out)
	if err != nil {
		return "", err
	}
	if strings.TrimSpace(out.Name) == "" {
		err = model.ErrServiceUnavailable("memos create returned empty memo name")
		return "", err
	}
	return out.Name, nil
}

// PatchContent updates the content of an existing memo.
func (c *Client) PatchContent(ctx context.Context, name, content string) error {
	if !c.Configured() {
		return ErrNotConfigured
	}
	cleanName, err := validateMemoName(name)
	if err != nil {
		return err
	}
	ctx, span := memosTracer.Start(ctx, "memos.patch",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(attribute.String("memos.name", cleanName)),
	)
	path := "/api/" + cleanName + "?updateMask=content"
	err = c.doJSON(ctx, http.MethodPatch, path, memoPayload{Content: content}, nil)
	telemetry.EndSpan(span, err)
	return err
}

// GetContent fetches the content of a memo by its resource name (e.g. "memos/123").
func (c *Client) GetContent(ctx context.Context, name string) (string, error) {
	if !c.Configured() {
		return "", ErrNotConfigured
	}
	cleanName, err := validateMemoName(name)
	if err != nil {
		return "", err
	}
	ctx, span := memosTracer.Start(ctx, "memos.get",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(attribute.String("memos.name", cleanName)),
	)
	path := "/api/" + cleanName
	var out memoResponse
	err = c.doJSON(ctx, http.MethodGet, path, nil, &out)
	telemetry.EndSpan(span, err)
	if err != nil {
		return "", err
	}
	return out.Content, nil
}

// CreateComment posts a public comment onto an existing memo.
func (c *Client) CreateComment(ctx context.Context, name, content string) error {
	if !c.Configured() {
		return ErrNotConfigured
	}
	cleanName, err := validateMemoName(name)
	if err != nil {
		return err
	}
	ctx, span := memosTracer.Start(ctx, "memos.create_comment",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(attribute.String("memos.name", cleanName)),
	)
	path := "/api/" + cleanName + "/comments"
	err = c.doJSON(ctx, http.MethodPost, path, memoPayload{
		State:      "NORMAL",
		Content:    content,
		Visibility: "PUBLIC",
	}, nil)
	telemetry.EndSpan(span, err)
	return err
}

func validateMemoName(name string) (string, error) {
	rest, ok := strings.CutPrefix(name, "memos/")
	if !ok || rest == "" || rest == "." || rest == ".." ||
		strings.Contains(rest, "..") ||
		strings.ContainsAny(rest, "/\\?# \t\r\n") {
		return "", model.ErrBadInput(fmt.Sprintf("invalid memo name %q", name))
	}
	return "memos/" + rest, nil
}

const maxMemosResponseBytes = 10 << 20 // 10 MiB

func (c *Client) doJSON(ctx context.Context, method, path string, reqBody any, out any) error {
	var body io.Reader
	if reqBody != nil {
		data, err := json.Marshal(reqBody)
		if err != nil {
			return err
		}
		body = bytes.NewReader(data)
	}
	req, err := http.NewRequestWithContext(ctx, method, c.baseURL+path, body)
	if err != nil {
		return err
	}
	if c.token != "" {
		req.Header.Set("Authorization", "Bearer "+c.token)
	}
	if reqBody != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	resp, err := c.httpClient.Do(req)
	if err != nil {
		return mapTransportError(err)
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()
	respBytes, err := io.ReadAll(io.LimitReader(resp.Body, maxMemosResponseBytes+1))
	if err != nil {
		return mapTransportError(err)
	}
	if int64(len(respBytes)) > maxMemosResponseBytes {
		return model.ErrServiceUnavailable(fmt.Sprintf("memos response exceeds %d bytes limit", maxMemosResponseBytes))
	}
	if resp.StatusCode >= 400 {
		raw := strings.TrimSpace(string(respBytes))
		cause := fmt.Errorf("memos %s %s: status %d: %s", method, path, resp.StatusCode, raw)
		msg := model.ExtractErrorMessage(raw)
		if msg == "" {
			msg = fmt.Sprintf("memos request failed (status %d)", resp.StatusCode)
		} else {
			msg = fmt.Sprintf("memos error (%d): %s", resp.StatusCode, msg)
		}
		return model.WrapDomainError(model.DomainKindForStatus(resp.StatusCode), msg, cause)
	}
	if out != nil && len(respBytes) > 0 {
		if err := json.Unmarshal(respBytes, out); err != nil {
			return model.WrapDomainError(model.ErrUnavailable, "invalid memos response", err)
		}
	}
	return nil
}

func mapTransportError(err error) error {
	if err == nil {
		return nil
	}
	if errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded) {
		return err
	}
	msg := model.ExtractErrorMessage(err.Error())
	if msg == "" {
		msg = "memos request failed"
	}
	return model.WrapDomainError(model.ErrUnavailable, msg, err)
}
