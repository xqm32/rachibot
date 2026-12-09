package config

import (
	"errors"
	"fmt"
	"net"
	"net/http"
	"net/netip"
	"net/url"
	"syscall"
	"time"
)

var (
	cgnatPrefix = netip.MustParsePrefix("100.64.0.0/10")
	benchPrefix = netip.MustParsePrefix("198.18.0.0/15")
)

// NewHTTPClient returns an *http.Client configured with a compact HTTP/2
// connection pool for outbound API calls.
func NewHTTPClient(timeout time.Duration) *http.Client {
	return NewHTTPClientWithTransport(timeout, NewBaseTransport())
}

// NewHTTPClientWithTransport returns an *http.Client using the supplied RoundTripper.
func NewHTTPClientWithTransport(timeout time.Duration, rt http.RoundTripper) *http.Client {
	if rt == nil {
		rt = NewBaseTransport()
	}
	return &http.Client{
		Timeout:   timeout,
		Transport: rt,
	}
}

// NewSafePublicHTTPClient returns an *http.Client hardened against SSRF for
// fetching untrusted user-supplied URLs. It blocks private, loopback, link-local,
// CGNAT, and multicast IP addresses after DNS resolution (preventing DNS rebinding).
func NewSafePublicHTTPClient(timeout time.Duration) *http.Client {
	return &http.Client{
		Timeout:   timeout,
		Transport: newTransport(nil, blockPrivateNetworkControl, 8, 2, 16, 30*time.Second),
		CheckRedirect: func(req *http.Request, via []*http.Request) error {
			if len(via) >= 5 {
				return errors.New("stopped after 5 redirects")
			}
			if req.URL.Scheme != "http" && req.URL.Scheme != "https" {
				return fmt.Errorf("disallowed redirect scheme %q", req.URL.Scheme)
			}
			return nil
		},
	}
}

// NewBaseTransport constructs a compact HTTP/1.1+HTTP/2 transport suitable for sharing
// across trusted API clients while bounding idle socket memory.
func NewBaseTransport() *http.Transport {
	return newTransport(http.ProxyFromEnvironment, nil, 24, 4, 32, 45*time.Second)
}

// IsBlockedIP reports whether addr is a loopback, private, link-local, CGNAT,
// multicast, unspecified, or invalid address that must not be reached by untrusted fetches.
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
	return cgnatPrefix.Contains(addr) || benchPrefix.Contains(addr)
}

func newTransport(
	proxy func(*http.Request) (*url.URL, error),
	control func(network, address string, c syscall.RawConn) error,
	maxIdle, maxIdlePerHost, maxConnsPerHost int,
	idleTimeout time.Duration,
) *http.Transport {
	dialer := &net.Dialer{
		Timeout:   15 * time.Second,
		KeepAlive: 30 * time.Second,
		Control:   control,
	}
	return &http.Transport{
		Proxy:                 proxy,
		DialContext:           dialer.DialContext,
		ForceAttemptHTTP2:     true,
		MaxIdleConns:          maxIdle,
		MaxIdleConnsPerHost:   maxIdlePerHost,
		MaxConnsPerHost:       maxConnsPerHost,
		IdleConnTimeout:       idleTimeout,
		TLSHandshakeTimeout:   10 * time.Second,
		ExpectContinueTimeout: 1 * time.Second,
	}
}

func blockPrivateNetworkControl(_, address string, _ syscall.RawConn) error {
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
