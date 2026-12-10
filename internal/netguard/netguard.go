// Package netguard provides SSRF-safe dial controls and IP address filtering for untrusted outbound requests.
package netguard

import (
	"fmt"
	"net"
	"net/netip"
	"syscall"
)

var blockedPrefixes = []netip.Prefix{
	netip.MustParsePrefix("0.0.0.0/8"),     // RFC 1122 "this network" (routes to loopback on Linux)
	netip.MustParsePrefix("100.64.0.0/10"), // CGNAT (RFC 6598)
	netip.MustParsePrefix("198.18.0.0/15"), // Benchmarking (RFC 2544)
	netip.MustParsePrefix("240.0.0.0/4"),   // Reserved / Class E (RFC 1112)
	netip.MustParsePrefix("64:ff9b::/96"),  // NAT64 well-known prefix (RFC 6052)
	netip.MustParsePrefix("64:ff9b:1::/48"),
}

// IsBlockedIP reports whether addr targets a loopback, private, link-local, CGNAT,
// NAT64, multicast, unspecified, reserved, or invalid address that must not be reached by untrusted fetches.
func IsBlockedIP(addr netip.Addr) bool {
	if !addr.IsValid() {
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
	addr = addr.Unmap()
	if IsBlockedIP(addr) {
		return fmt.Errorf("ssrf blocked: target ip %s is not allowed", addr.String())
	}
	return nil
}
