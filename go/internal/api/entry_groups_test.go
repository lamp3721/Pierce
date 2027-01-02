package api_test

import (
	"encoding/json"
	"net/http"
	"strings"
	"testing"
)

func TestSettingsPublicListenValidationAndSwitch(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	// Switch the single public entry list to custom, mixed-protocol ports.
	resp, body := e.do(http.MethodPut, "/api/settings", map[string]any{
		"public_listen": []string{"127.0.0.1:18080", "127.0.0.1:18443"},
	}, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("PUT public_listen: status %d body %s", resp.StatusCode, body)
	}
	resp, body = e.do(http.MethodGet, "/api/settings", nil, token)
	var envelope struct {
		Settings struct {
			PublicListen []string `json:"public_listen"`
		} `json:"settings"`
	}
	if resp.StatusCode != http.StatusOK || json.Unmarshal(body, &envelope) != nil {
		t.Fatalf("GET public_listen: status %d body %s", resp.StatusCode, body)
	}
	if len(envelope.Settings.PublicListen) != 2 ||
		envelope.Settings.PublicListen[0] != "127.0.0.1:18080" ||
		envelope.Settings.PublicListen[1] != "127.0.0.1:18443" {
		t.Fatalf("public_listen = %+v", envelope.Settings.PublicListen)
	}

	// A duplicate inside the single list is rejected (no cross-group rule in
	// v3.3; the same address twice is still a duplicate).
	resp, body = e.do(http.MethodPut, "/api/settings", map[string]any{
		"public_listen": []string{"127.0.0.1:18080", "127.0.0.1:18080"},
	}, token)
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("duplicate public entry: status %d body %s", resp.StatusCode, body)
	}
	for _, want := range []string{"127.0.0.1:18080", "duplicate"} {
		if !strings.Contains(string(body), want) {
			t.Fatalf("duplicate error missing %q: %s", want, body)
		}
	}

	// Public entries stay disjoint from tunnel_listen and the console listener.
	for _, patch := range []map[string]any{
		{"public_listen": []string{"0.0.0.0:5000"}},   // exact default tunnel_listen address
		{"public_listen": []string{"127.0.0.1:8080"}}, // default console port
	} {
		resp, body = e.do(http.MethodPut, "/api/settings", patch, token)
		if resp.StatusCode != http.StatusBadRequest {
			t.Fatalf("PUT %v: status %d body %s", patch, resp.StatusCode, body)
		}
		if !strings.Contains(string(body), "clashes") && !strings.Contains(string(body), "already in") {
			t.Fatalf("reserved-port error too vague for %v: %s", patch, body)
		}
	}

	// Failed writes must not change the stored list.
	resp, body = e.do(http.MethodGet, "/api/settings", nil, token)
	if resp.StatusCode != http.StatusOK || json.Unmarshal(body, &envelope) != nil {
		t.Fatalf("GET after rejected writes: status %d body %s", resp.StatusCode, body)
	}
	if envelope.Settings.PublicListen[0] != "127.0.0.1:18080" {
		t.Fatalf("public_listen changed by rejected write: %+v", envelope.Settings.PublicListen)
	}
}
