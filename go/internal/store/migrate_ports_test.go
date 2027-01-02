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

	// A removed v3 site row whose blocks still carry the per-entry `ports` key.
	httpCfg := `{"upstream":"127.0.0.1:80","ports":[18091],"paths":[{"prefix":"/api","upstream":"127.0.0.1:8080"}]}`
	httpsCfg := `{"upstream":"127.0.0.1:443","backend":"plain","ports":[18444]}`
	if _, err := s.db.Exec(
		`INSERT INTO tunnels (id, name, client_id, kind, domains, http_cfg, https_cfg, bind_port, bind_addr, proto, upstream, enabled, created_at, updated_at)
		 VALUES ('t1','nas','home','site','["nas.example.com"]',?,?,NULL,'','','',1,1,1)`,
		httpCfg, httpsCfg,
	); err != nil {
		t.Fatalf("seed legacy site: %v", err)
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
	// Other fields survive in the legacy JSON.
	if !strings.Contains(rawHTTP, `"upstream":"127.0.0.1:80"`) || !strings.Contains(rawHTTP, `"/api"`) {
		t.Fatalf("http block lost data: %s", rawHTTP)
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
