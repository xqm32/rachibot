package config

import (
	"crypto/tls"
	"net"
	"net/http"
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
// fetching untrusted user-supplied URLs, delegating to netguard.NewSafePublicHTTPClient.
func NewSafePublicHTTPClient(timeout time.Duration) *http.Client {
	return netguard.NewSafePublicHTTPClient(timeout)
}

// NewBaseTransport constructs a compact HTTP/1.1+HTTP/2 transport suitable for sharing
// across trusted API clients while bounding idle socket memory.
func NewBaseTransport() *http.Transport {
	return newTransport(http.ProxyFromEnvironment, nil, 24, 4, 32, 45*time.Second)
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
