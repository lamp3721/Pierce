package store

import (
	"database/sql"
	"encoding/json"
	"strconv"
	"strings"
	"testing"
)

func insertV2Tunnel(t *testing.T, st *Store, id, name, mode string, domains []string,
	bindPort *int, pathPrefix, local string, enabled bool, createdAt int64) {
	t.Helper()
	domainsJSON, err := json.Marshal(domains)
	if err != nil {
		t.Fatalf("marshal domains: %v", err)
	}
	_, err = st.DB().Exec(
		`INSERT INTO tunnels (id, name, client_id, mode, bind_port, bind_addr, proto, domains,
		 path_prefix, local, enabled, created_at, updated_at)
		 VALUES (?, ?, 'home', ?, ?, '', '', ?, ?, ?, ?, ?, ?)`,
		id, name, mode, nullablePort(bindPort), string(domainsJSON), pathPrefix, local,
		boolInt(enabled), createdAt, createdAt,
	)
	if err != nil {
		t.Fatalf("insert v2 tunnel %s: %v", name, err)
	}
}

func tunnelByName(t *testing.T, st *Store, name string) Tunnel {
	t.Helper()
	all, err := st.ListTunnels()
	if err != nil {
		t.Fatalf("list tunnels: %v", err)
	}
	for _, tn := range all {
		if tn.Name == name {
			return tn
		}
	}
	t.Fatalf("tunnel %q not found", name)
	return Tunnel{}
}

func TestMigrateTunnelsMergesHTTPAndTCP(t *testing.T) {
	st, err := Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()
	if err := st.SetSetting("schema_version", "3"); err != nil {
		t.Fatalf("seed v2 schema version: %v", err)
	}

	bindPort := 2222
	insertV2Tunnel(t, st, "id-web1", "web1", "https", []string{"app.example.com"}, nil, "", "127.0.0.1:80", true, 1)
	insertV2Tunnel(t, st, "id-tls1", "tls1", "tcp", []string{"app.example.com"}, nil, "", "127.0.0.1:443", true, 2)
	insertV2Tunnel(t, st, "id-api", "api", "http", []string{"api.example.com"}, nil, "/v1", "127.0.0.1:9000", true, 3)
	insertV2Tunnel(t, st, "id-ssh", "ssh", "port", nil, &bindPort, "", "127.0.0.1:22", true, 4)
	// A second plain record on the same domain competes (different upstream):
	// it is kept but disabled and its domains released.
	insertV2Tunnel(t, st, "id-web2", "web2", "https", []string{"app.example.com"}, nil, "", "127.0.0.1:81", true, 5)

	logs, err := st.MigrateTunnels()
	if err != nil {
		t.Fatalf("migrate: %v", err)
	}
	all := make([]string, 0, len(logs))
	for _, m := range logs {
		all = append(all, m.Message)
	}
	joined := strings.Join(all, "\n")
	for _, want := range []string{
		"tunnel web1 migrated: site -> domain",
		"mode=tcp -> domain tls_upstream=127.0.0.1:443",
		"tunnel api migrated: site -> domain",
		"路径分流（path_prefix=/v1）已移除",
		"tunnel ssh migrated: mode=port -> port",
		"tunnel web2 removed",
	} {
		if !strings.Contains(joined, want) {
			t.Fatalf("migration log missing %q:\n%s", want, joined)
		}
	}

	web1 := tunnelByName(t, st, "web1")
	if web1.Kind != TunnelKindDomain || web1.Domain == nil {
		t.Fatalf("web1 = %+v, want a domain", web1)
	}
	if web1.Domain.Upstream != "127.0.0.1:80" || web1.Domain.TLSUpstream != "127.0.0.1:443" {
		t.Fatalf("web1 domain = %+v, want plain 80 + tls passthrough 443", web1.Domain)
	}
	if web1.Mode != "" || web1.Local != "" || web1.PathPrefix != "" {
		t.Fatalf("v2 columns must be cleared: %+v", web1)
	}
	for _, tn := range mustList(t, st) {
		if tn.Name == "tls1" {
			t.Fatalf("merged tcp row must be removed: %+v", tn)
		}
	}

	api := tunnelByName(t, st, "api")
	if api.Domain == nil || api.Domain.Upstream != "127.0.0.1:9000" {
		t.Fatalf("api domain = %+v", api.Domain)
	}

	ssh := tunnelByName(t, st, "ssh")
	if ssh.Kind != TunnelKindPort || ssh.Upstream != "127.0.0.1:22" || ssh.BindPort == nil || *ssh.BindPort != 2222 {
		t.Fatalf("ssh = %+v", ssh)
	}
	if ssh.Proto != "tcp" {
		t.Fatalf("ssh proto = %q, want tcp", ssh.Proto)
	}

	for _, tn := range mustList(t, st) {
		if tn.Name == "web2" {
			t.Fatalf("conflicting duplicate must be removed: %+v", tn)
		}
	}

	version, ok, err := st.GetSetting("schema_version")
	if err != nil || !ok || version != strconv.Itoa(TunnelModelSchemaVersion) {
		t.Fatalf("schema_version = %q ok=%v err=%v", version, ok, err)
	}

	// Second start: the version gate makes the migration a no-op.
	logs, err = st.MigrateTunnels()
	if err != nil {
		t.Fatalf("second migrate: %v", err)
	}
	if len(logs) != 0 {
		t.Fatalf("second migration must not run again: %+v", logs)
	}
}

