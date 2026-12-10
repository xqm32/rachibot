package netguard

import (
	"net/netip"
	"testing"
)

func TestIsBlockedIP(t *testing.T) {
	tests := []struct {
		ip      string
		blocked bool
	}{
		{"127.0.0.1", true},
		{"::1", true},
		{"0.0.0.0", true},
		{"0.1.2.3", true},
		{"10.0.0.1", true},
		{"172.16.0.1", true},
		{"192.168.1.1", true},
		{"169.254.169.254", true},
		{"::ffff:169.254.169.254", true},
		{"::ffff:8.8.8.8", false},
		{"100.64.0.1", true},
		{"192.0.0.1", true},
		{"192.0.2.1", true},
		{"198.18.0.1", true},
		{"198.51.100.1", true},
		{"203.0.113.1", true},
		{"240.0.0.1", true},
		{"255.255.255.255", true},
		{"::127.0.0.1", true},
		{"64:ff9b::169.254.169.254", true},
		{"64:ff9b:1::10.0.0.1", true},
		{"100::1", true},
		{"2001::1", true},
		{"2001:db8::1", true},
		{"2002:7f00:1::1", true},
		{"fe80::1", true},
		{"fe80::1%eth0", true},
		{"2606:4700:4700::1111%eth0", true},
		{"fc00::1", true},
		{"ff02::1", true},
		{"8.8.8.8", false},
		{"1.1.1.1", false},
		{"2606:4700:4700::1111", false},
	}
	for _, tc := range tests {
		addr := netip.MustParseAddr(tc.ip)
		if got := IsBlockedIP(addr); got != tc.blocked {
			t.Errorf("IsBlockedIP(%s) = %v, want %v", tc.ip, got, tc.blocked)
		}
	}
	if !IsBlockedIP(netip.Addr{}) {
		t.Fatal("invalid Addr must be blocked")
	}
}

func TestControl(t *testing.T) {
	if err := Control("tcp", "127.0.0.1:80", nil); err == nil {
		t.Fatal("expected Control to block loopback")
	}
	if err := Control("tcp", "0.42.0.1:80", nil); err == nil {
		t.Fatal("expected Control to block 0.0.0.0/8")
	}
	if err := Control("tcp", "[2606:4700:4700::1111%eth0]:443", nil); err == nil {
		t.Fatal("expected Control to block zoned IPv6 address")
	}
	if err := Control("tcp", "[2002:7f00:1::1]:443", nil); err == nil {
		t.Fatal("expected Control to block 6to4 address")
	}
	if err := Control("tcp", "8.8.8.8:443", nil); err != nil {
		t.Fatalf("expected Control to allow 8.8.8.8:443, got %v", err)
	}
}
