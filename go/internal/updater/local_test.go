package updater

import (
	"os"
	"path/filepath"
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
	if m.Schema != 2 || m.ServerVersion != "v2.2.1" ||
		m.ClientVersion != "v2.2.1" || m.URLBase != "https://pierce.example.com/update" {
		t.Fatalf("manifest = %+v", m)
	}
	var x86, arm *Target
	for i := range m.Targets {
		switch m.Targets[i].ID {
		case "linux-x86_64":
			x86 = &m.Targets[i]
		case "linux-aarch64":
			arm = &m.Targets[i]
		}
	}
	if x86 == nil || x86.Server == nil || x86.Client == nil {
		t.Fatalf("x86_64 must carry both server and client: %+v", m.Targets)
	}
	if arm == nil || arm.Server != nil || arm.Client == nil {
		t.Fatalf("arm64 should only have the client: %+v", m.Targets)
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

func TestLocalIndexNeverEscapesUpdateDir(t *testing.T) {
	idx, err := ScanLocal(t.TempDir())
	if err != nil {
		t.Fatalf("ScanLocal: %v", err)
	}
	if !idx.Empty() {
		t.Fatalf("empty dir must yield an empty index")
	}
}

func TestCheckUpdateBaseReachable(t *testing.T) {
	unreachable := []string{
		"http://127.0.0.1:8080",
		"http://127.5.6.7:8080",
		"http://localhost:8080",
		"http://LOCALHOST.:8080",
		"http://app.localhost:8080",
		"http://0.0.0.0:8080",
		"http://[::1]:8080",
		"http://[::]:8080",
	}
	for _, base := range unreachable {
		if err := CheckUpdateBaseReachable(base); err == nil {
			t.Fatalf("base %q must be rejected", base)
		}
	}
	for _, base := range []string{"", "http://203.0.113.10:8080", "https://pierce.example.com"} {
		if err := CheckUpdateBaseReachable(base); err != nil {
			t.Fatalf("base %q should be reachable: %v", base, err)
		}
	}
}
