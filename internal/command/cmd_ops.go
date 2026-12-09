package command

import (
	"context"
	"crypto/tls"
	"fmt"
	"net"
	"net/http"
	"net/netip"
	"net/url"
	"strings"
	"syscall"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
)

var (
	npmRegistryBaseURL = "https://registry.npmjs.org"
	pypiBaseURL        = "https://pypi.org/pypi"
	cratesAPIBaseURL   = "https://crates.io/api/v1/crates"
	goProxyBaseURL     = "https://proxy.golang.org"

	tlsDialFn = inspectPublicTLSCert
)

func handleTLS(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	raw := firstNonEmptyArg(rest, inv.Ref)
	host, addr, ok := parseTLSTarget(raw)
	if !ok {
		return nil, usageError("/xtls <域名[:端口]|URL>", "/xtls example.com")
	}
	dialCtx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()

	info, err := tlsDialFn(dialCtx, host, addr)
	if err != nil {
		return nil, model.WrapDomainError(model.ErrUnavailable, "tls handshake failed: "+err.Error(), err)
	}
	return textResp(formatTLSReport(info, d.now())), nil
}

func inspectPublicTLSCert(ctx context.Context, host, addr string) (tlsCertInfo, error) {
	dialer := &tls.Dialer{
		NetDialer: &net.Dialer{
			Timeout: 8 * time.Second,
			Control: blockPrivateNetworkAddr,
		},
		Config: &tls.Config{
			ServerName: host,
			MinVersion: tls.VersionTLS12,
		},
	}
	conn, err := dialer.DialContext(ctx, "tcp", addr)
	if err != nil {
		return tlsCertInfo{}, err
	}
	defer func() { _ = conn.Close() }()

	tlsConn, ok := conn.(*tls.Conn)
	if !ok {
		return tlsCertInfo{}, fmt.Errorf("unexpected connection type %T", conn)
	}
	state := tlsConn.ConnectionState()
	if len(state.PeerCertificates) == 0 {
		return tlsCertInfo{}, fmt.Errorf("no peer certificates returned by %s", addr)
	}
	leaf := state.PeerCertificates[0]
	return tlsCertInfo{
		Host:        host,
		Subject:     leaf.Subject.CommonName,
		Issuer:      leaf.Issuer.CommonName,
		SANs:        leaf.DNSNames,
		NotBefore:   leaf.NotBefore,
		NotAfter:    leaf.NotAfter,
		TLSVersion:  state.Version,
		CipherSuite: state.CipherSuite,
	}, nil
}

var (
	opsCGNATPrefix = netip.MustParsePrefix("100.64.0.0/10")
	opsBenchPrefix = netip.MustParsePrefix("198.18.0.0/15")
)

func blockPrivateNetworkAddr(_, address string, _ syscall.RawConn) error {
	host, _, err := net.SplitHostPort(address)
	if err != nil {
		return fmt.Errorf("invalid dial address %q: %w", address, err)
	}
	addr, err := netip.ParseAddr(host)
	if err != nil {
		return fmt.Errorf("invalid dial ip %q: %w", host, err)
	}
	addr = addr.Unmap()
	if !addr.IsValid() || addr.IsLoopback() || addr.IsPrivate() ||
		addr.IsLinkLocalUnicast() || addr.IsLinkLocalMulticast() ||
		addr.IsInterfaceLocalMulticast() || addr.IsMulticast() || addr.IsUnspecified() ||
		opsCGNATPrefix.Contains(addr) || opsBenchPrefix.Contains(addr) {
		return fmt.Errorf("ssrf blocked: target ip %s is not allowed", addr.String())
	}
	return nil
}

func handlePkg(ctx context.Context, d *Deps, _ dsl.Invocation, rest string) (model.Response, error) {
	eco, name, ok := parsePkgQuery(rest)
	if !ok {
		return nil, usageError("/xpkg <npm|pypi|crate|go> <包名>", "/xpkg npm react")
	}
	headers := map[string]string{"User-Agent": "rachibot", "Accept": "application/json"}

	var card pkgCard
	var err error
	switch eco {
	case "npm":
		card, err = fetchNPMPackage(ctx, d.http(), name, headers)
	case "pypi":
		card, err = fetchPyPIPackage(ctx, d.http(), name, headers)
	case "crate":
		card, err = fetchCratePackage(ctx, d.http(), name, headers)
	case "go":
		card, err = fetchGoModule(ctx, d.http(), name, headers)
	}
	if err != nil {
		return nil, err
	}
	return textResp(formatPkgCard(card)), nil
}

