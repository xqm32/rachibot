package command

import (
	"strings"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/i18n"
)

func TestFormatCIDRInfo(t *testing.T) {
	v4, err := formatCIDRInfoLocale(i18n.Zh, "192.168.1.42/24")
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

	p31, err := formatCIDRInfoLocale(i18n.Zh, "10.0.0.0/31")
	if err != nil || !strings.Contains(p31, "2 total (2 usable)") {
		t.Fatalf("/31 unexpected: %s (%v)", p31, err)
	}

	v6, err := formatCIDRInfoLocale(i18n.Zh, "2001:db8::/126")
	if err != nil || !strings.Contains(v6, "Addresses: 4") || !strings.Contains(v6, "2001:db8::3") {
		t.Fatalf("IPv6 CIDR unexpected: %s (%v)", v6, err)
	}
}

func TestFormatCronSchedule(t *testing.T) {
	fixed := time.Date(2026, 5, 1, 9, 10, 0, 0, shanghaiLoc) // Friday
	out, err := formatCronScheduleLocale(i18n.Zh, "0 */6 * * 1-5", fixed)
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

	macroOut, err := formatCronScheduleLocale(i18n.Zh, "@daily", fixed)
	if err != nil || !strings.Contains(macroOut, "2026-05-02 00:00") {
		t.Fatalf("@daily unexpected: %s (%v)", macroOut, err)
	}

	// 4-7/2 should hit Thu(4) and Sat(6), never Sun(0).
	spec, err := parseCronSpecLocale(i18n.Zh, "0 9 * * 4-7/2")
	if err != nil {
		t.Fatalf("parseCronSpec(4-7/2) err: %v", err)
	}
	if !spec.dow.matches(4) || !spec.dow.matches(6) || spec.dow.matches(0) {
		t.Fatalf("unexpected DOW bits for 4-7/2: thu=%v sat=%v sun=%v", spec.dow.matches(4), spec.dow.matches(6), spec.dow.matches(0))
	}
	// 5-7/2 should hit Fri(5) and Sun(7->0).
	spec2, err := parseCronSpecLocale(i18n.Zh, "0 9 * * 5-7/2")
	if err != nil {
		t.Fatalf("parseCronSpec(5-7/2) err: %v", err)
	}
	if !spec2.dow.matches(5) || !spec2.dow.matches(0) || spec2.dow.matches(6) {
		t.Fatalf("unexpected DOW bits for 5-7/2: fri=%v sun=%v sat=%v", spec2.dow.matches(5), spec2.dow.matches(0), spec2.dow.matches(6))
	}

	if _, err := parseCronSpecLocale(i18n.Zh, "99 * * * *"); err == nil || !strings.Contains(err.Error(), "超出范围") {
		t.Fatalf("expected localized zh cron range error, got %v", err)
	}
	if _, err := parseCronSpecLocale(i18n.En, "99 * * * *"); err == nil || !strings.Contains(err.Error(), "out of range") {
		t.Fatalf("expected localized en cron range error, got %v", err)
	}
}

func TestEncodingHashAndUUID(t *testing.T) {
	enc := encodeBase64("hello 世界")
	dec, err := decodeBase64FlexibleLocale(i18n.Zh, strings.TrimRight(enc, "="))
	if err != nil || dec != "hello 世界" {
		t.Fatalf("b64 roundtrip failed: %q (%v)", dec, err)
	}

	h256, err := computeHashLocale(i18n.Zh, "sha256", "abc")
	if err != nil || h256 != "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad" {
		t.Fatalf("sha256(abc) = %q (%v)", h256, err)
	}
	hcrc, err := computeHashLocale(i18n.Zh, "crc32", "abc")
	if err != nil || hcrc != "352441c2" {
		t.Fatalf("crc32(abc) = %q (%v)", hcrc, err)
	}

	uuids, err := generateUUIDsLocale(i18n.Zh, "v4 3")
	if err != nil || len(strings.Split(uuids, "\n")) != 3 {
		t.Fatalf("generateUUIDs(v4 3) = %q (%v)", uuids, err)
	}
}
