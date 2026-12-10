// Package opencode implements the OpenCode v2 HTTP session provider adapter.
package opencode

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/provider"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
)

var opencodeTracer = otel.Tracer("rachibot/provider/opencode")

// Provider implements provider.Provider against an OpenCode v2 HTTP server.
// Wire protocol matches @opencode/client v2.4.6:
//   - POST /api/session
//   - POST /api/session/{id}/prompt
//   - POST /api/experimental/session/{id}/wait
//   - GET  /api/session/{id}/message?type=assistant&order=desc&limit=1
type Provider struct {
	baseURL    string
	authHeader string
	httpClient *http.Client
}

// NewProvider constructs an OpenCode v2 HTTP provider.
func NewProvider(baseURL, serverPassword string, httpClient *http.Client) *Provider {
	if httpClient == nil {
		httpClient = provider.DefaultHTTPClient()
	}
	var authHeader string
	if serverPassword != "" {
		creds := base64.StdEncoding.EncodeToString([]byte("opencode:" + serverPassword))
		authHeader = "Basic " + creds
	}
	return &Provider{
		baseURL:    strings.TrimRight(baseURL, "/"),
		authHeader: authHeader,
		httpClient: httpClient,
	}
}

type createSessionRequest struct {
	Agent string       `json:"agent"`
	Model sessionModel `json:"model"`
}

type sessionModel struct {
	ProviderID string `json:"providerID"`
	ID         string `json:"id"`
	Variant    string `json:"variant,omitempty"`
}

type sessionResponse struct {
	Data struct {
		ID string `json:"id"`
	} `json:"data"`
	ID string `json:"id"`
}

type promptRequest struct {
	Text string `json:"text"`
}

type messageListResponse struct {
	Data []assistantMessage `json:"data"`
}

type assistantMessage struct {
	Type    string        `json:"type"`
	Error   *messageError `json:"error,omitempty"`
	Content []messagePart `json:"content"`
}

type messageError struct {
	Message string `json:"message"`
}

type messagePart struct {
	Type string `json:"type"`
	Text string `json:"text"`
}

