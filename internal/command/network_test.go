package command

import (
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
)

func TestIPAndResolveCommandsAndFalsePositiveGuards(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case strings.HasPrefix(r.URL.Path, "/ipapi/"):
			_, _ = w.Write([]byte(`{"status":"success","query":"1.1.1.1","country":"Australia","countryCode":"AU","regionName":"Queensland","region":"QLD","city":"South Brisbane","zip":"4101","timezone":"Australia/Brisbane","isp":"Cloudflare","org":"APNIC","as":"AS13335 Cloudflare, Inc.","lat":-27.47,"lon":153.02}`))
		case r.URL.Path == "/ipzx":
			if r.URL.Query().Get("ip") == "2.2.2.2" {
				_, _ = w.Write([]byte(`{"data":{"location":"   "}}`))
				return
			}
			_, _ = w.Write([]byte(`{"data":{"location":"美国 Cloudflare CDN"}}`))
		case r.URL.Path == "/dns/resolve":
			if r.URL.Query().Get("name") == "none.invalid" {
				_, _ = w.Write([]byte(`{"Status":3}`))
				return
			}
			_, _ = w.Write([]byte(`{"Status":0,"Answer":[{"data":"93.184.216.34"}]}`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	origIPAPI, origIPZX, origDNS := ipAPIBaseURL, ipZXIncURL, dnsGoogleResolveURL
	ipAPIBaseURL = srv.URL + "/ipapi"
	ipZXIncURL = srv.URL + "/ipzx"
	dnsGoogleResolveURL = srv.URL + "/dns/resolve"
	defer func() {
		ipAPIBaseURL, ipZXIncURL, dnsGoogleResolveURL = origIPAPI, origIPZX, origDNS
	}()

	d := &Deps{KV: newMemKV(), HTTPClient: srv.Client()}

	// 1. ip lookup (default and #z)
	inv, _ := dsl.Parse(model.Request{Msg: "ip 1.1.1.1"})
	r, ok, err := RunShortCircuit(t.Context(), d, inv)
	if err != nil || !ok || !strings.Contains(model.ResponseText(r), "1.1.1.1") || !strings.Contains(model.ResponseText(r), "AS13335") {
		t.Fatalf("ip 1.1.1.1 = (%v, %v, %v)", r, ok, err)
	}

	invZ, _ := dsl.Parse(model.Request{Msg: "#z ip 1.1.1.1"})
	rz, ok, err := RunShortCircuit(t.Context(), d, invZ)
	if err != nil || !ok || model.ResponseText(rz) != "美国 Cloudflare CDN" {
		t.Fatalf("#z ip = (%v, %v, %v)", rz, ok, err)
	}
	invZEmpty, _ := dsl.Parse(model.Request{Msg: "#z ip 2.2.2.2"})
	if _, ok, err := RunShortCircuit(t.Context(), d, invZEmpty); !ok || !errors.Is(err, model.ErrNotFound) {
		t.Fatalf("#z empty location = (ok=%v, err=%v), want ErrNotFound", ok, err)
	}

	// 2. Bare ip and malformed IP -> handled with localized usage error
	for _, msg := range []string{"ip", "ip 999.999.999.999"} {
		invBad, _ := dsl.Parse(model.Request{Msg: msg})
		_, ok, err := RunShortCircuit(t.Context(), d, invBad)
		if !ok || err == nil || !strings.Contains(err.Error(), "用法：") {
			t.Fatalf("%q expected handled usage error, got ok=%v err=%v", msg, ok, err)
		}
	}

	// 3. resolve domain, URL extraction, #raw JSON, and NXDOMAIN localized error
	invRes, _ := dsl.Parse(model.Request{Msg: "resolve https://example.com/foo"})
	rr, ok, err := RunShortCircuit(t.Context(), d, invRes)
	if err != nil || !ok || model.ResponseText(rr) != "93.184.216.34" {
		t.Fatalf("resolve URL = (%v, %v, %v)", rr, ok, err)
	}

	invRaw, _ := dsl.Parse(model.Request{Msg: "#raw resolve example.com"})
	rraw, ok, err := RunShortCircuit(t.Context(), d, invRaw)
	if err != nil || !ok {
		t.Fatalf("#raw resolve = (%v, %v, %v)", rraw, ok, err)
	}
	if _, isJSON := rraw.(model.JSONResponse); !isJSON {
		t.Fatalf("expected JSONResponse for #raw resolve, got %T", rraw)
	}

	invNX, _ := dsl.Parse(model.Request{Msg: "resolve none.invalid"})
	if _, ok, err := RunShortCircuit(i18n.WithLocale(t.Context(), i18n.En), d, invNX); !ok || err == nil || !strings.Contains(err.Error(), "No DNS records found") {
		t.Fatalf("NXDOMAIN en = ok=%v err=%v", ok, err)
	}

	// 4. False-positive guards: natural chat words and multi-word prose must NOT short-circuit.
	for _, chat := range []string{
		"iphone 16 pro max",
		"iPhone vs Android",
		"ipad air M3",
		"ip 地址是什么意思",
		"ip routing in Go",
		"resolved the memory leak",
		"resolve this merge conflict",
		"resolve conflicts quickly",
	} {
		invChat, _ := dsl.Parse(model.Request{Msg: chat})
		if _, handled, err := RunShortCircuit(t.Context(), d, invChat); handled || err != nil {
			t.Fatalf("natural phrase %q unexpectedly matched short-circuit (handled=%v, err=%v)", chat, handled, err)
		}
	}
}
