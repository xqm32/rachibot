// Package model defines core domain types and pure utility helpers shared across rachibot.
package model

import (
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"strings"

	"github.com/google/uuid"
)

// Request represents an incoming bot/HTTP command payload.
type Request struct {
	QQ        string `json:"qq,omitempty"`
	Group     string `json:"group,omitempty"`
	Msg       string `json:"msg"`
	Ref       string `json:"ref,omitempty"`
	RefAuthor string `json:"ref_author,omitempty"`
	Image     string `json:"image,omitempty"`
	ImageData []byte `json:"-"`
	ImageMIME string `json:"-"`
}

// Response is a sealed Sum Type representing the unified result of handling a Request.
// Concrete variants are TextResponse, JSONResponse, and ImagesResponse.
type Response interface {
	isResponse()
}

// ActionButton defines an inline interactive button attached to a Telegram response.
type ActionButton struct {
	Label string
	Data  string
}

// TextResponse represents a plain-text response body with optional interactive buttons.
type TextResponse struct {
	Text    string
	Buttons [][]ActionButton
}

func (TextResponse) isResponse() {}

// JSONResponse represents a structured JSON response payload.
type JSONResponse struct {
	Value any
}

func (JSONResponse) isResponse() {}

// ImagesResponse represents one or more generated image URLs and optional accompanying text.
type ImagesResponse struct {
	URLs []string
	Text string
}

func (ImagesResponse) isResponse() {}

// ResponseText extracts a plain-text representation from r for text-only channels (e.g., Memos).
func ResponseText(r Response) string {
	switch v := r.(type) {
	case nil:
		return ""
	case TextResponse:
		return v.Text
	case ImagesResponse:
		urls := strings.Join(v.URLs, "\n")
		txt := strings.TrimSpace(v.Text)
		if txt == "" {
			return urls
		}
		if urls == "" {
			return txt
		}
		return urls + "\n\n" + txt
	case JSONResponse:
		if raw, err := json.Marshal(v.Value); err == nil {
			return string(raw)
		}
		return ""
	}
	return ""
}

// HTTPError represents an error with an explicit HTTP status code.
type HTTPError struct {
	Code    int
	Message string
	Cause   error
}

func (e *HTTPError) Error() string {
	if e == nil {
		return ""
	}
	return e.Message
}

// Unwrap returns the underlying cause error if present.
func (e *HTTPError) Unwrap() error {
	if e == nil {
		return nil
	}
	return e.Cause
}

// LogValue formats the HTTPError as a structured slog group for JSON logging.
func (e *HTTPError) LogValue() slog.Value {
	if e == nil {
		return slog.GroupValue()
	}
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

// Part is a sealed Sum Type representing a single content part inside a Message.
// Concrete variants are TextPart, FilePart, and InlineFilePart.
type Part interface {
	isPart()
}

// TextPart represents a plain-text content part.
type TextPart struct {
	Text string
}

func (TextPart) isPart() {}

// FilePart represents an external URL or data-URL file attachment.
type FilePart struct {
	URL       string
	MediaType string
}

func (FilePart) isPart() {}

// InlineFilePart represents an in-memory binary attachment (e.g., multipart upload)
// passed directly to providers without an intermediate base64 string round-trip.
type InlineFilePart struct {
	Data      []byte
	MediaType string
}

func (InlineFilePart) isPart() {}

type wirePart struct {
	Type      string `json:"type"`
	Text      string `json:"text,omitempty"`
	URL       string `json:"url,omitempty"`
	MediaType string `json:"mediaType,omitempty"`
}

// Role identifies the speaker role of a normalized conversation message.
type Role string

// Canonical conversation message roles.
const (
	RoleUser      Role = "user"
	RoleAssistant Role = "assistant"
	RoleSystem    Role = "system"
	RoleTool      Role = "tool"
)

// ParseRole parses a wire role string into a canonical Role, accepting legacy Gemini "model".
func ParseRole(raw string) (Role, error) {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "user":
		return RoleUser, nil
	case "assistant", "model":
		return RoleAssistant, nil
	case "system":
		return RoleSystem, nil
	case "tool":
		return RoleTool, nil
	default:
		return "", fmt.Errorf("unknown message role %q", raw)
	}
}

// Message represents a normalized multi-turn conversation message stored in Redis.
type Message struct {
	Role  Role   `json:"role"`
	Parts []Part `json:"parts"`
}

// MarshalJSON encodes Message into the Redis-compatible {"role":..., "parts":[...]} schema.
func (m Message) MarshalJSON() ([]byte, error) {
	role := m.Role
	if role == "" {
		role = RoleUser
	}
	wire := struct {
		Role  Role       `json:"role"`
		Parts []wirePart `json:"parts"`
	}{
		Role:  role,
		Parts: make([]wirePart, 0, len(m.Parts)),
	}
	for _, p := range m.Parts {
		switch pt := p.(type) {
		case TextPart:
			wire.Parts = append(wire.Parts, wirePart{Type: "text", Text: pt.Text})
		case FilePart:
			wire.Parts = append(wire.Parts, wirePart{Type: "file", URL: pt.URL, MediaType: pt.MediaType})
		case InlineFilePart:
			// Binary uploads are never persisted inline into Redis history.
			wire.Parts = append(wire.Parts, wirePart{Type: "text", Text: "[image omitted from history]"})
		}
	}
	return json.Marshal(wire)
}

// UnmarshalJSON decodes the Redis-compatible {"role":..., "parts":[...]} schema into typed Part variants.
func (m *Message) UnmarshalJSON(data []byte) error {
	var wire struct {
		Role  string     `json:"role"`
		Parts []wirePart `json:"parts"`
	}
	if err := json.Unmarshal(data, &wire); err != nil {
		return err
	}
	role, err := ParseRole(wire.Role)
	if err != nil {
		return err
	}
	m.Role = role
	m.Parts = make([]Part, 0, len(wire.Parts))
	for _, wp := range wire.Parts {
		switch wp.Type {
		case "text":
			m.Parts = append(m.Parts, TextPart{Text: wp.Text})
		case "file":
			m.Parts = append(m.Parts, FilePart{URL: wp.URL, MediaType: wp.MediaType})
		default:
			return fmt.Errorf("unknown message part type %q", wp.Type)
		}
	}
	return nil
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

// StripANSI removes ANSI CSI escape sequences (`ESC [ params cmd`) from s via a zero-regex DFA,
// returning s with zero allocations when no ESC byte is present.
func StripANSI(s string) string {
	first := strings.IndexByte(s, '\x1b')
	if first < 0 {
		return s
	}
	var b strings.Builder
	b.Grow(len(s))
	lastCopy := 0
	for i := first; i < len(s); {
		if s[i] == '\x1b' && i+1 < len(s) && s[i+1] == '[' {
			j := i + 2
			for j < len(s) && ((s[j] >= '0' && s[j] <= '9') || s[j] == ';') {
				j++
			}
			if j < len(s) && ((s[j] >= 'a' && s[j] <= 'z') || (s[j] >= 'A' && s[j] <= 'Z')) {
				b.WriteString(s[lastCopy:i])
				i = j + 1
				lastCopy = i
				continue
			}
		}
		i++
	}
	b.WriteString(s[lastCopy:])
	return b.String()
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
