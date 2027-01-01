package api_test

import (
	"encoding/json"
	"net/http"
	"strings"
	"testing"
)

func tunnelBody(name, mode string, domains []string, pathPrefix, local string) map[string]any {
	body := map[string]any{
		"name":      name,
		"client_id": "home",
		"mode":      mode,
		"domains":   domains,
		"local":     local,
		"enabled":   true,
	}
	if pathPrefix != "" {
		body["path_prefix"] = pathPrefix
	}
	return body
}

func mustCreateTunnel(t *testing.T, e *testEnv, token string, body map[string]any) string {
	t.Helper()
	resp, raw := e.do(http.MethodPost, "/api/tunnels", body, token)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("create tunnel %v: status %d body %s", body["name"], resp.StatusCode, raw)
	}
	var created struct {
		ID string `json:"id"`
	}
	if err := json.Unmarshal(raw, &created); err != nil {
		t.Fatalf("decode tunnel: %v", err)
	}
	return created.ID
}

func expectRouteConflict(t *testing.T, e *testEnv, token, domain, otherName string, body map[string]any) {
	t.Helper()
	resp, raw := e.do(http.MethodPost, "/api/tunnels", body, token)
	if resp.StatusCode != http.StatusConflict {
		t.Fatalf("want 409 conflict for %v, got %d body %s", body["name"], resp.StatusCode, raw)
	}
	text := string(raw)
	for _, want := range []string{`"conflict"`, domain, otherName} {
		if !strings.Contains(text, want) {
			t.Fatalf("conflict message missing %q: %s", want, text)
		}
	}
}

func TestTunnelRouteConflictRejectsDuplicateTCP(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")
	mustCreateTunnel(t, e, token, tunnelBody("ssh1", "tcp", []string{"ssh.example.com"}, "", "127.0.0.1:22"))
	expectRouteConflict(t, e, token, "ssh.example.com", "ssh1",
		tunnelBody("ssh2", "tcp", []string{"SSH.Example.com:443"}, "", "127.0.0.1:2222"))
}

func TestTunnelRouteConflictRejectsSameDomainSamePath(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")
	mustCreateTunnel(t, e, token, tunnelBody("web1", "https", []string{"app.example.com"}, "/", "127.0.0.1:8080"))
	// Same https, same path ("" normalizes to "/").
	expectRouteConflict(t, e, token, "app.example.com", "web1",
		tunnelBody("web2", "https", []string{"app.example.com"}, "", "127.0.0.1:8081"))
	// https + http are the same class: same domain + same path conflicts too.
	expectRouteConflict(t, e, token, "app.example.com", "web1",
		tunnelBody("web3", "http", []string{"app.example.com"}, "/", "127.0.0.1:8082"))
}

func TestTunnelRouteConflictAllowsTCPAndPlainCoexistence(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")
	mustCreateTunnel(t, e, token, tunnelBody("web1", "https", []string{"dual.example.com"}, "/", "127.0.0.1:8080"))
	mustCreateTunnel(t, e, token, tunnelBody("tls1", "tcp", []string{"dual.example.com"}, "", "127.0.0.1:8443"))
}

func TestTunnelRouteConflictAllowsDifferentPathPrefixes(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")
	mustCreateTunnel(t, e, token, tunnelBody("root", "https", []string{"app.example.com"}, "/", "127.0.0.1:8080"))
	mustCreateTunnel(t, e, token, tunnelBody("api", "https", []string{"app.example.com"}, "/api", "127.0.0.1:8081"))
	// "/api/" normalizes to "/api" and conflicts with the api tunnel.
	expectRouteConflict(t, e, token, "app.example.com", "api",
		tunnelBody("api2", "http", []string{"app.example.com"}, "/api/", "127.0.0.1:8082"))
}

func TestTunnelRouteConflictUpdateExcludesSelf(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")
	id := mustCreateTunnel(t, e, token, tunnelBody("web1", "https", []string{"app.example.com"}, "/", "127.0.0.1:8080"))

	// Updating the tunnel itself (same domain/path) must not conflict with itself.
	resp, raw := e.do(http.MethodPut, "/api/tunnels/"+id, map[string]any{
		"name":        "web1",
		"client_id":   "home",
		"mode":        "https",
		"domains":     []string{"app.example.com"},
		"path_prefix": "/",
		"local":       "127.0.0.1:9090",
		"enabled":     true,
	}, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("update self: status %d body %s", resp.StatusCode, raw)
	}

	// Changing the path of an existing tunnel onto another tunnel's path is rejected.
	mustCreateTunnel(t, e, token, tunnelBody("api", "https", []string{"app.example.com"}, "/api", "127.0.0.1:8081"))
	resp, raw = e.do(http.MethodPut, "/api/tunnels/"+id, map[string]any{
		"name":        "web1",
		"client_id":   "home",
		"mode":        "https",
		"domains":     []string{"app.example.com"},
		"path_prefix": "/api",
		"local":       "127.0.0.1:9090",
		"enabled":     true,
	}, token)
	if resp.StatusCode != http.StatusConflict || !strings.Contains(string(raw), "api") {
		t.Fatalf("update onto another tunnel's path: status %d body %s", resp.StatusCode, raw)
	}
}
