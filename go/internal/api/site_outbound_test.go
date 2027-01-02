package api_test

import (
	"encoding/json"
	"net/http"
	"strings"
	"testing"

	"pierce/pierced/internal/store"
	"pierce/pierced/internal/supervisor"
)

func TestSiteHTTPOutboundTLSRoundTripAndWire(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	body := siteBodyFull("nas", "home", []string{"nas.example.com"},
		map[string]any{
			"upstream":   "127.0.0.1:8443",
			"backend":    "tls",
			"tls_verify": false,
			"tls_sni":    "backend.internal",
		}, nil)
	resp, raw := e.do(http.MethodPost, "/api/tunnels", body, token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create site: status %d body %s", resp.StatusCode, raw)
	}
	var dto struct {
		HTTP *struct {
			Backend   string `json:"backend"`
			TLSVerify *bool  `json:"tls_verify"`
			TLSSNI    string `json:"tls_sni"`
		} `json:"http"`
	}
	if err := json.Unmarshal(raw, &dto); err != nil || dto.HTTP == nil {
		t.Fatalf("decode site: %v body %s", err, raw)
	}
	if dto.HTTP.Backend != "tls" || dto.HTTP.TLSVerify == nil || *dto.HTTP.TLSVerify ||
		dto.HTTP.TLSSNI != "backend.internal" {
		t.Fatalf("http outbound fields = %+v", dto.HTTP)
	}

	sc, err := supervisor.BuildConfig(e.st, e.cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	var line *supervisor.TunnelCfg
	for i := range sc.Tunnels {
		if sc.Tunnels[i].Name == "nas" {
			line = &sc.Tunnels[i]
		}
	}
	if line == nil || line.Backend != "tls" || line.TLSVerify == nil || *line.TLSVerify ||
		line.TLSSNI != "backend.internal" || line.Local != "127.0.0.1:8443" {
		t.Fatalf("wire line = %+v", line)
	}
}

func TestSiteHTTPPlainRejectsTLSOptions(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	cases := []map[string]any{
		{"upstream": "127.0.0.1:8080", "backend": "plain", "tls_sni": "a.example.com"},
		{"upstream": "127.0.0.1:8080", "tls_verify": false},
		{"upstream": "127.0.0.1:8080", "backend": "tls", "tls_sni": "bad sni!"},
		{"upstream": "127.0.0.1:8080", "backend": "quic"},
	}
	for i, httpBlock := range cases {
		resp, body := e.do(http.MethodPost, "/api/tunnels",
			siteBodyFull("plain-bad", "home", []string{"bad.example.com"}, httpBlock, nil), token)
		if resp.StatusCode != http.StatusBadRequest {
			t.Fatalf("case %d: status %d body %s", i, resp.StatusCode, body)
		}
	}
}

func TestSiteHTTPSRejectsTLSOptionsAndKeepsPaths(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	for _, httpsBlock := range []map[string]any{
		{"upstream": "127.0.0.1:443", "backend": "tls", "tls_verify": true},
		{"upstream": "127.0.0.1:443", "backend": "tls", "tls_sni": "x.example.com"},
	} {
		resp, body := e.do(http.MethodPost, "/api/tunnels",
			siteBodyFull("https-bad", "home", []string{"bad.example.com"}, nil, httpsBlock), token)
		if resp.StatusCode != http.StatusBadRequest {
			t.Fatalf("https with %v: status %d body %s", httpsBlock, resp.StatusCode, body)
		}
	}

	// https (terminated) keeps paths like the plaintext block.
	body := siteBodyFull("paths", "home", []string{"paths.example.com"}, nil, map[string]any{
		"upstream": "127.0.0.1:8080",
		"backend":  "plain",
		"paths": []map[string]any{
			{"prefix": "/", "upstream": "127.0.0.1:8080"},
			{"prefix": "/api", "upstream": "127.0.0.1:9080"},
		},
	})
	resp, raw := e.do(http.MethodPost, "/api/tunnels", body, token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create https paths: status %d body %s", resp.StatusCode, raw)
	}
	var dto struct {
		HTTPS *struct {
			Backend string `json:"backend"`
			Paths   []struct {
				Prefix   string `json:"prefix"`
				Upstream string `json:"upstream"`
			} `json:"paths"`
		} `json:"https"`
	}
	if err := json.Unmarshal(raw, &dto); err != nil || dto.HTTPS == nil || len(dto.HTTPS.Paths) != 2 {
		t.Fatalf("decode https paths: %v body %s", err, raw)
	}
	sc, err := supervisor.BuildConfig(e.st, e.cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	var line *supervisor.TunnelCfg
	for i := range sc.Tunnels {
		if sc.Tunnels[i].Name == "paths"+store.TunnelHTTPSSuffix {
			line = &sc.Tunnels[i]
		}
	}
	if line == nil || len(line.Paths) != 2 || line.Paths[1].Prefix != "/api" || line.Paths[1].Local != "127.0.0.1:9080" {
		t.Fatalf("wire https paths = %+v", line)
	}
}

func TestSiteBlockDefaultBackendIsPlain(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")
	resp, raw := e.do(http.MethodPost, "/api/tunnels", siteBody("web", "home",
		[]string{"web.example.com"}, "127.0.0.1:8080", "", ""), token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create site: status %d body %s", resp.StatusCode, raw)
	}
	if !strings.Contains(string(raw), `"backend":"plain"`) {
		t.Fatalf("default http backend must be plain: %s", raw)
	}
}
