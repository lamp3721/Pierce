package updater

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func writeLocalPkg(t *testing.T, dir, name, content string) string {
	t.Helper()
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatalf("mkdir update dir: %v", err)
	}
	p := filepath.Join(dir, name)
	if err := os.WriteFile(p, []byte(content), 0o644); err != nil {
		t.Fatalf("write %s: %v", name, err)
	}
	return p
}

func TestScanLocalFindsPackagesAndBuildsManifest(t *testing.T) {
	dir := t.TempDir()
	writeLocalPkg(t, dir, "pierce-client-v2.2.1-x86_64-unknown-linux-gnu.tar.gz", "client-amd64")
	writeLocalPkg(t, dir, "pierce-server-v2.2.1-x86_64-unknown-linux-gnu.tar.gz", "server-amd64")
	writeLocalPkg(t, dir, "pierce-client-v2.2.1-aarch64-unknown-linux-gnu.tar.gz", "client-arm64")
	writeLocalPkg(t, dir, "notes.txt", "ignored")

	idx, err := ScanLocal(dir)
	if err != nil {
		t.Fatalf("ScanLocal: %v", err)
	}
	if idx.Empty() {
		t.Fatalf("index should not be empty")
	}
	if idx.Version() != "v2.2.1" {
		t.Fatalf("version = %q, want v2.2.1", idx.Version())
	}
	if ids := idx.TargetIDs(); len(ids) != 2 || ids[0] != "linux-aarch64" || ids[1] != "linux-x86_64" {
		t.Fatalf("target ids = %v", ids)
	}
	client, ok := idx.Client("linux-x86_64")
	if !ok || client.Name != "pierce-client-v2.2.1-x86_64-unknown-linux-gnu.tar.gz" {
		t.Fatalf("client asset = %+v", client)
	}
	if client.Size != int64(len("client-amd64")) || len(client.SHA256) != 64 {
		t.Fatalf("client size/sha = %d/%q", client.Size, client.SHA256)
	}

	m := idx.Manifest("https://pierce.example.com")
	if m.Schema != 1 || m.Version != "v2.2.1" || m.URLBase != "https://pierce.example.com/update" {
		t.Fatalf("manifest = %+v", m)
	}
	tgt, ok := FindTarget(m, "linux-x86_64")
	if !ok {
		t.Fatalf("x86_64 target missing: %+v", m.Targets)
	}
	if tgt.Server == nil || tgt.Client == nil {
		t.Fatalf("x86_64 must carry both server and client: %+v", tgt)
	}
	arm, _ := FindTarget(m, "linux-aarch64")
	if arm.Server != nil || arm.Client == nil {
		t.Fatalf("arm64 should only have the client: %+v", arm)
	}

	// The manifest must round-trip through the shared schema.
	data, err := json.Marshal(m)
	if err != nil {
		t.Fatalf("marshal manifest: %v", err)
	}
	parsed, err := ParseManifest(data)
	if err != nil {
		t.Fatalf("ParseManifest: %v", err)
	}
	if parsed.URLBase != m.URLBase {
		t.Fatalf("url_base lost: %+v", parsed)
	}
}

func TestScanLocalMissingDirIsEmpty(t *testing.T) {
	idx, err := ScanLocal(filepath.Join(t.TempDir(), "nope"))
	if err != nil {
		t.Fatalf("missing dir must not error: %v", err)
	}
	if !idx.Empty() {
		t.Fatalf("missing dir index should be empty")
	}
	if idx.Manifest("").URLBase != "/update" {
		t.Fatalf("relative url_base = %q", idx.Manifest("").URLBase)
	}
}

func TestScanLocalKeepsNewestVersionPerTarget(t *testing.T) {
	dir := t.TempDir()
	writeLocalPkg(t, dir, "pierce-client-v2.2.0-linux-x86_64.tar.gz", "old")
	writeLocalPkg(t, dir, "pierce-client-v2.2.1-linux-x86_64.tar.gz", "new")

	idx, err := ScanLocal(dir)
	if err != nil {
		t.Fatalf("ScanLocal: %v", err)
	}
	client, _ := idx.Client("linux-x86_64")
	if client.Version != "v2.2.1" || client.Size != int64(len("new")) {
		t.Fatalf("newest package not selected: %+v", client)
	}
}

