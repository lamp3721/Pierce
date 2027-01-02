package store

import (
	"strings"
	"testing"
)

func TestClearLegacySitePorts(t *testing.T) {
	s, err := Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = s.Close() }()

	if err := s.CreateTunnel(Tunnel{
		ID: "t1", Name: "nas", ClientID: "home", Kind: TunnelKindSite, Enabled: true,
		Domains: []string{"nas.example.com"},
		HTTP:    &SiteHTTP{Upstream: "127.0.0.1:80", Paths: []SitePath{{Prefix: "/api", Upstream: "127.0.0.1:8080"}}},
		HTTPS:   &SiteHTTPS{Upstream: "127.0.0.1:443", Backend: HTTPSBackendPlain},
	}); err != nil {
		t.Fatalf("create site: %v", err)
	}
	// Rewrite the blocks into the v3.2 shape that still carries `ports`.
	httpCfg := `{"upstream":"127.0.0.1:80","ports":[18091],"paths":[{"prefix":"/api","upstream":"127.0.0.1:8080"}]}`
	httpsCfg := `{"upstream":"127.0.0.1:443","backend":"plain","ports":[18444]}`
	if _, err := s.db.Exec(`UPDATE tunnels SET http_cfg = ?, https_cfg = ? WHERE id = ?`, httpCfg, httpsCfg, "t1"); err != nil {
		t.Fatalf("seed legacy ports: %v", err)
	}

	n, err := s.ClearLegacySitePorts()
	if err != nil {
		t.Fatalf("clear legacy ports: %v", err)
	}
	if n != 1 {
		t.Fatalf("cleared rows = %d, want 1", n)
	}

	var rawHTTP, rawHTTPS string
	if err := s.db.QueryRow(`SELECT http_cfg, https_cfg FROM tunnels WHERE id = ?`, "t1").Scan(&rawHTTP, &rawHTTPS); err != nil {
		t.Fatalf("read back row: %v", err)
	}
	if strings.Contains(rawHTTP, `"ports"`) || strings.Contains(rawHTTPS, `"ports"`) {
		t.Fatalf("ports still persisted: http=%s https=%s", rawHTTP, rawHTTPS)
	}

	// The row still decodes into usable blocks (upstream/paths preserved), so it
	// keeps producing the same line routes minus the port filter.
	got, err := s.GetTunnel("t1")
	if err != nil {
		t.Fatalf("get tunnel: %v", err)
	}
	if got.HTTP == nil || got.HTTP.Upstream != "127.0.0.1:80" || len(got.HTTP.Paths) != 1 ||
		got.HTTPS == nil || got.HTTPS.Upstream != "127.0.0.1:443" {
		t.Fatalf("migrated blocks = %+v / %+v", got.HTTP, got.HTTPS)
	}

	// Idempotent: a second run touches nothing.
	if n, err := s.ClearLegacySitePorts(); err != nil || n != 0 {
		t.Fatalf("second run = %d, %v; want 0, nil", n, err)
	}
}

func TestClearLegacySitePortsEmptyDB(t *testing.T) {
	s, err := Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = s.Close() }()
	if n, err := s.ClearLegacySitePorts(); err != nil || n != 0 {
		t.Fatalf("empty db = %d, %v; want 0, nil", n, err)
	}
}
