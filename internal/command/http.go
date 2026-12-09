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

func fetchBytes(ctx context.Context, client *http.Client, method, targetURL string, reqBody []byte, headers map[string]string, maxBytes int64) ([]byte, error) {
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
	resp, err := client.Do(req)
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
	data, err := fetchBytes(ctx, client, method, targetURL, reqBody, headers, maxBytes)
	if err != nil {
		return zero, err
	}
	var out T
	if err := json.Unmarshal(data, &out); err != nil {
		return zero, err
	}
	return out, nil
}
