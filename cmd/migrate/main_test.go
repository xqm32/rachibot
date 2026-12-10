package main

import (
	"strings"
	"testing"
	"time"
)

func TestMigrateFlagValidation(t *testing.T) {
	if err := run(true, true, time.Minute); err == nil || !strings.Contains(err.Error(), "cannot be combined") {
		t.Fatalf("expected conflicting flags error, got %v", err)
	}
	if err := run(false, false, 0); err == nil || !strings.Contains(err.Error(), "positive") {
		t.Fatalf("expected non-positive timeout error, got %v", err)
	}
}