func TestMigrateTunnelsMergesWhenTCPComesFirst(t *testing.T) {
	st, err := Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()

	insertV2Tunnel(t, st, "id-tls", "tls", "tcp", []string{"dual.example.com"}, nil, "", "127.0.0.1:443", true, 1)
	insertV2Tunnel(t, st, "id-web", "web", "https", []string{"dual.example.com"}, nil, "", "127.0.0.1:80", true, 2)

	if _, err := st.MigrateTunnels(); err != nil {
		t.Fatalf("migrate: %v", err)
	}
	domain := tunnelByName(t, st, "tls")
	if domain.Kind != TunnelKindDomain || domain.Domain == nil {
		t.Fatalf("tcp-first merge = %+v", domain)
	}
	if domain.Domain.Upstream != "127.0.0.1:80" || domain.Domain.TLSUpstream != "127.0.0.1:443" {
		t.Fatalf("merged domain = %+v", domain.Domain)
	}
	if len(mustList(t, st)) != 1 {
		t.Fatalf("merge must leave exactly one row: %+v", mustList(t, st))
	}
}

func mustList(t *testing.T, st *Store) []Tunnel {
	t.Helper()
	all, err := st.ListTunnels()
	if err != nil {
		t.Fatalf("list tunnels: %v", err)
	}
	return all
}

// TestListTunnelsToleratesLegacyNullColumns covers databases created before
// proto/bind_addr existed: ALTER TABLE added them as nullable, so old rows scan
// as NULL. The migration must still read them.
func TestListTunnelsToleratesLegacyNullColumns(t *testing.T) {
	dataDir := t.TempDir()
	dbPath := dataDir + "/pierced.db"
	raw, err := sql.Open("sqlite", dbPath)
	if err != nil {
		t.Fatalf("open raw sqlite: %v", err)
	}
	_, err = raw.Exec(`
		CREATE TABLE tunnels (
			id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, client_id TEXT NOT NULL,
			mode TEXT NOT NULL, bind_port INTEGER, domains TEXT NOT NULL,
			path_prefix TEXT NOT NULL DEFAULT '', local TEXT NOT NULL,
			enabled INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
		INSERT INTO tunnels (id, name, client_id, mode, bind_port, domains, path_prefix, local, enabled, created_at, updated_at)
		VALUES ('id-web', 'web1', 'home', 'https', NULL, '["legacy.example.com"]', '', '127.0.0.1:80', 1, 1, 1);
	`)
	if err != nil {
		_ = raw.Close()
		t.Fatalf("seed legacy table: %v", err)
	}
	_ = raw.Close()

	st, err := Open(dataDir)
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()

	all, err := st.ListTunnels()
	if err != nil {
		t.Fatalf("list legacy tunnels: %v", err)
	}
	if len(all) != 1 || all[0].Proto != "" || all[0].Mode != "https" {
		t.Fatalf("legacy row = %+v", all)
	}
	if _, err := st.MigrateTunnels(); err != nil {
		t.Fatalf("migrate legacy row: %v", err)
	}
	web := tunnelByName(t, st, "web1")
	if web.Kind != TunnelKindDomain || web.Domain == nil || web.Domain.Upstream != "127.0.0.1:80" {
		t.Fatalf("migrated legacy domain = %+v", web)
	}
}

