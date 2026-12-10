// Package netguard provides SSRF-safe dial controls and IP address filtering for untrusted outbound requests.
package netguard

import (
	"crypto/tls"
	"errors"
	"fmt"
	"net"
	"net/http"
	"net/netip"
	"net/url"
	"syscall"
	"time"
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

const maxSafeRedirects = 10

// ValidatePublicURL enforces that u uses http or https, specifies a non-empty host,
// carries no embedded userinfo credentials, and does not directly target a blocked IP.
func ValidatePublicURL(u *url.URL) error {
	if u == nil {
		return errors.New("disallowed URL: nil URL")
	}
	if u.Scheme != "http" && u.Scheme != "https" {
		return fmt.Errorf("disallowed URL scheme %q", u.Scheme)
	}
	if u.User != nil {
		return errors.New("disallowed URL with credentials")
	}
	host := u.Hostname()
	if host == "" {
		return errors.New("disallowed URL with empty host")
	}
	if ip, err := netip.ParseAddr(host); err == nil && IsBlockedIP(ip) {
		return fmt.Errorf("%w: target ip %s is not allowed", ErrSSRFBlocked, ip.Unmap().String())
	}
	return nil
}

// SafeCheckRedirect enforces a bounded redirect count (at most 10 hops) and ValidatePublicURL on each redirect target.
func SafeCheckRedirect(req *http.Request, via []*http.Request) error {
	if len(via) >= maxSafeRedirects {
		return fmt.Errorf("stopped after %d redirects", maxSafeRedirects)
	}
	if req == nil {
		return errors.New("disallowed redirect with nil request")
	}
	return ValidatePublicURL(req.URL)
}

// safePublicTransport validates every outbound hop (including the initial request) before
// delegating to the underlying RoundTripper.
type safePublicTransport struct {
	base http.RoundTripper
}

func (t *safePublicTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	if req == nil {
		return nil, errors.New("disallowed nil request")
	}
	if err := ValidatePublicURL(req.URL); err != nil {
		return nil, err
	}
	return t.base.RoundTrip(req)
}

// Unwrap returns the underlying RoundTripper for transport inspection and idle-connection cleanup.
func (t *safePublicTransport) Unwrap() http.RoundTripper {
	return t.base
}

// CloseIdleConnections forwards idle connection cleanup to the underlying transport if supported.
func (t *safePublicTransport) CloseIdleConnections() {
	if c, ok := t.base.(interface{ CloseIdleConnections() }); ok {
		c.CloseIdleConnections()
	}
}

// NewSafePublicHTTPClient returns an *http.Client hardened against SSRF for fetching
// untrusted user-supplied URLs. It validates every hop (initial request and redirects),
// disables environment proxies, enforces TLS 1.2+, bounds header waits, and blocks private,
// loopback, link-local, CGNAT, and multicast IPs after DNS resolution.
func NewSafePublicHTTPClient(timeout time.Duration) *http.Client {
	dialer := &net.Dialer{
		Timeout:   15 * time.Second,
		KeepAlive: 30 * time.Second,
		Control:   Control,
	}
	tr := &http.Transport{
		Proxy:                 nil,
		DialContext:           dialer.DialContext,
		TLSClientConfig:       &tls.Config{MinVersion: tls.VersionTLS12},
		ForceAttemptHTTP2:     true,
		MaxIdleConns:          8,
		MaxIdleConnsPerHost:   2,
		MaxConnsPerHost:       16,
		IdleConnTimeout:       30 * time.Second,
		TLSHandshakeTimeout:   10 * time.Second,
		ResponseHeaderTimeout: 15 * time.Second,
		ExpectContinueTimeout: 1 * time.Second,
	}
	return &http.Client{
		Timeout:       timeout,
		Transport:     &safePublicTransport{base: tr},
		CheckRedirect: SafeCheckRedirect,
	}
}