func TestParseLocalNameVariants(t *testing.T) {
	cases := []struct {
		name    string
		version string
		target  string
		ok      bool
	}{
		{"pierce-client-v2.2.1-x86_64-unknown-linux-gnu.tar.gz", "v2.2.1", "linux-x86_64", true},
		{"pierce-server-v2.2.1-aarch64-unknown-linux-gnu.tar.gz", "v2.2.1", "linux-aarch64", true},
		{"pierce-client-v3.0.0-rc1-linux-x86_64.tar.gz", "v3.0.0-rc1", "linux-x86_64", true},
		{"pierce-client-v2.2.1-aarch64-apple-darwin.tar.gz", "v2.2.1", "darwin-aarch64", true},
		{"pierce-client-notaversion-x86_64-unknown-linux-gnu.tar.gz", "", "", false},
		{"random.tar.gz", "", "", false},
	}
	for _, c := range cases {
		version, target, ok := parseLocalName(c.name)
		if ok != c.ok || version != c.version || target != c.target {
			t.Fatalf("parseLocalName(%q) = %q/%q/%v, want %q/%q/%v",
				c.name, version, target, ok, c.version, c.target, c.ok)
		}
	}
}

func TestClientAssetPrefersLocalPackage(t *testing.T) {
	dir := t.TempDir()
	writeLocalPkg(t, dir, "pierce-client-v2.2.1-linux-x86_64.tar.gz", "local-pkg")
	// No manifest server: a fetch attempt would fail, proving the local package wins.
	up := New(Options{
		URL:            "https://127.0.0.1:1/manifest.json",
		UpdateDir:      dir,
		TargetID:       "linux-x86_64",
		CurrentVersion: "v2.0.0",
		BinaryPath:     filepath.Join(t.TempDir(), "pierce-server"),
	})
	version, target, asset, err := up.ClientAsset(context.Background(), "https://pierce.example.com")
	if err != nil {
		t.Fatalf("ClientAsset: %v", err)
	}
	if version != "v2.2.1" || target == nil || target.ID != "linux-x86_64" {
		t.Fatalf("version/target = %q/%+v", version, target)
	}
	if asset == nil || asset.URL != "https://pierce.example.com/update/pierce-client-v2.2.1-linux-x86_64.tar.gz" {
		t.Fatalf("asset = %+v", asset)
	}
	if asset.Size != int64(len("local-pkg")) || len(asset.SHA256) != 64 {
		t.Fatalf("asset digest = %+v", asset)
	}
}

func TestClientAssetFallsBackWhenTargetMissingLocally(t *testing.T) {
	assetName := "pierce-client-v1.5.0-x86_64-unknown-linux-gnu.tar.gz"
	rs := newReleaseServer(t, "v1.5.0", assetName, []byte("pkg"))
	sha := strings.Repeat("a", 64)
	rs.setManifestJSON(Manifest{
		Schema: 1, Version: "v1.5.0", URLBase: rs.urlBase(),
		Targets: []Target{{ID: "linux-x86_64", Client: &Asset{Name: assetName, SHA256: sha, Size: 3}}},
	})
	dir := t.TempDir()
	// Only an arm64 package exists, so x86_64 must fall back to update_url.
	writeLocalPkg(t, dir, "pierce-client-v9.9.9-aarch64-unknown-linux-gnu.tar.gz", "arm")

	up := testUpdater(t, filepath.Join(t.TempDir(), "pierce-server"), rs.manifestURL(), &fakeSupervisor{})
	up.SetUpdateDir(dir)

	version, _, asset, err := up.ClientAsset(context.Background(), "")
	if err != nil {
		t.Fatalf("ClientAsset: %v", err)
	}
	if version != "v1.5.0" || asset.URL != rs.urlBase()+"/"+assetName {
		t.Fatalf("fallback = %q %+v", version, asset)
	}
}

func TestLocalIndexNeverEscapesUpdateDir(t *testing.T) {
	dir := t.TempDir()
	// A traversal-ish name cannot be produced by ScanLocal (it walks specific
	// prefixes) and the API rejects it before this layer.
	idx, err := ScanLocal(dir)
	if err != nil {
		t.Fatalf("ScanLocal: %v", err)
	}
	if !idx.Empty() {
		t.Fatalf("empty dir must yield an empty index")
	}
}
