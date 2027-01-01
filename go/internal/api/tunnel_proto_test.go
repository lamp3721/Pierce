package api_test

import (
	"encoding/json"
	"net/http"
	"strings"
	"testing"

	"pierce/pierced/internal/supervisor"
)

func TestTunnelProtoAndUnixUpstream(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	// proto=udp on a port mapping: accepted, round-trips, and reaches apply.
	udpBody := portBody("dns-udp", "home", 18081, "127.0.0.1:53")
	udpBody["proto"] = "udp"
	resp, body := e.do(http.MethodPost, "/api/tunnels", udpBody, token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create udp port tunnel: status %d body %s", resp.StatusCode, body)
	}
	var created map[string]any
	if err := json.Unmarshal(body, &created); err != nil {
		t.Fatalf("decode tunnel: %v", err)
	}
	if created["proto"] != "udp" {
		t.Fatalf("created proto = %v, want udp: %s", created["proto"], body)
	}

	sc, err := supervisor.BuildConfig(e.st, e.cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	var udpCfg *supervisor.TunnelCfg
	for i := range sc.Tunnels {
		if sc.Tunnels[i].Name == "dns-udp" {
			udpCfg = &sc.Tunnels[i]
		}
	}
	if udpCfg == nil || udpCfg.Proto != "udp" || udpCfg.Kind != "port" {
		t.Fatalf("apply config missing udp port entry: %+v", udpCfg)
	}

	// A port mapping without proto defaults to tcp.
	resp, body = e.do(http.MethodPost, "/api/tunnels", portBody("web-tcp", "home", 18082, "127.0.0.1:80"), token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create tcp port tunnel: status %d body %s", resp.StatusCode, body)
	}
	var tcpTunnel map[string]any
	if err := json.Unmarshal(body, &tcpTunnel); err != nil {
		t.Fatalf("decode tunnel: %v", err)
	}
	if tcpTunnel["proto"] != "tcp" {
		t.Fatalf("default proto = %v, want tcp: %s", tcpTunnel["proto"], body)
	}

	// A site does not carry proto; sending one is rejected as a port-only field.
	resp, body = e.do(http.MethodPost, "/api/tunnels", map[string]any{
		"kind": "site", "name": "web-https", "client_id": "home",
		"domains": []string{"app.example.com"},
		"https":   map[string]any{"upstream": "127.0.0.1:8080", "backend": "plain"},
		"proto":   "udp", "enabled": true,
	}, token)
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("site with proto: status %d body %s", resp.StatusCode, body)
	}

	// upstream=unix:/path is accepted verbatim and reaches apply unchanged.
	resp, body = e.do(http.MethodPost, "/api/tunnels", siteBody("unix-web", "home",
		[]string{"unix.example.com"}, "unix:/tmp/pierce-test.sock", "", ""), token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create unix upstream site: status %d body %s", resp.StatusCode, body)
	}
	var unixTunnel map[string]any
	if err := json.Unmarshal(body, &unixTunnel); err != nil {
		t.Fatalf("decode tunnel: %v", err)
	}
	httpBlock, _ := unixTunnel["http"].(map[string]any)
	if httpBlock == nil || httpBlock["upstream"] != "unix:/tmp/pierce-test.sock" {
		t.Fatalf("unix upstream not preserved: %v", unixTunnel["http"])
	}
	sc, err = supervisor.BuildConfig(e.st, e.cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	var unixCfg *supervisor.TunnelCfg
	for i := range sc.Tunnels {
		if sc.Tunnels[i].Name == "unix-web" {
			unixCfg = &sc.Tunnels[i]
		}
	}
	if unixCfg == nil || unixCfg.Local != "unix:/tmp/pierce-test.sock" || unixCfg.Side != "http" {
		t.Fatalf("apply config lost unix upstream: %+v", unixCfg)
	}

	// Updating a port mapping keeps proto=udp, and GET /api/tunnels reflects it.
	udpID := created["id"].(string)
	upd := portBody("dns-udp", "home", 18081, "127.0.0.1:53")
	upd["proto"] = "udp"
	resp, body = e.do(http.MethodPut, "/api/tunnels/"+udpID, upd, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("update udp tunnel: status %d body %s", resp.StatusCode, body)
	}
	resp, body = e.do(http.MethodGet, "/api/tunnels", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("list tunnels: status %d", resp.StatusCode)
	}
	if !strings.Contains(string(body), `"proto":"udp"`) {
		t.Fatalf("GET /api/tunnels missing proto:udp: %s", body)
	}
}
