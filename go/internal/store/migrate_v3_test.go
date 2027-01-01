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

func TestMigrateTunnelsToV3MergesHTTPAndTCP(t *testing.T) {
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
	// A second plain-terminating site on the same domain cannot merge: it is
	// kept but disabled with the domain released.
	insertV2Tunnel(t, st, "id-web2", "web2", "https", []string{"app.example.com"}, nil, "", "127.0.0.1:81", true, 5)

	logs, err := st.MigrateTunnelsToV3()
	if err != nil {
		t.Fatalf("migrate: %v", err)
	}
	if len(logs) == 0 {
		t.Fatal("migration produced no log lines")
	}
	joined := make([]string, 0, len(logs))
	for _, m := range logs {
		joined = append(joined, m.Message)
	}
	all := strings.Join(joined, "\n")
	for _, want := range []string{
		"tunnel web1 migrated: mode=https -> site(http+https/plain)",
		"tunnel tls1 merged into site web1: mode=tcp -> https/tls",
		"tunnel api migrated: mode=http -> site(http+https/plain)",
		"tunnel ssh migrated: mode=port -> port",
		"tunnel web2 disabled",
	} {
		if !strings.Contains(all, want) {
			t.Fatalf("migration log missing %q:\n%s", want, all)
		}
	}

	web1 := tunnelByName(t, st, "web1")
	if web1.Kind != TunnelKindSite || web1.HTTP == nil || web1.HTTPS == nil {
		t.Fatalf("web1 = %+v, want a site with both sides", web1)
	}
	if web1.HTTP.Upstream != "127.0.0.1:80" {
		t.Fatalf("web1 http upstream = %q", web1.HTTP.Upstream)
	}
	if web1.HTTPS.Upstream != "127.0.0.1:443" || web1.HTTPS.Backend != HTTPSBackendTLS {
		t.Fatalf("web1 https side = %+v, want tls passthrough from the tcp row", web1.HTTPS)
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
	if api.HTTP == nil || len(api.HTTP.Paths) != 1 || api.HTTP.Paths[0].Prefix != "/v1" ||
		api.HTTP.Paths[0].Upstream != "127.0.0.1:9000" {
		t.Fatalf("api http paths = %+v", api.HTTP)
	}
	if api.HTTPS == nil || api.HTTPS.Backend != HTTPSBackendPlain {
		t.Fatalf("api https side = %+v, want plain termination", api.HTTPS)
	}

	ssh := tunnelByName(t, st, "ssh")
	if ssh.Kind != TunnelKindPort || ssh.Upstream != "127.0.0.1:22" || ssh.BindPort == nil || *ssh.BindPort != 2222 {
		t.Fatalf("ssh = %+v", ssh)
	}
	if ssh.Proto != "tcp" {
		t.Fatalf("ssh proto = %q, want tcp", ssh.Proto)
	}

	web2 := tunnelByName(t, st, "web2")
	if web2.Enabled || len(web2.Domains) != 0 {
		t.Fatalf("unmergeable duplicate must be disabled with the domain released: %+v", web2)
	}

	version, ok, err := st.GetSetting("schema_version")
	if err != nil || !ok || version != strconv.Itoa(TunnelModelSchemaVersion) {
		t.Fatalf("schema_version = %q ok=%v err=%v", version, ok, err)
	}

	// Second start: the version gate makes the migration a no-op.
	logs, err = st.MigrateTunnelsToV3()
	if err != nil {
		t.Fatalf("second migrate: %v", err)
	}
	if len(logs) != 0 {
		t.Fatalf("second migration must not run again: %+v", logs)
	}
}

func TestMigrateTunnelsToV3MergesWhenTCPComesFirst(t *testing.T) {
	st, err := Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()

	insertV2Tunnel(t, st, "id-tls", "tls", "tcp", []string{"dual.example.com"}, nil, "", "127.0.0.1:443", true, 1)
	insertV2Tunnel(t, st, "id-web", "web", "https", []string{"dual.example.com"}, nil, "", "127.0.0.1:80", true, 2)

	logs, err := st.MigrateTunnelsToV3()
	if err != nil {
		t.Fatalf("migrate: %v", err)
	}
	if len(logs) != 2 {
		t.Fatalf("migration logs = %+v", logs)
	}
	site := tunnelByName(t, st, "tls")
	if site.Kind != TunnelKindSite || site.HTTP == nil || site.HTTPS == nil {
		t.Fatalf("tcp-first merge = %+v", site)
	}
	if site.HTTP.Upstream != "127.0.0.1:80" || site.HTTPS.Upstream != "127.0.0.1:443" ||
		site.HTTPS.Backend != HTTPSBackendTLS {
		t.Fatalf("merged site sides = http %+v https %+v", site.HTTP, site.HTTPS)
	}
	if len(mustList(t, st)) != 1 {
		t.Fatalf("merge must leave exactly one site: %+v", mustList(t, st))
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
	if _, err := st.MigrateTunnelsToV3(); err != nil {
		t.Fatalf("migrate legacy row: %v", err)
	}
	web := tunnelByName(t, st, "web1")
	if web.Kind != TunnelKindSite || web.HTTP == nil || web.HTTPS == nil {
		t.Fatalf("migrated legacy site = %+v", web)
	}
}
