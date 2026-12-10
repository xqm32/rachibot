package config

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

	"github.com/xqm32/rachibot/internal/netguard"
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
	tr := newTransport(nil, netguard.Control, 8, 2, 16, 30*time.Second)
	tr.ResponseHeaderTimeout = 15 * time.Second
	return &http.Client{
		Timeout:   timeout,
		Transport: tr,
		CheckRedirect: func(req *http.Request, via []*http.Request) error {
			if len(via) >= 5 {
				return errors.New("stopped after 5 redirects")
			}
			if req.URL == nil {
				return errors.New("disallowed redirect with nil URL")
			}
			if req.URL.Scheme != "http" && req.URL.Scheme != "https" {
				return fmt.Errorf("disallowed redirect scheme %q", req.URL.Scheme)
			}
			if req.URL.User != nil {
				return errors.New("disallowed redirect with URL credentials")
			}
			host := req.URL.Hostname()
			if host == "" {
				return errors.New("disallowed redirect with empty host")
			}
			if ip, err := netip.ParseAddr(host); err == nil && netguard.IsBlockedIP(ip) {
				return fmt.Errorf("%w: redirect target ip %s is not allowed", netguard.ErrSSRFBlocked, ip.Unmap().String())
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
// NAT64, multicast, unspecified, reserved, or invalid address that must not be reached by untrusted fetches.
func IsBlockedIP(addr netip.Addr) bool {
	return netguard.IsBlockedIP(addr)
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
		TLSClientConfig:       &tls.Config{MinVersion: tls.VersionTLS12},
		ForceAttemptHTTP2:     true,
		MaxIdleConns:          maxIdle,
		MaxIdleConnsPerHost:   maxIdlePerHost,
		MaxConnsPerHost:       maxConnsPerHost,
		IdleConnTimeout:       idleTimeout,
		TLSHandshakeTimeout:   10 * time.Second,
		ExpectContinueTimeout: 1 * time.Second,
	}
}