// Generate creates a session, submits a prompt, waits for idle, and returns the assistant text.
func (p *Provider) Generate(ctx context.Context, req provider.OpenCodeRequest) (out provider.GenerateResult, err error) {
	if p.baseURL == "" {
		return provider.GenerateResult{}, model.ErrServiceUnavailable("OPENCODE_URL is not set")
	}
	if req.Target.Model == "" {
		return provider.GenerateResult{}, model.ErrBadInput("no model specified")
	}

	ctx, span := opencodeTracer.Start(ctx, "opencode.generate",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(
			attribute.String("gen_ai.provider.name", "opencode"),
			attribute.String("gen_ai.operation.name", "session"),
			attribute.String("gen_ai.request.model", req.Target.Provider+"/"+req.Target.Model),
			attribute.String("rachibot.variant", req.Target.Variant),
		),
	)
	defer func() { telemetry.EndSpan(span, err) }()

	var sessResp sessionResponse
	err = p.doJSON(ctx, http.MethodPost, "/api/session", createSessionRequest{
		Agent: "piovium",
		Model: sessionModel{
			ProviderID: req.Target.Provider,
			ID:         req.Target.Model,
			Variant:    req.Target.Variant,
		},
	}, &sessResp)
	if err != nil {
		return provider.GenerateResult{}, err
	}
	sessionID := sessResp.Data.ID
	if sessionID == "" {
		sessionID = sessResp.ID
	}
	if sessionID == "" {
		return provider.GenerateResult{}, model.ErrServiceUnavailable("empty opencode session id")
	}
	span.SetAttributes(attribute.String("opencode.session_id", sessionID))

	promptText := req.RawMsg
	if req.RawRef != "" {
		promptText = req.RawRef + "\n---\n" + req.RawMsg
	}

	escapedID := url.PathEscape(sessionID)
	err = p.doJSON(ctx, http.MethodPost, "/api/session/"+escapedID+"/prompt", promptRequest{
		Text: promptText,
	}, nil)
	if err != nil {
		return provider.GenerateResult{}, err
	}

	err = p.doJSON(ctx, http.MethodPost, "/api/experimental/session/"+escapedID+"/wait", nil, nil)
	if err != nil {
		if ctx.Err() != nil {
			abortCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 3*time.Second)
			_ = p.doJSON(abortCtx, http.MethodPost, "/api/session/"+escapedID+"/abort", nil, nil)
			cancel()
		}
		return provider.GenerateResult{}, err
	}

	var listResp messageListResponse
	err = p.doJSON(ctx, http.MethodGet, "/api/session/"+escapedID+"/message?type=assistant&order=desc&limit=1", nil, &listResp)
	if err != nil {
		return provider.GenerateResult{}, err
	}
	if len(listResp.Data) == 0 {
		return provider.GenerateResult{}, model.ErrMissing("no assistant message found")
	}

	last := listResp.Data[0]
	if last.Type != "assistant" {
		return provider.GenerateResult{}, model.ErrServiceUnavailable("last message is not from assistant")
	}
	if last.Error != nil && last.Error.Message != "" {
		return provider.GenerateResult{}, model.ErrServiceUnavailable(last.Error.Message)
	}

	texts := make([]string, 0, len(last.Content))
	for _, part := range last.Content {
		if part.Type == "text" {
			texts = append(texts, part.Text)
		}
	}

	modelID := "opencode/" + req.Target.Provider + "/" + req.Target.Model
	if req.Target.Variant != "" {
		modelID += "$" + req.Target.Variant
	}
	span.SetAttributes(attribute.String("gen_ai.response.model", modelID))

	return provider.GenerateResult{
		Text:    strings.Join(texts, "\n\n"),
		ModelID: modelID,
	}, nil
}

const maxOpenCodeResponseBytes = 10 << 20 // 10 MiB

func (p *Provider) doJSON(ctx context.Context, method, path string, reqBody any, out any) error {
	var body io.Reader
	if reqBody != nil {
		data, err := json.Marshal(reqBody)
		if err != nil {
			return err
		}
		body = bytes.NewReader(data)
	}
	req, err := http.NewRequestWithContext(ctx, method, p.baseURL+path, body)
	if err != nil {
		return err
	}
	if p.authHeader != "" {
		req.Header.Set("Authorization", p.authHeader)
	}
	if reqBody != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	resp, err := p.httpClient.Do(req)
	if err != nil {
		return mapTransportError(err)
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()
	respBytes, err := io.ReadAll(io.LimitReader(resp.Body, maxOpenCodeResponseBytes+1))
	if err != nil {
		return mapTransportError(err)
	}
	if int64(len(respBytes)) > maxOpenCodeResponseBytes {
		return model.ErrServiceUnavailable(fmt.Sprintf("opencode response exceeds %d bytes limit", maxOpenCodeResponseBytes))
	}
	if resp.StatusCode >= 400 {
		raw := strings.TrimSpace(string(respBytes))
		cause := fmt.Errorf("opencode %s %s: status %d: %s", method, path, resp.StatusCode, raw)
		msg := model.ExtractErrorMessage(raw)
		if msg == "" {
			msg = fmt.Sprintf("opencode request failed (status %d)", resp.StatusCode)
		} else {
			msg = fmt.Sprintf("opencode error (%d): %s", resp.StatusCode, msg)
		}
		return model.WrapDomainError(model.DomainKindForStatus(resp.StatusCode), msg, cause)
	}
	if out != nil && len(respBytes) > 0 {
		if err := json.Unmarshal(respBytes, out); err != nil {
			return model.WrapDomainError(model.ErrUnavailable, "invalid opencode response", err)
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
		msg = "opencode request failed"
	}
	return model.WrapDomainError(model.ErrUnavailable, msg, err)
}
