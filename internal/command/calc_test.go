package command

import (
	"strings"
	"testing"
)

func TestEvalCalcExpr(t *testing.T) {
	cases := []struct {
		expr string
		want string
	}{
		{"2 + 3 * 4", "14"},
		{"(2 + 3) * 4", "20"},
		{"2^3^2", "512"},
		{"2**10", "1024"},
		{"128MiB / 4KiB", "32768"},
		{"0xff + 0b1010", "265 (0x109)"},
		{"sqrt(144) + abs(-3)", "15"},
		{"floor(3.9) + ceil(1.1) + round(2.6)", "8"},
		{"log(1000) + ln(e)", "4"},
		{"-2^2", "-4"},
		{"2^-2", "0.25"},
		{"5! + min(9, 4, 7) + max(1, 2, 3)", "127"},
		{"log(8, 2) + clamp(15, 0, 10)", "13"},
		{"(1 << 4) | (0b1010 & 0b1100)", "24 (0x18)"},
		{"64 >> 2", "16"},
	}
	for _, tc := range cases {
		got, err := evalCalcExpr(tc.expr)
		if err != nil {
			t.Fatalf("evalCalcExpr(%q) error: %v", tc.expr, err)
		}
		if got != tc.want {
			t.Errorf("evalCalcExpr(%q) = %q, want %q", tc.expr, got, tc.want)
		}
	}

	deepUnary := strings.Repeat("-", 100) + "1"
	for _, bad := range []string{"", "1/0", "10%0", "sqrt(-1)", "(1+2", "foo(1)", "1 2", "(-1)!", "1 << 70", deepUnary} {
		if _, err := evalCalcExpr(bad); err == nil {
			t.Errorf("expected error for %q", bad)
		}
	}
}
