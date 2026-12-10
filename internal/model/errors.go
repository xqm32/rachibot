package model

import (
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"net/http"
	"strings"
)

// DomainKind is an opaque, closed value algebra enumerating canonical semantic domain error classes.
// External packages can match exported kinds via errors.Is without forging arbitrary error kinds.
type DomainKind struct {
	code   ErrorKind
	parent *DomainKind
	msg    string
}

// Error implements the error interface.
func (k DomainKind) Error() string {
	if k.msg != "" {
		return k.msg
	}
	return "domain error"
}

// Is reports whether k equals or refines target within the DomainKind hierarchy.
func (k DomainKind) Is(target error) bool {
	t, ok := target.(DomainKind)
	if !ok {
		return false
	}
	for cur := &k; cur != nil; cur = cur.parent {
		if cur.code == t.code && cur.msg == t.msg {
			return true
		}
	}
	return false
}

// IsZero reports whether k is an uninitialized zero-value DomainKind.
func (k DomainKind) IsZero() bool {
	return k.code == ErrorKindInternal && k.msg == "" && k.parent == nil
}

// Sentinel domain error kinds mapped at protocol boundaries (e.g., HTTP status codes).
var (
	ErrInvalidInput  = DomainKind{code: ErrorKindInvalidInput, msg: "invalid input"}
	ErrNotFound      = DomainKind{code: ErrorKindNotFound, msg: "not found"}
	ErrForbidden     = DomainKind{code: ErrorKindForbidden, msg: "forbidden"}
	ErrUnprocessable = DomainKind{code: ErrorKindUnprocessable, msg: "unprocessable"}
	ErrUnavailable   = DomainKind{code: ErrorKindUnavailable, msg: "unavailable"}
	// ErrRateLimited refines ErrUnavailable so upstream 429 errors remain distinguishable
	// while still matching errors.Is(err, ErrUnavailable).
	ErrRateLimited = DomainKind{code: ErrorKindRateLimited, parent: &ErrUnavailable, msg: "unavailable: rate limited"}
)

// ErrorKind enumerates the normalized semantic error classes across transport and retry layers.
type ErrorKind uint8

// Normalized semantic error classes.
const (
	ErrorKindInternal ErrorKind = iota
	ErrorKindInvalidInput
	ErrorKindNotFound
	ErrorKindForbidden
	ErrorKindUnprocessable
	ErrorKindUnavailable
	ErrorKindRateLimited
)

// ErrorSpec holds the canonical transport, client-classification, and retry policy
// derived from an ErrorKind or upstream HTTPError.
type ErrorSpec struct {
	Kind       ErrorKind
	HTTPStatus int
	IsClient   bool
	Retryable  bool
}

// ClassifyError maps any error via a single authoritative table into its canonical ErrorSpec
// so HTTP status mapping, structured log severity, and backoff retries never drift apart.
func ClassifyError(err error) ErrorSpec {
	if err == nil {
		return ErrorSpec{Kind: ErrorKindInternal, HTTPStatus: http.StatusOK}
	}
	if errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded) {
		return ErrorSpec{Kind: ErrorKindUnavailable, HTTPStatus: http.StatusGatewayTimeout, Retryable: false}
	}
	if he, ok := errors.AsType[*HTTPError](err); ok {
		return classifyHTTPStatus(he.Code)
	}
	if de, ok := errors.AsType[*DomainError](err); ok && !de.Kind.IsZero() {
		return classifyErrorKind(de.Kind.code)
	}
	switch {
	case errors.Is(err, ErrInvalidInput):
		return classifyErrorKind(ErrorKindInvalidInput)
	case errors.Is(err, ErrForbidden):
		return classifyErrorKind(ErrorKindForbidden)
	case errors.Is(err, ErrNotFound):
		return classifyErrorKind(ErrorKindNotFound)
	case errors.Is(err, ErrUnprocessable):
		return classifyErrorKind(ErrorKindUnprocessable)
	case errors.Is(err, ErrRateLimited):
		return classifyErrorKind(ErrorKindRateLimited)
	case errors.Is(err, ErrUnavailable):
		return classifyErrorKind(ErrorKindUnavailable)
	default:
		return classifyErrorKind(ErrorKindInternal)
	}
}

func classifyErrorKind(kind ErrorKind) ErrorSpec {
	switch kind {
	case ErrorKindInvalidInput:
		return ErrorSpec{Kind: ErrorKindInvalidInput, HTTPStatus: http.StatusBadRequest, IsClient: true, Retryable: false}
	case ErrorKindForbidden:
		return ErrorSpec{Kind: ErrorKindForbidden, HTTPStatus: http.StatusForbidden, IsClient: true, Retryable: false}
	case ErrorKindNotFound:
		return ErrorSpec{Kind: ErrorKindNotFound, HTTPStatus: http.StatusNotFound, IsClient: true, Retryable: false}
	case ErrorKindUnprocessable:
		return ErrorSpec{Kind: ErrorKindUnprocessable, HTTPStatus: http.StatusUnprocessableEntity, IsClient: true, Retryable: false}
	case ErrorKindRateLimited:
		return ErrorSpec{Kind: ErrorKindRateLimited, HTTPStatus: http.StatusTooManyRequests, IsClient: true, Retryable: true}
	case ErrorKindUnavailable:
		return ErrorSpec{Kind: ErrorKindUnavailable, HTTPStatus: http.StatusServiceUnavailable, IsClient: false, Retryable: true}
	default:
		return ErrorSpec{Kind: ErrorKindInternal, HTTPStatus: http.StatusInternalServerError, IsClient: false, Retryable: true}
	}
}

