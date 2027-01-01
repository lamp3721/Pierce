package updater

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestParseManifestDualVersions(t *testing.T) {
	m, err := ParseManifest([]byte(`{"schema":2,"server_version":"v9.0.0","client_version":"v7.0.0","url_base":"https://example.com/download/v9.0.0","targets":[{"id":"linux-x86_64"}]}`))
	if err != nil {
		t.Fatalf("ParseManifest schema 2: %v", err)
	}
	if m.ServerVersion != "v9.0.0" || m.ClientVersion != "v7.0.0" {
		t.Fatalf("schema 2 versions = %q/%q", m.ServerVersion, m.ClientVersion)
	}

	// Schema 1 keeps working: its single version fills both fields.
	m, err = ParseManifest([]byte(`{"schema":1,"version":"v1.2.3","url_base":"https://example.com/download/v1.2.3","targets":[{"id":"linux-x86_64"}]}`))
	if err != nil {
		t.Fatalf("ParseManifest schema 1: %v", err)
	}
	if m.ServerVersion != "v1.2.3" || m.ClientVersion != "v1.2.3" {
		t.Fatalf("schema 1 normalised versions = %q/%q", m.ServerVersion, m.ClientVersion)
	}

	// Schema 2 requires both versions.
	for _, body := range []string{
		`{"schema":2,"client_version":"v7.0.0","url_base":"https://example.com","targets":[{"id":"linux-x86_64"}]}`,
		`{"schema":2,"server_version":"v9.0.0","url_base":"https://example.com","targets":[{"id":"linux-x86_64"}]}`,
	} {
		if _, err := ParseManifest([]byte(body)); err == nil {
			t.Fatalf("schema 2 without both versions should fail: %s", body)
		}
	}

	// Unknown schemas are rejected.
	if _, err := ParseManifest([]byte(`{"schema":3,"server_version":"v9.0.0","client_version":"v7.0.0"}`)); err == nil || !strings.Contains(err.Error(), "unsupported manifest schema") {
		t.Fatalf("schema 3 err = %v", err)
	}
}

// TestParseManifestSchema1DualFields covers the backward-compatible envelope:
// schema 1 carrying both dedicated version fields next to `version`.
func TestParseManifestSchema1DualFields(t *testing.T) {
	base := `"published_at":"","min_supported":"","notes":"","url_base":"https://example.com/download/v9.0.0","targets":[{"id":"linux-x86_64"}]`

	// Dedicated fields win over `version` (which mirrors the server version).
	m, err := ParseManifest([]byte(`{"schema":1,"version":"v9.0.0","server_version":"v9.0.0","client_version":"v7.7.0",` + base + `}`))
	if err != nil {
		t.Fatalf("ParseManifest schema 1 dual fields: %v", err)
	}
	if m.ServerVersion != "v9.0.0" || m.ClientVersion != "v7.7.0" {
		t.Fatalf("schema 1 dual versions = %q/%q, want v9.0.0/v7.7.0", m.ServerVersion, m.ClientVersion)
	}

	// A dedicated server_version beats a stale `version`.
	m, err = ParseManifest([]byte(`{"schema":1,"version":"v1.0.0","server_version":"v9.0.0","client_version":"v7.7.0",` + base + `}`))
	if err != nil {
		t.Fatalf("ParseManifest stale version: %v", err)
	}
	if m.ServerVersion != "v9.0.0" || m.ClientVersion != "v7.7.0" {
		t.Fatalf("dedicated fields did not win: %q/%q", m.ServerVersion, m.ClientVersion)
	}

	// Missing `version` is fine as long as server_version is present.
	m, err = ParseManifest([]byte(`{"schema":1,"server_version":"v9.0.0",` + base + `}`))
	if err != nil {
		t.Fatalf("ParseManifest without version: %v", err)
	}
	if m.ServerVersion != "v9.0.0" || m.ClientVersion != "" {
		t.Fatalf("version-less schema 1 = %q/%q", m.ServerVersion, m.ClientVersion)
	}

	// Schema 1 with neither version nor server_version is still rejected.
	if _, err := ParseManifest([]byte(`{"schema":1,` + base + `}`)); err == nil {
		t.Fatalf("schema 1 without any version should fail")
	}
}

func TestLocalIndexKeepsIndependentVersions(t *testing.T) {
	dir := t.TempDir()
	// A release that bumps only the server: the client package stays behind.
	writeLocalPkg(t, dir, "pierce-server-v9.9.9-x86_64-unknown-linux-gnu.tar.gz", "srv")
	writeLocalPkg(t, dir, "pierce-client-v7.7.7-x86_64-unknown-linux-gnu.tar.gz", "cli")

	idx, err := ScanLocal(dir)
	if err != nil {
		t.Fatalf("ScanLocal: %v", err)
	}
	if idx.ServerVersion() != "v9.9.9" || idx.ClientVersion() != "v7.7.7" {
		t.Fatalf("index versions = %q/%q", idx.ServerVersion(), idx.ClientVersion())
	}
	if srv, ok := idx.Server("linux-x86_64"); !ok || srv.Version != "v9.9.9" {
		t.Fatalf("server asset = %+v ok=%v", srv, ok)
	}
	if cli, ok := idx.Client("linux-x86_64"); !ok || cli.Version != "v7.7.7" {
		t.Fatalf("client asset = %+v ok=%v", cli, ok)
	}

	m := idx.Manifest("https://pierce.example.com")
	if m.Schema != 2 || m.Version != "" || m.ServerVersion != "v9.9.9" ||
		m.ClientVersion != "v7.7.7" {
		t.Fatalf("manifest = %+v", m)
	}
	// The manifest must round-trip through the shared parser.
	data, err := json.Marshal(m)
	if err != nil {
		t.Fatalf("marshal manifest: %v", err)
	}
	if _, err := ParseManifest(data); err != nil {
		t.Fatalf("local manifest does not parse: %v", err)
	}
}

