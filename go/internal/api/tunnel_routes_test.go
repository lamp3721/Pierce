package api_test

import (
	"encoding/json"
	"net/http"
	"strings"
	"testing"

	"pierce/pierced/internal/supervisor"
)

func mustCreateSite(t *testing.T, e *testEnv, token string, body map[string]any) string {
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

func TestSiteDomainConflictRejectsSecondSite(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")
	mustCreateSite(t, e, token, siteBody("web1", "home",
		[]string{"app.example.com"}, "127.0.0.1:8080", "", ""))

	// Same domain, a different site record: 409 naming the occupying site.
	resp, body := e.do(http.MethodPost, "/api/tunnels", siteBody("web2", "home",
		[]string{"APP.Example.com:443"}, "127.0.0.1:8081", "", ""), token)
	if resp.StatusCode != http.StatusConflict {
		t.Fatalf("second site on the same domain: status %d body %s", resp.StatusCode, body)
	}
	for _, want := range []string{"conflict", "app.example.com", "web1"} {
		if !strings.Contains(string(body), want) {
			t.Fatalf("conflict message missing %q: %s", want, body)
		}
	}

	// A wildcard is a literal domain and does not collide with an exact one.
	mustCreateSite(t, e, token, siteBody("wild", "home",
		[]string{"*.app.example.com"}, "127.0.0.1:8082", "", ""))
}

func TestSiteDomainConflictUpdateExcludesSelf(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")
	id := mustCreateSite(t, e, token, siteBody("web1", "home",
		[]string{"app.example.com"}, "127.0.0.1:8080", "", ""))
	mustCreateSite(t, e, token, siteBody("api", "home",
		[]string{"api.example.com"}, "127.0.0.1:8081", "", ""))

	// Updating a site with its own domain must not conflict with itself.
	resp, body := e.do(http.MethodPut, "/api/tunnels/"+id, siteBody("web1", "home",
		[]string{"app.example.com"}, "127.0.0.1:9090", "", ""), token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("update self: status %d body %s", resp.StatusCode, body)
	}

	// Taking another site's domain is rejected.
	resp, body = e.do(http.MethodPut, "/api/tunnels/"+id, siteBody("web1", "home",
		[]string{"api.example.com"}, "127.0.0.1:9090", "", ""), token)
	if resp.StatusCode != http.StatusConflict || !strings.Contains(string(body), "api") {
		t.Fatalf("update onto another site's domain: status %d body %s", resp.StatusCode, body)
	}
}

func TestSiteOneRecordCoversBothSides(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	// One site = 80 and 443 upstreams on the same record; no second row needed.
	mustCreateSite(t, e, token, siteBody("nas", "home", []string{"nas.example.com"},
		"127.0.0.1:19001", "127.0.0.1:19003", "tls"))

	resp, body := e.do(http.MethodGet, "/api/tunnels", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("list tunnels: status %d body %s", resp.StatusCode, body)
	}
	var list struct {
		Tunnels []map[string]any `json:"tunnels"`
	}
	if err := json.Unmarshal(body, &list); err != nil {
		t.Fatalf("decode tunnels: %v", err)
	}
	if len(list.Tunnels) != 1 {
		t.Fatalf("one site must be one row, got %d: %s", len(list.Tunnels), body)
	}
	row := list.Tunnels[0]
	httpBlock, _ := row["http"].(map[string]any)
	httpsBlock, _ := row["https"].(map[string]any)
	if httpBlock == nil || httpsBlock == nil ||
		httpBlock["upstream"] != "127.0.0.1:19001" ||
		httpsBlock["upstream"] != "127.0.0.1:19003" || httpsBlock["backend"] != "tls" {
		t.Fatalf("site sides not rendered on one row: %s", body)
	}
	if _, ok := row["mode"]; ok {
		t.Fatalf("v3 row must not expose mode: %s", body)
	}
}

// TestSitePortsRemovedFromDTOAndWire pins that a site has no per-entry port
// filter: the DTO never emits `ports`, and the apply wire carries no `ports`
// key. A site applies on every public entry port.
func TestSitePortsRemovedFromDTOAndWire(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")
	mustCreateSite(t, e, token, siteBody("nas", "home", []string{"nas.example.com"},
		"127.0.0.1:80", "127.0.0.1:443", "plain"))

	resp, body := e.do(http.MethodGet, "/api/tunnels", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("list tunnels: status %d body %s", resp.StatusCode, body)
	}
	var list struct {
		Tunnels []struct {
			HTTP  map[string]any `json:"http"`
			HTTPS map[string]any `json:"https"`
		} `json:"tunnels"`
	}
	if err := json.Unmarshal(body, &list); err != nil {
		t.Fatalf("decode tunnels: %v", err)
	}
	if len(list.Tunnels) != 1 {
		t.Fatalf("tunnels = %s", body)
	}
	if _, ok := list.Tunnels[0].HTTP["ports"]; ok {
		t.Fatalf("http block must not expose ports: %s", body)
	}
	if _, ok := list.Tunnels[0].HTTPS["ports"]; ok {
		t.Fatalf("https block must not expose ports: %s", body)
	}

	sc, err := supervisor.BuildConfig(e.st, e.cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if len(sc.Tunnels) != 2 {
		t.Fatalf("line entries = %+v", sc.Tunnels)
	}
	for _, tc := range sc.Tunnels {
		raw, err := json.Marshal(tc)
		if err != nil {
			t.Fatalf("marshal line %s: %v", tc.Name, err)
		}
		if strings.Contains(string(raw), `"ports"`) {
			t.Fatalf("line %s must not carry ports: %s", tc.Name, raw)
		}
	}
}

// TestSitePortsRejected pins the API contract: a non-empty legacy `ports` list
// is rejected with 400 ports_removed (create and update) instead of silently
// ignored. An empty list means "no selection" and is accepted.
func TestSitePortsRejected(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	withPorts := map[string]any{
		"kind": "site", "name": "nas", "client_id": "home",
		"domains": []string{"nas.example.com"}, "enabled": true,
		"http": map[string]any{"upstream": "127.0.0.1:80", "ports": []int{18091}},
	}
	resp, body := e.do(http.MethodPost, "/api/tunnels", withPorts, token)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), `"ports_removed"`) {
		t.Fatalf("create with ports: status %d body %s", resp.StatusCode, body)
	}

	emptyPorts := map[string]any{
		"kind": "site", "name": "nas", "client_id": "home",
		"domains": []string{"nas.example.com"}, "enabled": true,
		"http": map[string]any{"upstream": "127.0.0.1:80", "ports": []int{}},
	}
	id := mustCreateSite(t, e, token, emptyPorts)

	upd := map[string]any{
		"kind": "site", "name": "nas", "client_id": "home",
		"domains": []string{"nas.example.com"}, "enabled": true,
		"https": map[string]any{"upstream": "127.0.0.1:443", "ports": []int{18444}},
	}
	resp, body = e.do(http.MethodPut, "/api/tunnels/"+id, upd, token)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), `"ports_removed"`) {
		t.Fatalf("update with ports: status %d body %s", resp.StatusCode, body)
	}
}