func classifyHTTPStatus(code int) ErrorSpec {
	switch {
	case code == http.StatusTooManyRequests:
		return classifyErrorKind(ErrorKindRateLimited)
	case code == http.StatusRequestTimeout:
		return ErrorSpec{Kind: ErrorKindUnavailable, HTTPStatus: code, IsClient: true, Retryable: true}
	case code >= 400 && code < 500:
		return ErrorSpec{Kind: errorKindForClientCode(code), HTTPStatus: code, IsClient: true, Retryable: false}
	case code >= 500:
		return ErrorSpec{Kind: ErrorKindUnavailable, HTTPStatus: code, IsClient: false, Retryable: true}
	default:
		return classifyErrorKind(ErrorKindInternal)
	}
}

func errorKindForClientCode(code int) ErrorKind {
	switch code {
	case http.StatusBadRequest:
		return ErrorKindInvalidInput
	case http.StatusUnauthorized, http.StatusForbidden:
		return ErrorKindForbidden
	case http.StatusNotFound:
		return ErrorKindNotFound
	case http.StatusUnprocessableEntity:
		return ErrorKindUnprocessable
	default:
		return ErrorKindInvalidInput
	}
}

// DomainError pairs a transport-agnostic closed DomainKind with a user-facing message
// and an optional underlying cause for structured logging and error inspection.
type DomainError struct {
	Kind    DomainKind
	Message string
	Cause   error
}

// Error returns the user-facing descriptive message, falling back to Kind when empty.
func (e *DomainError) Error() string {
	if e.Message != "" {
		return e.Message
	}
	if !e.Kind.IsZero() {
		return e.Kind.Error()
	}
	return "domain error"
}

// Unwrap returns Kind and Cause so errors.Is and errors.As work across layers.
func (e *DomainError) Unwrap() []error {
	var out []error
	if !e.Kind.IsZero() {
		out = append(out, e.Kind)
	}
	if e.Cause != nil {
		out = append(out, e.Cause)
	}
	return out
}

// LogValue formats the DomainError as a structured slog group for JSON logging.
func (e *DomainError) LogValue() slog.Value {
	attrs := make([]slog.Attr, 0, 3)
	attrs = append(attrs, slog.String("message", e.Error()))
	if !e.Kind.IsZero() {
		attrs = append(attrs, slog.String("kind", e.Kind.Error()))
	}
	if e.Cause != nil {
		attrs = append(attrs, slog.Any("cause", e.Cause))
	}
	return slog.GroupValue(attrs...)
}

// WrapDomainError constructs a DomainError with a closed DomainKind, clean user message, and underlying cause.
func WrapDomainError(kind DomainKind, msg string, cause error) error {
	return &DomainError{Kind: kind, Message: msg, Cause: cause}
}

// DomainKindForStatus maps an HTTP status code to the corresponding closed DomainKind,
// matching classifyHTTPStatus client-vs-unavailable retry semantics.
func DomainKindForStatus(status int) DomainKind {
	switch {
	case status == http.StatusUnauthorized || status == http.StatusForbidden:
		return ErrForbidden
	case status == http.StatusNotFound:
		return ErrNotFound
	case status == http.StatusUnprocessableEntity:
		return ErrUnprocessable
	case status == http.StatusTooManyRequests:
		return ErrRateLimited
	case status == http.StatusRequestTimeout:
		return ErrUnavailable
	case status >= 400 && status < 500:
		return ErrInvalidInput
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

// ErrTooManyRequests builds an ErrRateLimited domain error.
func ErrTooManyRequests(msg string) error {
	return &DomainError{Kind: ErrRateLimited, Message: msg}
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
	return extractJSONErrorTextDepth(data, 0)
}

func extractJSONErrorTextDepth(data []byte, depth int) string {
	if depth > 8 {
		return ""
	}
	var parsed any
	if err := json.Unmarshal(data, &parsed); err != nil {
		return ""
	}
	return extractFromJSONValue(parsed, depth)
}

func extractFromJSONValue(v any, depth int) string {
	if depth > 8 || v == nil {
		return ""
	}
	switch val := v.(type) {
	case string:
		s := strings.TrimSpace(val)
		if s == "" {
			return ""
		}
		if looksLikeJSON(s) {
			return extractJSONErrorTextDepth([]byte(s), depth+1)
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
