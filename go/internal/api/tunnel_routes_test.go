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

func TestDomainOneRecordCoversPlainAndTLS(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	// One record = plaintext upstream + TLS passthrough upstream.
	mustCreateSite(t, e, token, domainBody("nas", "home", []string{"nas.example.com"},
		"127.0.0.1:19001", "127.0.0.1:19003", nil))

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
		t.Fatalf("one domain must be one row, got %d: %s", len(list.Tunnels), body)
	}
	row := list.Tunnels[0]
	if row["kind"] != "domain" || row["upstream"] != "127.0.0.1:19001" ||
		row["tls_upstream"] != "127.0.0.1:19003" {
		t.Fatalf("domain fields not rendered on one row: %s", body)
	}
	for _, gone := range []string{"http", "https", "backend", "mode"} {
		if _, ok := row[gone]; ok {
			t.Fatalf("domain row must not expose %q: %s", gone, body)
		}
	}
}

// TestDomainHasNoPorts pins that a domain route has no per-entry port filter:
// the DTO never emits `ports`, and the apply wire carries no `ports` key.
func TestDomainHasNoPorts(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")
	mustCreateSite(t, e, token, domainBody("nas", "home", []string{"nas.example.com"},
		"127.0.0.1:80", "127.0.0.1:443", nil))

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
		t.Fatalf("tunnels = %s", body)
	}
	if _, ok := list.Tunnels[0]["ports"]; ok {
		t.Fatalf("domain must not expose ports: %s", body)
	}

	sc, err := supervisor.BuildConfig(e.st, e.cfg)
	if err != nil {
		t.Fatalf("build config: %v", err)
	}
	if len(sc.Tunnels) != 1 {
		t.Fatalf("line entries = %+v", sc.Tunnels)
	}
	raw, err := json.Marshal(sc.Tunnels[0])
	if err != nil {
		t.Fatalf("marshal line: %v", err)
	}
	if strings.Contains(string(raw), `"ports"`) {
		t.Fatalf("line must not carry ports: %s", raw)
	}
}

// TestPortsRejected pins the API contract: a non-empty legacy `ports` list is
// rejected with 400 ports_removed instead of silently ignored. An empty list
// means "no selection" and is accepted.
func TestPortsRejected(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	withPorts := domainBody("nas", "home", []string{"nas.example.com"}, "127.0.0.1:80", "", nil)
	withPorts["ports"] = []int{18091}
	resp, body := e.do(http.MethodPost, "/api/tunnels", withPorts, token)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), `"ports_removed"`) {
		t.Fatalf("create with ports: status %d body %s", resp.StatusCode, body)
	}

	emptyPorts := domainBody("nas", "home", []string{"nas.example.com"}, "127.0.0.1:80", "", nil)
	emptyPorts["ports"] = []int{}
	id := mustCreateSite(t, e, token, emptyPorts)

	upd := domainBody("nas", "home", []string{"nas.example.com"}, "127.0.0.1:80", "", nil)
	upd["ports"] = []int{18444}
	resp, body = e.do(http.MethodPut, "/api/tunnels/"+id, upd, token)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), `"ports_removed"`) {
		t.Fatalf("update with ports: status %d body %s", resp.StatusCode, body)
	}
}
