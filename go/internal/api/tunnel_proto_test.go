package api_test

import (
	"encoding/json"
	"net/http"
	"strings"
	"testing"

	"pierce/pierced/internal/supervisor"
)

func TestTunnelProtoAndUnixLocal(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	// proto=udp on a port tunnel: accepted, round-trips, and reaches apply.
	resp, body := e.do(http.MethodPost, "/api/tunnels", map[string]any{
		"name": "dns-udp", "client_id": "home", "mode": "port",
		"bind_port": 18081, "local": "127.0.0.1:53", "proto": "udp", "enabled": true,
	}, token)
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
	if udpCfg == nil || udpCfg.Proto != "udp" {
		t.Fatalf("apply config missing proto=udp: %+v", udpCfg)
	}

	// A port tunnel without proto defaults to tcp (backward compatible).
	resp, body = e.do(http.MethodPost, "/api/tunnels", map[string]any{
		"name": "web-tcp", "client_id": "home", "mode": "port",
		"bind_port": 18082, "local": "127.0.0.1:80", "enabled": true,
	}, token)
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

	// proto is ignored for non-port modes and not persisted there.
	resp, body = e.do(http.MethodPost, "/api/tunnels", map[string]any{
		"name": "web-https", "client_id": "home", "mode": "https",
		"domains": []string{"app.example.com"}, "local": "127.0.0.1:8080",
		"proto": "udp", "enabled": true,
	}, token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create https tunnel: status %d body %s", resp.StatusCode, body)
	}
	var httpsTunnel map[string]any
	if err := json.Unmarshal(body, &httpsTunnel); err != nil {
		t.Fatalf("decode tunnel: %v", err)
	}
	if _, ok := httpsTunnel["proto"]; ok {
		t.Fatalf("non-port tunnel must not carry proto: %s", body)
	}

	// local=unix:/path is accepted verbatim and reaches apply unchanged.
	resp, body = e.do(http.MethodPost, "/api/tunnels", map[string]any{
		"name": "unix-web", "client_id": "home", "mode": "https",
		"domains": []string{"unix.example.com"}, "local": "unix:/tmp/pierce-test.sock",
		"enabled": true,
	}, token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create unix local tunnel: status %d body %s", resp.StatusCode, body)
	}
	var unixTunnel map[string]any
	if err := json.Unmarshal(body, &unixTunnel); err != nil {
		t.Fatalf("decode tunnel: %v", err)
	}
	if unixTunnel["local"] != "unix:/tmp/pierce-test.sock" {
		t.Fatalf("unix local not preserved: %v", unixTunnel["local"])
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
	if unixCfg == nil || unixCfg.Local != "unix:/tmp/pierce-test.sock" {
		t.Fatalf("apply config lost unix local: %+v", unixCfg)
	}

	// Updating a port tunnel to proto=udp persists it, and GET /api/tunnels
	// reflects it.
	resp, body = e.do(http.MethodPost, "/api/clients", map[string]string{"name": "proto-upd"}, token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create client: status %d body %s", resp.StatusCode, body)
	}
	udpID := created["id"].(string)
	resp, body = e.do(http.MethodPut, "/api/tunnels/"+udpID, map[string]any{
		"name": "dns-udp", "client_id": "home", "mode": "port",
		"bind_port": 18081, "local": "127.0.0.1:53", "proto": "udp", "enabled": true,
	}, token)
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
