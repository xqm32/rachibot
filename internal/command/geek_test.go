package command

import (
	"strings"
	"testing"
	"time"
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

func TestFormatCIDRInfo(t *testing.T) {
	v4, err := formatCIDRInfo("192.168.1.42/24")
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{
		"192.168.1.0/24",
		"255.255.255.0",
		"192.168.1.0 | Broadcast: 192.168.1.255",
		"192.168.1.1 - 192.168.1.254",
		"256 total (254 usable)",
	} {
		if !strings.Contains(v4, want) {
			t.Fatalf("CIDR output missing %q:\n%s", want, v4)
		}
	}

	p31, err := formatCIDRInfo("10.0.0.0/31")
	if err != nil || !strings.Contains(p31, "2 total (2 usable)") {
		t.Fatalf("/31 unexpected: %s (%v)", p31, err)
	}

	v6, err := formatCIDRInfo("2001:db8::/126")
	if err != nil || !strings.Contains(v6, "Addresses: 4") || !strings.Contains(v6, "2001:db8::3") {
		t.Fatalf("IPv6 CIDR unexpected: %s (%v)", v6, err)
	}
}

func TestFormatCronSchedule(t *testing.T) {
	fixed := time.Date(2026, 5, 1, 9, 10, 0, 0, shanghaiLoc) // Friday
	out, err := formatCronSchedule("0 */6 * * 1-5", fixed)
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{
		"2026-05-01 12:00 (Fri)",
		"2026-05-01 18:00 (Fri)",
		"2026-05-04 00:00 (Mon)",
	} {
		if !strings.Contains(out, want) {
			t.Fatalf("cron missing %q:\n%s", want, out)
		}
	}

	macroOut, err := formatCronSchedule("@daily", fixed)
	if err != nil || !strings.Contains(macroOut, "2026-05-02 00:00") {
		t.Fatalf("@daily unexpected: %s (%v)", macroOut, err)
	}

	// 4-7/2 should hit Thu(4) and Sat(6), never Sun(0).
	spec, err := parseCronSpec("0 9 * * 4-7/2")
	if err != nil {
		t.Fatalf("parseCronSpec(4-7/2) err: %v", err)
	}
	if !spec.dow.matches(4) || !spec.dow.matches(6) || spec.dow.matches(0) {
		t.Fatalf("unexpected DOW bits for 4-7/2: thu=%v sat=%v sun=%v", spec.dow.matches(4), spec.dow.matches(6), spec.dow.matches(0))
	}
	// 5-7/2 should hit Fri(5) and Sun(7->0).
	spec2, err := parseCronSpec("0 9 * * 5-7/2")
	if err != nil {
		t.Fatalf("parseCronSpec(5-7/2) err: %v", err)
	}
	if !spec2.dow.matches(5) || !spec2.dow.matches(0) || spec2.dow.matches(6) {
		t.Fatalf("unexpected DOW bits for 5-7/2: fri=%v sun=%v sat=%v", spec2.dow.matches(5), spec2.dow.matches(0), spec2.dow.matches(6))
	}
}

func TestEncodingHashAndUUID(t *testing.T) {
	enc := encodeBase64("hello 世界")
	dec, err := decodeBase64Flexible(strings.TrimRight(enc, "="))
	if err != nil || dec != "hello 世界" {
		t.Fatalf("b64 roundtrip failed: %q (%v)", dec, err)
	}

	h256, err := computeHash("sha256", "abc")
	if err != nil || h256 != "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad" {
		t.Fatalf("sha256(abc) = %q (%v)", h256, err)
	}
	hcrc, err := computeHash("crc32", "abc")
	if err != nil || hcrc != "352441c2" {
		t.Fatalf("crc32(abc) = %q (%v)", hcrc, err)
	}

	uuids, err := generateUUIDs("v4 3")
	if err != nil || len(strings.Split(uuids, "\n")) != 3 {
		t.Fatalf("generateUUIDs(v4 3) = %q (%v)", uuids, err)
	}
}
