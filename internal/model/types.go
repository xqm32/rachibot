// Package model defines core domain types and pure utility helpers shared across rachibot.
package model

import (
	"io"
	"log/slog"
	"regexp"

	"github.com/google/uuid"
)

// Request represents an incoming bot/HTTP command payload.
type Request struct {
	QQ    string `json:"qq,omitempty"`
	Group string `json:"group,omitempty"`
	Msg   string `json:"msg"`
	Ref   string `json:"ref,omitempty"`
	Image string `json:"image,omitempty"`
}

// Response represents the unified result of handling a Request.
type Response struct {
	Body   string
	Images int
	JSON   any
}

// HTTPError represents an error with an explicit HTTP status code.
type HTTPError struct {
	Code    int
	Message string
	Cause   error
}

func (e *HTTPError) Error() string {
	return e.Message
}

// Unwrap returns the underlying cause error if present.
func (e *HTTPError) Unwrap() error {
	return e.Cause
}

// LogValue formats the HTTPError as a structured slog group for JSON logging.
func (e *HTTPError) LogValue() slog.Value {
	attrs := make([]slog.Attr, 0, 3)
	attrs = append(attrs,
		slog.Int("code", e.Code),
		slog.String("message", e.Message),
	)
	if e.Cause != nil {
		attrs = append(attrs, slog.Any("cause", e.Cause))
	}
	return slog.GroupValue(attrs...)
}

// NewHTTPError constructs an HTTPError.
func NewHTTPError(code int, msg string) error {
	return &HTTPError{Code: code, Message: msg}
}

// NewHTTPErrorWithCause constructs an HTTPError retaining the underlying cause for logging.
func NewHTTPErrorWithCause(code int, msg string, cause error) error {
	return &HTTPError{Code: code, Message: msg, Cause: cause}
}

// Part represents a single content part inside a conversation message.
type Part struct {
	Type      string `json:"type"` // "text" | "file"
	Text      string `json:"text,omitempty"`
	URL       string `json:"url,omitempty"`
	MediaType string `json:"mediaType,omitempty"`
}

// Message represents a normalized multi-turn conversation message stored in Redis.
type Message struct {
	Role  string `json:"role"` // "user" | "assistant" | "system" | "tool"
	Parts []Part `json:"parts"`
}

// ImageFile holds a generated image payload returned by an AI provider.
type ImageFile struct {
	MediaType string
	Data      []byte
}

// CatalogEntry describes a model entry returned by a catalog provider.
type CatalogEntry struct {
	ID              string
	PromptPrice     string
	CompletionPrice string
	Raw             any
}

// DrainBody discards up to 64 KiB from r so persistent HTTP/1.1 connections
// can be reused by the Transport before the caller closes the body.
func DrainBody(r io.Reader) {
	if r == nil {
		return
	}
	_, _ = io.Copy(io.Discard, io.LimitReader(r, 64<<10))
}

// UUIDv7 generates an RFC 9562 version 7 UUID string.
func UUIDv7() (string, error) {
	id, err := uuid.NewV7()
	if err != nil {
		return "", err
	}
	return id.String(), nil
}

var ansiRegex = regexp.MustCompile(`\x1b\[[0-9;]*[a-zA-Z]`)

// StripANSI removes ANSI escape sequences from s.
func StripANSI(s string) string {
	return ansiRegex.ReplaceAllString(s, "")
}

// TruncateRunes truncates s to at most maxRunes Unicode code points in O(maxRunes)
// time and zero heap allocations, never splitting multi-byte UTF-8 sequences.
func TruncateRunes(s string, maxRunes int) string {
	if maxRunes <= 0 {
		return ""
	}
	count := 0
	for i := range s {
		if count == maxRunes {
			return s[:i]
		}
		count++
	}
	return s
}