func TestMigrateTunnelsClearsLegacyPaths(t *testing.T) {
	st, err := Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()

	// A domain row from the previous model still carries a `paths` array.
	cfg := `{"domains":["legacy.example.com"],"upstream":"127.0.0.1:80","paths":[{"prefix":"/api","upstream":"127.0.0.1:8080"}]}`
	if _, err := st.db.Exec(
		`INSERT INTO tunnels (id, name, client_id, kind, domains, http_cfg, https_cfg, bind_port, bind_addr, proto, upstream, enabled, created_at, updated_at)
		 VALUES ('t-paths','legacy','home','domain','["legacy.example.com"]',?,'',NULL,'','','',1,1,1)`,
		cfg,
	); err != nil {
		t.Fatalf("seed domain with paths: %v", err)
	}

	logs, err := st.MigrateTunnels()
	if err != nil {
		t.Fatalf("migrate: %v", err)
	}
	if !strings.Contains(joinLogs(logs), "cleared legacy paths from 1 tunnel") {
		t.Fatalf("missing paths cleanup log: %+v", logs)
	}
	var raw string
	if err := st.db.QueryRow(`SELECT http_cfg FROM tunnels WHERE id='t-paths'`).Scan(&raw); err != nil {
		t.Fatalf("read back: %v", err)
	}
	if strings.Contains(raw, `"paths"`) {
		t.Fatalf("paths still persisted: %s", raw)
	}
	// Idempotent: a second run finds nothing to clear.
	logs, err = st.MigrateTunnels()
	if err != nil {
		t.Fatalf("second migrate: %v", err)
	}
	if strings.Contains(joinLogs(logs), "cleared legacy paths") {
		t.Fatalf("second run must not clear again: %+v", logs)
	}
}

func joinLogs(logs []TunnelMigration) string {
	out := make([]string, 0, len(logs))
	for _, m := range logs {
		out = append(out, m.Message)
	}
	return strings.Join(out, "\n")
}

func TestMigrateTunnelsRemovesDisabled(t *testing.T) {
	st, err := Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()
	if err := st.SetSetting("schema_version", strconv.Itoa(TunnelModelSchemaVersion)); err != nil {
		t.Fatalf("seed schema version: %v", err)
	}
	insert := func(id, name string, enabled int) {
		if _, err := st.db.Exec(
			`INSERT INTO tunnels (id,name,client_id,kind,domains,http_cfg,https_cfg,bind_port,bind_addr,proto,upstream,enabled,created_at,updated_at)
			 VALUES (?,?,'home','port','[]','','',NULL,'','tcp','127.0.0.1:22',?,1,1)`, id, name, enabled,
		); err != nil {
			t.Fatalf("insert %s: %v", name, err)
		}
	}
	insert("t-live", "live", 1)
	insert("t-stale", "stale", 0)

	logs, err := st.MigrateTunnels()
	if err != nil {
		t.Fatalf("migrate: %v", err)
	}
	joined := joinLogs(logs)
	if !strings.Contains(joined, "removed 1 disabled tunnel") || !strings.Contains(joined, "stale") {
		t.Fatalf("missing disabled-removal log: %s", joined)
	}
	for _, tn := range mustList(t, st) {
		if tn.Name == "stale" {
			t.Fatalf("disabled tunnel must be deleted: %+v", tn)
		}
	}
	if tunnelByName(t, st, "live").Kind != TunnelKindPort {
		t.Fatal("enabled tunnel must survive")
	}

	// Idempotent: nothing left to remove.
	logs, err = st.MigrateTunnels()
	if err != nil {
		t.Fatalf("second migrate: %v", err)
	}
	if strings.Contains(joinLogs(logs), "removed") {
		t.Fatalf("second run must not remove again: %+v", logs)
	}
}
