package command

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"strings"

	"github.com/xqm32/rachibot/internal/model"
)

func doRequest(ctx context.Context, client *http.Client, method, targetURL string, reqBody []byte, headers map[string]string) (*http.Response, error) {
	if client == nil {
		client = http.DefaultClient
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

func fetchBytes(ctx context.Context, client *http.Client, method, targetURL string, reqBody []byte, headers map[string]string, maxBytes int64) ([]byte, error) {
	resp, err := doRequest(ctx, client, method, targetURL, reqBody, headers)
	if err != nil {
		return nil, err
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()

	data, err := io.ReadAll(io.LimitReader(resp.Body, maxBytes))
	if err != nil {
		return nil, err
	}
	if resp.StatusCode >= 400 {
		raw := strings.TrimSpace(string(data))
		cause := fmt.Errorf("request %s failed with status %d: %s", targetURL, resp.StatusCode, raw)
		msg := model.ExtractErrorMessage(raw)
		if msg == "" {
			msg = fmt.Sprintf("upstream request failed (status %d)", resp.StatusCode)
		}
		return nil, model.NewHTTPErrorWithCause(resp.StatusCode, msg, cause)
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
		raw := strings.TrimSpace(string(data))
		cause := fmt.Errorf("request %s failed with status %d: %s", targetURL, resp.StatusCode, raw)
		msg := model.ExtractErrorMessage(raw)
		if msg == "" {
			msg = fmt.Sprintf("upstream request failed (status %d)", resp.StatusCode)
		}
		return zero, model.NewHTTPErrorWithCause(resp.StatusCode, msg, cause)
	}

	var out T
	if err := json.NewDecoder(io.LimitReader(resp.Body, maxBytes)).Decode(&out); err != nil {
		return zero, err
	}
	return out, nil
}
