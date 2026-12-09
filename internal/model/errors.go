package model

import (
	"encoding/json"
	"errors"
	"log/slog"
	"strings"
)

// Sentinel domain error kinds mapped at protocol boundaries (e.g., HTTP status codes).
var (
	ErrInvalidInput  = errors.New("invalid input")
	ErrNotFound      = errors.New("not found")
	ErrForbidden     = errors.New("forbidden")
	ErrUnprocessable = errors.New("unprocessable")
	ErrUnavailable   = errors.New("unavailable")
)

// DomainError pairs a transport-agnostic semantic error kind with a user-facing message
// and an optional underlying cause for structured logging and error inspection.
type DomainError struct {
	Kind    error
	Message string
	Cause   error
}

// Error returns the user-facing descriptive message, falling back to Kind when empty.
func (e *DomainError) Error() string {
	if e.Message != "" {
		return e.Message
	}
	if e.Kind != nil {
		return e.Kind.Error()
	}
	return "domain error"
}

// Unwrap returns Kind and Cause so errors.Is and errors.As work across layers.
func (e *DomainError) Unwrap() []error {
	return []error{e.Kind, e.Cause}
}

// LogValue formats the DomainError as a structured slog group for JSON logging.
func (e *DomainError) LogValue() slog.Value {
	attrs := make([]slog.Attr, 0, 3)
	attrs = append(attrs, slog.String("message", e.Error()))
	if e.Kind != nil {
		attrs = append(attrs, slog.String("kind", e.Kind.Error()))
	}
	if e.Cause != nil {
		attrs = append(attrs, slog.Any("cause", e.Cause))
	}
	return slog.GroupValue(attrs...)
}

// WrapDomainError constructs a DomainError with an explicit semantic Kind, clean user message, and underlying cause.
func WrapDomainError(kind error, msg string, cause error) error {
	return &DomainError{Kind: kind, Message: msg, Cause: cause}
}

// DomainKindForStatus maps an HTTP status code to the corresponding domain error kind.
func DomainKindForStatus(status int) error {
	switch status {
	case 400:
		return ErrInvalidInput
	case 401, 403:
		return ErrForbidden
	case 404:
		return ErrNotFound
	case 422:
		return ErrUnprocessable
	default:
		return ErrUnavailable
	}
}

// ErrBadInput builds an ErrInvalidInput domain error.
func ErrBadInput(msg string) error {
	return &DomainError{Kind: ErrInvalidInput, Message: msg}
}

// ErrMissing builds an ErrNotFound domain error.
func ErrMissing(msg string) error {
	return &DomainError{Kind: ErrNotFound, Message: msg}
}

// ErrDenied builds an ErrForbidden domain error.
func ErrDenied(msg string) error {
	return &DomainError{Kind: ErrForbidden, Message: msg}
}

// ErrUnprocessableEntity builds an ErrUnprocessable domain error.
func ErrUnprocessableEntity(msg string) error {
	return &DomainError{Kind: ErrUnprocessable, Message: msg}
}

// ErrServiceUnavailable builds an ErrUnavailable domain error.
func ErrServiceUnavailable(msg string) error {
	return &DomainError{Kind: ErrUnavailable, Message: msg}
}

// UserErrorMessage returns a plain-text, non-JSON error message suitable for end users.
func UserErrorMessage(err error) string {
	if err == nil {
		return ""
	}
	if de, ok := errors.AsType[*DomainError](err); ok && de.Message != "" {
		if msg := ExtractErrorMessage(de.Message); msg != "" {
			return msg
		}
	}
	if he, ok := errors.AsType[*HTTPError](err); ok && he.Message != "" {
		if msg := ExtractErrorMessage(he.Message); msg != "" {
			return msg
		}
	}
	if msg := ExtractErrorMessage(err.Error()); msg != "" {
		return msg
	}
	return "internal error"
}

// ExtractErrorMessage extracts a clean plain-text message from raw upstream error text,
// stripping any raw JSON payloads while preserving ordinary plain-text errors.
func ExtractErrorMessage(raw string) string {
	s := strings.TrimSpace(raw)
	if s == "" {
		return ""
	}

	if looksLikeJSON(s) {
		if msg := extractJSONErrorText([]byte(s)); msg != "" {
			return msg
		}
		return "upstream request failed"
	}

	if idx := strings.IndexAny(s, "{["); idx > 0 {
		prefix := strings.TrimSpace(strings.TrimRight(s[:idx], ": \t\r\n"))
		candidate := strings.TrimSpace(s[idx:])
		if looksLikeJSON(candidate) {
			if msg := extractJSONErrorText([]byte(candidate)); msg != "" {
				if prefix != "" && !strings.HasPrefix(prefix, "API error occurred") {
					return prefix + ": " + msg
				}
				return msg
			}
			if prefix != "" {
				return prefix
			}
			return "upstream request failed"
		}
	}

	return s
}

func looksLikeJSON(s string) bool {
	if len(s) < 2 {
		return false
	}
	return (s[0] == '{' && s[len(s)-1] == '}') || (s[0] == '[' && s[len(s)-1] == ']')
}

func extractJSONErrorText(data []byte) string {
	var parsed any
	if err := json.Unmarshal(data, &parsed); err != nil {
		return ""
	}
	return extractFromJSONValue(parsed, 0)
}

func extractFromJSONValue(v any, depth int) string {
	if depth > 4 || v == nil {
		return ""
	}
	switch val := v.(type) {
	case string:
		s := strings.TrimSpace(val)
		if s == "" {
			return ""
		}
		if looksLikeJSON(s) {
			return extractJSONErrorText([]byte(s))
		}
		return s
	case map[string]any:
		if errObj, ok := val["error"]; ok {
			if msg := extractFromJSONValue(errObj, depth+1); msg != "" {
				return msg
			}
		}
		if msgVal, ok := val["message"]; ok {
			if msg := extractFromJSONValue(msgVal, depth+1); msg != "" {
				if msg == "Provider returned error" {
					if meta, ok := val["metadata"].(map[string]any); ok {
						if rawMsg := extractFromJSONValue(meta["raw"], depth+1); rawMsg != "" {
							return rawMsg
						}
					}
				}
				return msg
			}
		}
		for _, k := range []string{"Message", "msg", "detail", "error_description", "title", "reason", "status"} {
			if sub, ok := val[k]; ok {
				if msg := extractFromJSONValue(sub, depth+1); msg != "" {
					return msg
				}
			}
		}
		return ""
	case []any:
		for _, item := range val {
			if msg := extractFromJSONValue(item, depth+1); msg != "" {
				return msg
			}
		}
		return ""
	default:
		return ""
	}
}
