package api_test

import (
	"encoding/json"
	"net/http"
	"strings"
	"testing"
)

func TestSettingsEntryGroupsValidationAndSwitch(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	// Switch both groups to custom ports.
	resp, body := e.do(http.MethodPut, "/api/settings", map[string]any{
		"public_http_listen":  []string{"127.0.0.1:18080"},
		"public_https_listen": []string{"127.0.0.1:18443"},
	}, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("PUT entry groups: status %d body %s", resp.StatusCode, body)
	}
	resp, body = e.do(http.MethodGet, "/api/settings", nil, token)
	var envelope struct {
		Settings struct {
			PublicHTTPListen  []string `json:"public_http_listen"`
			PublicHTTPSListen []string `json:"public_https_listen"`
		} `json:"settings"`
	}
	if resp.StatusCode != http.StatusOK || json.Unmarshal(body, &envelope) != nil {
		t.Fatalf("GET entry groups: status %d body %s", resp.StatusCode, body)
	}
	if len(envelope.Settings.PublicHTTPListen) != 1 || envelope.Settings.PublicHTTPListen[0] != "127.0.0.1:18080" ||
		len(envelope.Settings.PublicHTTPSListen) != 1 || envelope.Settings.PublicHTTPSListen[0] != "127.0.0.1:18443" {
		t.Fatalf("entry groups = %+v", envelope.Settings)
	}

	// The same port cannot appear in both public groups; the error names both
	// addresses and the port.
	resp, body = e.do(http.MethodPut, "/api/settings", map[string]any{
		"public_http_listen":  []string{"127.0.0.1:18080"},
		"public_https_listen": []string{"127.0.0.1:18080"},
	}, token)
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("cross-group duplicate port: status %d body %s", resp.StatusCode, body)
	}
	for _, want := range []string{"127.0.0.1:18080", "public_http_listen", "public_https_listen", "18080"} {
		if !strings.Contains(string(body), want) {
			t.Fatalf("cross-group error missing %q: %s", want, body)
		}
	}

	// Public entries stay disjoint from tunnel_listen and the console listener.
	for _, patch := range []map[string]any{
		{"public_http_listen": []string{"127.0.0.1:5000"}},  // default tunnel_listen port
		{"public_https_listen": []string{"127.0.0.1:8080"}}, // default console port
	} {
		resp, body = e.do(http.MethodPut, "/api/settings", patch, token)
		if resp.StatusCode != http.StatusBadRequest {
			t.Fatalf("PUT %v: status %d body %s", patch, resp.StatusCode, body)
		}
		if !strings.Contains(string(body), "clashes") && !strings.Contains(string(body), "same port") {
			t.Fatalf("reserved-port error too vague for %v: %s", patch, body)
		}
	}

	// Failed writes must not change the stored groups.
	resp, body = e.do(http.MethodGet, "/api/settings", nil, token)
	if resp.StatusCode != http.StatusOK || json.Unmarshal(body, &envelope) != nil {
		t.Fatalf("GET after rejected writes: status %d body %s", resp.StatusCode, body)
	}
	if envelope.Settings.PublicHTTPListen[0] != "127.0.0.1:18080" {
		t.Fatalf("entry groups changed by rejected write: %+v", envelope.Settings)
	}
}
