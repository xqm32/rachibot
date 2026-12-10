// Package netguard provides SSRF-safe dial controls and IP address filtering for untrusted outbound requests.
package netguard

import (
	"errors"
	"fmt"
	"net"
	"net/netip"
	"syscall"
)

// ErrSSRFBlocked indicates an outbound connection or redirect targeted a blocked private or reserved IP.
var ErrSSRFBlocked = errors.New("ssrf blocked")

var blockedPrefixes = []netip.Prefix{
	netip.MustParsePrefix("0.0.0.0/8"),          // RFC 1122 "this network" (routes to loopback on Linux)
	netip.MustParsePrefix("100.64.0.0/10"),      // CGNAT (RFC 6598)
	netip.MustParsePrefix("192.0.0.0/24"),       // IETF protocol assignments (RFC 6890)
	netip.MustParsePrefix("192.0.2.0/24"),       // TEST-NET-1 documentation (RFC 5737)
	netip.MustParsePrefix("198.18.0.0/15"),      // Benchmarking (RFC 2544)
	netip.MustParsePrefix("198.51.100.0/24"),    // TEST-NET-2 documentation (RFC 5737)
	netip.MustParsePrefix("203.0.113.0/24"),     // TEST-NET-3 documentation (RFC 5737)
	netip.MustParsePrefix("240.0.0.0/4"),        // Reserved / Class E (RFC 1112)
	netip.MustParsePrefix("255.255.255.255/32"), // Limited broadcast (RFC 919)
	netip.MustParsePrefix("::/96"),              // Deprecated IPv4-compatible IPv6
	netip.MustParsePrefix("64:ff9b::/96"),       // NAT64 well-known prefix (RFC 6052)
	netip.MustParsePrefix("64:ff9b:1::/48"),     // NAT64 local-use prefix (RFC 8215)
	netip.MustParsePrefix("100::/64"),           // Discard-Only address block (RFC 6666)
	netip.MustParsePrefix("2001::/32"),          // Teredo tunneling (RFC 4380)
	netip.MustParsePrefix("2001:db8::/32"),      // Documentation (RFC 3849)
	netip.MustParsePrefix("2002::/16"),          // 6to4 (RFC 3056, embeds IPv4)
}

// IsBlockedIP reports whether addr targets a loopback, private, link-local, CGNAT,
// NAT64, multicast, unspecified, reserved, or invalid address that must not be reached by untrusted fetches.
func IsBlockedIP(addr netip.Addr) bool {
	if !addr.IsValid() || addr.Zone() != "" {
		return true
	}
	addr = addr.Unmap()
	if addr.IsLoopback() ||
		addr.IsPrivate() ||
		addr.IsLinkLocalUnicast() ||
		addr.IsLinkLocalMulticast() ||
		addr.IsInterfaceLocalMulticast() ||
		addr.IsMulticast() ||
		addr.IsUnspecified() {
		return true
	}
	for _, p := range blockedPrefixes {
		if p.Contains(addr) {
			return true
		}
	}
	return false
}

// Control implements net.Dialer.Control to reject outbound TCP/UDP connections whose resolved IP fails IsBlockedIP.
func Control(_, address string, _ syscall.RawConn) error {
	host, _, err := net.SplitHostPort(address)
	if err != nil {
		return fmt.Errorf("invalid dial address %q: %w", address, err)
	}
	addr, err := netip.ParseAddr(host)
	if err != nil {
		return fmt.Errorf("invalid dial ip %q: %w", host, err)
	}
	if IsBlockedIP(addr) {
		return fmt.Errorf("%w: target ip %s is not allowed", ErrSSRFBlocked, addr.Unmap().String())
	}
	return nil
}