func TestLocalIndexServerOnlyLeavesClientVersionEmpty(t *testing.T) {
	dir := t.TempDir()
	writeLocalPkg(t, dir, "pierce-server-v9.9.9-x86_64-unknown-linux-gnu.tar.gz", "srv")
	idx, err := ScanLocal(dir)
	if err != nil {
		t.Fatalf("ScanLocal: %v", err)
	}
	if idx.ClientVersion() != "" {
		t.Fatalf("client version = %q, want empty", idx.ClientVersion())
	}
	if m := idx.Manifest(""); m.ClientVersion != "" || m.ServerVersion != "v9.9.9" {
		t.Fatalf("manifest = %+v", m)
	}
}

// TestCheckOnceComparesServerVersion proves the self-update only looks at
// server_version while reporting the (different) client_version.
func TestCheckOnceComparesServerVersion(t *testing.T) {
	newContent := []byte("#!/bin/sh\necho dual-version\n")
	pkg, sha, size := makeServerPackage(t, newContent, "v99.0.0", "linux-x86_64")
	serverName := "pierce-server-v99.0.0-linux-x86_64.tar.gz"
	clientName := "pierce-client-v77.0.0-linux-x86_64.tar.gz"
	clientBody := []byte("client-package")
	clientSum := sha256.Sum256(clientBody)
	rs := newReleaseServer(t, "v99.0.0", serverName, pkg)
	rs.setManifestJSON(Manifest{
		Schema: 2, ServerVersion: "v99.0.0", ClientVersion: "v77.0.0",
		URLBase: rs.urlBase(),
		Targets: []Target{{
			ID:     "linux-x86_64",
			Server: &Asset{Name: serverName, SHA256: sha, Size: size},
			Client: &Asset{Name: clientName, SHA256: hex.EncodeToString(clientSum[:]), Size: int64(len(clientBody))},
		}},
	})

	binPath := filepath.Join(t.TempDir(), "pierce-server")
	if err := os.WriteFile(binPath, []byte("old-binary"), 0o755); err != nil {
		t.Fatalf("write old binary: %v", err)
	}
	sup := &fakeSupervisor{}
	up := testUpdater(t, binPath, rs.manifestURL(), sup)

	up.CheckOnce(context.Background())

	st := up.Status()
	if st.State != StateUpdated || st.CurrentVersion != "v99.0.0" || st.LatestVersion != "v99.0.0" {
		t.Fatalf("server status = %+v, want updated to the server version", st)
	}
	if st.LatestClientVersion != "v77.0.0" {
		t.Fatalf("latest_client_version = %q, want v77.0.0", st.LatestClientVersion)
	}
	if got, _ := os.ReadFile(binPath); !bytes.Equal(got, newContent) {
		t.Fatalf("binary not replaced: %q", got)
	}

	// The client directive must carry the client version, not the tag.
	version, _, _, err := up.ClientAsset(context.Background(), "https://pierce.example.com")
	if err != nil {
		t.Fatalf("ClientAsset: %v", err)
	}
	if version != "v77.0.0" {
		t.Fatalf("client asset version = %q, want v77.0.0", version)
	}
}

// TestCheckOnceLocalDualVersions covers the self-hosted path: the local index
// supplies both the server version (update trigger) and the client version.
func TestCheckOnceLocalDualVersions(t *testing.T) {
	newContent := []byte("#!/bin/sh\necho local-dual\n")
	dir := t.TempDir()
	writeLocalServerPackage(t, dir, "v9.9.9", "x86_64-unknown-linux-gnu", newContent)
	writeLocalPkg(t, dir, "pierce-client-v7.7.7-x86_64-unknown-linux-gnu.tar.gz", "cli")

	binPath := filepath.Join(t.TempDir(), "pierce-server")
	if err := os.WriteFile(binPath, []byte("old-binary"), 0o755); err != nil {
		t.Fatalf("write old binary: %v", err)
	}
	sup := &fakeSupervisor{}
	up := testUpdater(t, binPath, "", sup)
	up.SetUpdateDir(dir)

	up.CheckOnce(context.Background())

	st := up.Status()
	if st.State != StateUpdated || st.CurrentVersion != "v9.9.9" || st.LatestVersion != "v9.9.9" {
		t.Fatalf("status = %+v, want updated to v9.9.9", st)
	}
	if st.LatestClientVersion != "v7.7.7" {
		t.Fatalf("latest_client_version = %q, want v7.7.7", st.LatestClientVersion)
	}
	if !strings.HasPrefix(st.CheckURL, "local:") {
		t.Fatalf("check_url = %q", st.CheckURL)
	}
}
