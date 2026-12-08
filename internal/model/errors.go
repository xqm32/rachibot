package model

import "errors"

// Sentinel domain error kinds mapped at protocol boundaries (e.g., HTTP status codes).
var (
	ErrInvalidInput  = errors.New("invalid input")
	ErrNotFound      = errors.New("not found")
	ErrForbidden     = errors.New("forbidden")
	ErrUnprocessable = errors.New("unprocessable")
	ErrUnavailable   = errors.New("unavailable")
)

// DomainError pairs a transport-agnostic semantic error kind with a user-facing message.
type DomainError struct {
	Kind    error
	Message string
}

// Error returns the descriptive message, falling back to Kind when empty.
func (e *DomainError) Error() string {
	if e.Message != "" {
		return e.Message
	}
	if e.Kind != nil {
		return e.Kind.Error()
	}
	return "domain error"
}

// Unwrap returns the underlying sentinel Kind so errors.Is works across layers.
func (e *DomainError) Unwrap() error {
	return e.Kind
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
