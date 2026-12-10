package command

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"strings"
	"sync"
	"time"

	"github.com/xqm32/rachibot/internal/model"
)

var defaultCommandHTTPClient = sync.OnceValue(func() *http.Client {
	return &http.Client{Timeout: 30 * time.Second}
})

type upstreamHTTPError struct {
	status int
	domain error
	cause  error
}

func (e *upstreamHTTPError) Error() string { return e.domain.Error() }

func (e *upstreamHTTPError) Unwrap() []error { return []error{e.domain, e.cause} }

func (e *upstreamHTTPError) HTTPStatusCode() int { return e.status }

func newUpstreamHTTPError(status int, targetURL string, rawBody []byte) error {
	raw := strings.TrimSpace(string(rawBody))
	cause := fmt.Errorf("request %s failed with status %d: %s", targetURL, status, raw)
	msg := model.ExtractErrorMessage(raw)
	if msg == "" {
		msg = fmt.Sprintf("upstream request failed (status %d)", status)
	}
	var domain error
	switch status {
	case http.StatusTooManyRequests:
		domain = model.ErrTooManyRequests(msg)
	case http.StatusNotFound:
		domain = model.ErrMissing(msg)
	default:
		// Upstream 400/401/403/5xx are integration or upstream errors, never downstream client errors.
		domain = model.ErrServiceUnavailable(msg)
	}
	return &upstreamHTTPError{status: status, domain: domain, cause: cause}
}

func doRequest(ctx context.Context, client *http.Client, method, targetURL string, reqBody []byte, headers map[string]string) (*http.Response, error) {
	if client == nil {
		client = defaultCommandHTTPClient()
	}
	var bodyReader io.Reader
	if reqBody != nil {
		bodyReader = bytes.NewReader(reqBody)
	}
	req, err := http.NewRequestWithContext(ctx, method, targetURL, bodyReader)
	if err != nil {
		return nil, err
	}
	for k, v := range headers {
		req.Header.Set(k, v)
	}
	return client.Do(req)
}

func fetchBytes(ctx context.Context, client *http.Client, targetURL string, headers map[string]string) ([]byte, error) {
	resp, err := doRequest(ctx, client, http.MethodGet, targetURL, nil, headers)
	if err != nil {
		return nil, err
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()

	data, err := io.ReadAll(io.LimitReader(resp.Body, maxShortRespBytes))
	if err != nil {
		return nil, err
	}
	if resp.StatusCode >= 400 {
		return nil, newUpstreamHTTPError(resp.StatusCode, targetURL, data)
	}
	return data, nil
}

func fetchJSON[T any](ctx context.Context, client *http.Client, method, targetURL string, reqBody []byte, headers map[string]string, maxBytes int64) (T, error) {
	var zero T
	resp, err := doRequest(ctx, client, method, targetURL, reqBody, headers)
	if err != nil {
		return zero, err
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()

	if resp.StatusCode >= 400 {
		data, readErr := io.ReadAll(io.LimitReader(resp.Body, 64<<10))
		if readErr != nil {
			return zero, readErr
		}
		return zero, newUpstreamHTTPError(resp.StatusCode, targetURL, data)
	}

	var out T
	if err := json.NewDecoder(io.LimitReader(resp.Body, maxBytes)).Decode(&out); err != nil {
		return zero, err
	}
	return out, nil
}
