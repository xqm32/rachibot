package command

import (
	"math"
	"strconv"
	"strings"
	"testing"

	"github.com/xqm32/rachibot/internal/i18n"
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
		{"1\u00a0+\u00a02", "3"},
		{"1_000 + 2_000.5", "3000.5"},
		{"1e-13", "1e-13"},
		{"1e-16", "1e-16"},
		{"sin(1e-13)", "1e-13"},
		{"sin(pi)", "0"},
		{"cos(pi / 2)", "0"},
		{"tan(pi)", "0"},
		{"1.1 + 2.2 - 0.3", "3"},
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

	// 2^63 must not overflow int64(val) when formatting hex suffix.
	got2Pow63, err := evalCalcExpr("0x4000000000000000 * 2")
	if err != nil {
		t.Fatalf("evalCalcExpr(0x4000000000000000 * 2) error: %v", err)
	}
	if strings.Contains(got2Pow63, "-0x") {
		t.Fatalf("2^63 overflowed signed hex formatting: %q", got2Pow63)
	}

	deepUnary := strings.Repeat("-", 100) + "1"
	for _, bad := range []string{
		"",
		"1/0",
		"10%0",
		"sqrt(-1)",
		"(1+2",
		"foo(1)",
		"1 2",
		"(-1)!",
		"1 << 70",
		deepUnary,
		"min(1, 2^1024)",
		"max(1, -(2^1024))",
		"clamp(5, -(2^1024), 2^1024)",
		"1 / (2^1024)",
		"1e308kb",
		"1___2",
		"1._2",
		"1_",
	} {
		if _, err := evalCalcExpr(bad); err == nil {
			t.Errorf("expected error for %q", bad)
		}
	}

	// Tokenization errors respect locale.
	if _, err := tokenizeCalc(i18n.Zh, "1 @ 2"); err == nil || !strings.Contains(err.Error(), "意外字符") {
		t.Fatalf("tokenizeCalc(Zh) err = %v, want localized Chinese error", err)
	}
	if _, err := tokenizeCalc(i18n.En, "1 @ 2"); err == nil || !strings.Contains(err.Error(), "unexpected character") {
		t.Fatalf("tokenizeCalc(En) err = %v, want English error", err)
	}
}

func FuzzCalc(f *testing.F) {
	seeds := []string{
		"2 + 3 * 4",
		"2^3^2",
		"0x4000000000000000 * 2",
		"min(1, 2^1024)",
		"clamp(5, 0, 10)",
		"5!",
		"1\u00a0+\u00a02",
		"1_000.5e2",
		"(1 + 2",
		"1 / 0",
		"(-1)^0.5",
		"1e308kb",
	}
	for _, s := range seeds {
		f.Add(s)
	}
	f.Fuzz(func(t *testing.T, raw string) {
		out, err := evalCalcExprLocale(i18n.En, raw)
		if err != nil {
			return
		}
		if out == "" {
			t.Fatalf("evalCalcExprLocale(%q) returned empty output without error", raw)
		}
		if strings.Contains(out, "-0x") || strings.Contains(out, "NaN") || strings.Contains(out, "Inf") {
			t.Fatalf("evalCalcExprLocale(%q) returned invalid output %q", raw, out)
		}
		numPart, _, _ := strings.Cut(out, " (0x")
		v, pErr := strconv.ParseFloat(numPart, 64)
		if pErr != nil || math.IsNaN(v) || math.IsInf(v, 0) {
			t.Fatalf("evalCalcExprLocale(%q) produced non-numeric/non-finite output %q (err=%v)", raw, out, pErr)
		}
	})
}
