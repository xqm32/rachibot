package command

import (
	"context"
	"crypto/tls"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/http"
	"net/url"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/netguard"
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
		return nil, usageErrorCtx(ctx,
			"/x tls <域名[:端口]|URL>", "/x tls example.com",
			"/x tls <host[:port]|URL>", "/x tls example.com",
		)
	}
	dialCtx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()

	info, err := tlsDialFn(dialCtx, host, addr)
	if err != nil {
		if errors.Is(err, netguard.ErrSSRFBlocked) {
			return nil, model.WrapDomainError(model.ErrInvalidInput, i18n.Pick(ctx,
				"出于安全限制，禁止连接内网或保留地址进行 TLS 检测",
				"Refusing TLS inspection against private or reserved addresses",
			), err)
		}
		return nil, model.WrapDomainError(model.ErrUnavailable, i18n.Pick(ctx,
			"TLS 握手失败：",
			"TLS handshake failed: ",
		)+err.Error(), err)
	}
	return textResp(formatTLSReportLocale(i18n.FromContext(ctx), info, d.now())), nil
}

func inspectPublicTLSCert(ctx context.Context, host, addr string) (tlsCertInfo, error) {
	dialer := &tls.Dialer{
		NetDialer: &net.Dialer{
			Timeout: 8 * time.Second,
			Control: netguard.Control,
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

func handlePkg(ctx context.Context, d *Deps, _ dsl.Invocation, rest string) (model.Response, error) {
	eco, name, ok := parsePkgQuery(rest)
	if !ok {
		return nil, usageErrorCtx(ctx,
			"/x pkg <npm|pypi|crate|go> <包名>", "/x pkg npm react",
			"/x pkg <npm|pypi|crate|go> <package>", "/x pkg npm react",
		)
	}

	var card pkgCard
	var err error
	switch eco {
	case pkgNPM:
		card, err = fetchNPMPackage(ctx, d.http(), name)
	case pkgPyPI:
		card, err = fetchPyPIPackage(ctx, d.http(), name)
	case pkgCrate:
		card, err = fetchCratePackage(ctx, d.http(), name)
	case pkgGo:
		card, err = fetchGoModule(ctx, d.http(), name)
	}
	if err != nil {
		return nil, err
	}
	return textResp(formatPkgCard(card)), nil
}

func fetchPkgJSON[T any](ctx context.Context, client *http.Client, targetURL string) (T, error) {
	headers := map[string]string{"User-Agent": "rachibot", "Accept": "application/json"}
	return fetchJSON[T](ctx, client, http.MethodGet, targetURL, nil, headers, maxShortRespBytes)
}

type npmLicense string

func (l *npmLicense) UnmarshalJSON(data []byte) error {
	var str string
	if err := json.Unmarshal(data, &str); err == nil {
		*l = npmLicense(str)
		return nil
	}
	var obj struct {
		Type string `json:"type"`
	}
	if err := json.Unmarshal(data, &obj); err == nil {
		*l = npmLicense(obj.Type)
		return nil
	}
	return nil
}

func fetchNPMPackage(ctx context.Context, client *http.Client, name string) (pkgCard, error) {
	u := strings.TrimRight(npmRegistryBaseURL, "/") + "/" + url.PathEscape(name)
	out, err := fetchPkgJSON[struct {
		Name        string            `json:"name"`
		Description string            `json:"description"`
		License     npmLicense        `json:"license"`
		Homepage    string            `json:"homepage"`
		DistTags    map[string]string `json:"dist-tags"`
		Time        map[string]string `json:"time"`
	}](ctx, client, u)
	if err != nil {
		return pkgCard{}, err
	}
	pkgName := firstNonEmptyArg(out.Name, name)
	latest := out.DistTags["latest"]
	homepage := out.Homepage
	if homepage == "" {
		homepage = "https://www.npmjs.com/package/" + pkgName
	}
	return pkgCard{
		Ecosystem:   "npm",
		Name:        pkgName,
		Version:     latest,
		License:     string(out.License),
		Description: out.Description,
		PublishedAt: out.Time[latest],
		Homepage:    homepage,
	}, nil
}

func fetchPyPIPackage(ctx context.Context, client *http.Client, name string) (pkgCard, error) {
	u := strings.TrimRight(pypiBaseURL, "/") + "/" + url.PathEscape(name) + "/json"
	out, err := fetchPkgJSON[struct {
		Info struct {
			Name       string `json:"name"`
			Version    string `json:"version"`
			Summary    string `json:"summary"`
			License    string `json:"license"`
			HomePage   string `json:"home_page"`
			PackageURL string `json:"package_url"`
		} `json:"info"`
	}](ctx, client, u)
	if err != nil {
		return pkgCard{}, err
	}
	homepage := out.Info.HomePage
	if homepage == "" {
		homepage = out.Info.PackageURL
	}
	return pkgCard{
		Ecosystem:   "PyPI",
		Name:        firstNonEmptyArg(out.Info.Name, name),
		Version:     out.Info.Version,
		License:     out.Info.License,
		Description: out.Info.Summary,
		Homepage:    homepage,
	}, nil
}

func fetchCratePackage(ctx context.Context, client *http.Client, name string) (pkgCard, error) {
	u := strings.TrimRight(cratesAPIBaseURL, "/") + "/" + url.PathEscape(name)
	out, err := fetchPkgJSON[struct {
		Crate struct {
			Name          string `json:"name"`
			MaxVersion    string `json:"max_stable_version"`
			NewestVersion string `json:"newest_version"`
			Description   string `json:"description"`
			UpdatedAt     string `json:"updated_at"`
			Homepage      string `json:"homepage"`
			Repository    string `json:"repository"`
		} `json:"crate"`
	}](ctx, client, u)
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
		Name:        firstNonEmptyArg(out.Crate.Name, name),
		Version:     ver,
		Description: out.Crate.Description,
		PublishedAt: out.Crate.UpdatedAt,
		Homepage:    homepage,
	}, nil
}

func fetchGoModule(ctx context.Context, client *http.Client, mod string) (pkgCard, error) {
	escaped := goModuleEscape(mod)
	u := strings.TrimRight(goProxyBaseURL, "/") + "/" + escaped + "/@latest"
	out, err := fetchPkgJSON[struct {
		Version string `json:"Version"`
		Time    string `json:"Time"`
	}](ctx, client, u)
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