func fetchNPMPackage(ctx context.Context, client *http.Client, name string, headers map[string]string) (pkgCard, error) {
	u := npmRegistryBaseURL + "/" + url.PathEscape(name)
	out, err := fetchJSON[struct {
		Name        string            `json:"name"`
		Description string            `json:"description"`
		License     string            `json:"license"`
		Homepage    string            `json:"homepage"`
		DistTags    map[string]string `json:"dist-tags"`
		Time        map[string]string `json:"time"`
	}](ctx, client, http.MethodGet, u, nil, headers, maxShortRespBytes)
	if err != nil {
		return pkgCard{}, err
	}
	latest := out.DistTags["latest"]
	homepage := out.Homepage
	if homepage == "" {
		homepage = "https://www.npmjs.com/package/" + name
	}
	return pkgCard{
		Ecosystem:   "npm",
		Name:        out.Name,
		Version:     latest,
		License:     out.License,
		Description: out.Description,
		PublishedAt: out.Time[latest],
		Homepage:    homepage,
	}, nil
}

func fetchPyPIPackage(ctx context.Context, client *http.Client, name string, headers map[string]string) (pkgCard, error) {
	u := pypiBaseURL + "/" + url.PathEscape(name) + "/json"
	out, err := fetchJSON[struct {
		Info struct {
			Name       string `json:"name"`
			Version    string `json:"version"`
			Summary    string `json:"summary"`
			License    string `json:"license"`
			HomePage   string `json:"home_page"`
			PackageURL string `json:"package_url"`
		} `json:"info"`
	}](ctx, client, http.MethodGet, u, nil, headers, maxShortRespBytes)
	if err != nil {
		return pkgCard{}, err
	}
	homepage := out.Info.HomePage
	if homepage == "" {
		homepage = out.Info.PackageURL
	}
	return pkgCard{
		Ecosystem:   "PyPI",
		Name:        out.Info.Name,
		Version:     out.Info.Version,
		License:     out.Info.License,
		Description: out.Info.Summary,
		Homepage:    homepage,
	}, nil
}

func fetchCratePackage(ctx context.Context, client *http.Client, name string, headers map[string]string) (pkgCard, error) {
	u := cratesAPIBaseURL + "/" + url.PathEscape(name)
	out, err := fetchJSON[struct {
		Crate struct {
			Name          string `json:"name"`
			MaxVersion    string `json:"max_stable_version"`
			NewestVersion string `json:"newest_version"`
			Description   string `json:"description"`
			UpdatedAt     string `json:"updated_at"`
			Homepage      string `json:"homepage"`
			Repository    string `json:"repository"`
		} `json:"crate"`
	}](ctx, client, http.MethodGet, u, nil, headers, maxShortRespBytes)
	if err != nil {
		return pkgCard{}, err
	}
	ver := out.Crate.MaxVersion
	if ver == "" {
		ver = out.Crate.NewestVersion
	}
	homepage := out.Crate.Repository
	if homepage == "" {
		homepage = out.Crate.Homepage
	}
	return pkgCard{
		Ecosystem:   "crates.io",
		Name:        out.Crate.Name,
		Version:     ver,
		Description: out.Crate.Description,
		PublishedAt: out.Crate.UpdatedAt,
		Homepage:    homepage,
	}, nil
}

func fetchGoModule(ctx context.Context, client *http.Client, mod string, headers map[string]string) (pkgCard, error) {
	escaped := goModuleEscape(mod)
	u := strings.TrimRight(goProxyBaseURL, "/") + "/" + escaped + "/@latest"
	out, err := fetchJSON[struct {
		Version string `json:"Version"`
		Time    string `json:"Time"`
	}](ctx, client, http.MethodGet, u, nil, headers, maxShortRespBytes)
	if err != nil {
		return pkgCard{}, err
	}
	return pkgCard{
		Ecosystem:   "Go",
		Name:        mod,
		Version:     out.Version,
		PublishedAt: out.Time,
		Homepage:    "https://pkg.go.dev/" + mod,
	}, nil
}
