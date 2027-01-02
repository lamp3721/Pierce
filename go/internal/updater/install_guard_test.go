package updater

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func makeKindPackage(t *testing.T, kind, version, target string, files map[string][]byte) []byte {
	t.Helper()
	var buf bytes.Buffer
	gz := gzip.NewWriter(&buf)
	tw := tar.NewWriter(gz)
	manifest := `{"package":"pierce","kind":"` + kind + `","version":"` + version + `","target":"` + target + `","files":[`
	names := make([]string, 0, len(files))
	for name := range files {
		names = append(names, name)
	}
	for i, name := range names {
		if i > 0 {
			manifest += ","
		}
		manifest += `"` + name + `"`
	}
	manifest += `]}`
	write := func(name string, data []byte, mode int64) {
		if err := tw.WriteHeader(&tar.Header{Name: name, Mode: mode, Size: int64(len(data)), ModTime: time.Unix(1700000000, 0)}); err != nil {
			t.Fatalf("tar header %s: %v", name, err)
		}
		if _, err := tw.Write(data); err != nil {
			t.Fatalf("tar write %s: %v", name, err)
		}
	}
	write("manifest.json", []byte(manifest), 0o644)
	for name, data := range files {
		write(name, data, 0o755)
	}
	if err := tw.Close(); err != nil {
		t.Fatalf("tar close: %v", err)
	}
	if err := gz.Close(); err != nil {
		t.Fatalf("gzip close: %v", err)
	}
	return buf.Bytes()
}

func TestVerifyServerPackageKind(t *testing.T) {
	dir := t.TempDir()
	clientPkg := filepath.Join(dir, "client.tar.gz")
	if err := os.WriteFile(clientPkg, makeKindPackage(t, "client", "v3.5.0", "linux-x86_64",
		map[string][]byte{"pierce-client": []byte("client")}), 0o600); err != nil {
		t.Fatalf("write client package: %v", err)
	}
	err := verifyServerPackage(clientPkg)
	if err == nil || !strings.Contains(err.Error(), "client package cannot update the server") {
		t.Fatalf("verify client package = %v, want explicit kind refusal", err)
	}

	serverPkg := filepath.Join(dir, "server.tar.gz")
	if err := os.WriteFile(serverPkg, makeKindPackage(t, "server", "v3.5.0", "linux-x86_64",
		map[string][]byte{"pierce-server": []byte("server"), "pierced": []byte("self")}), 0o600); err != nil {
		t.Fatalf("write server package: %v", err)
	}
	if err := verifyServerPackage(serverPkg); err != nil {
		t.Fatalf("verify server package: %v", err)
	}

	noManifest := filepath.Join(dir, "bare.tar.gz")
	var buf bytes.Buffer
	gz := gzip.NewWriter(&buf)
	tw := tar.NewWriter(gz)
	if err := tw.WriteHeader(&tar.Header{Name: "pierce-server", Mode: 0o755, Size: 1}); err != nil {
		t.Fatal(err)
	}
	_, _ = tw.Write([]byte("x"))
	_ = tw.Close()
	_ = gz.Close()
	if err := os.WriteFile(noManifest, buf.Bytes(), 0o600); err != nil {
		t.Fatalf("write bare package: %v", err)
	}
	if err := verifyServerPackage(noManifest); err == nil || !strings.Contains(err.Error(), "manifest.json") {
		t.Fatalf("verify bare package = %v, want manifest error", err)
	}
}

func TestInstallAttemptRefusesClientPackageWithoutTouchingBinary(t *testing.T) {
	dir := t.TempDir()
	updateDir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	if err := os.WriteFile(binPath, []byte("old-binary"), 0o755); err != nil {
		t.Fatalf("write old binary: %v", err)
	}

	// A client package that also carries a pierce-server executable: without
	// the kind guard it would replace the server binary.
	data := makeKindPackage(t, "client", "v9.9.9", "linux-x86_64", map[string][]byte{
		"pierce-client": []byte("new-client"),
		"pierce-server": []byte("new-server"),
	})
	name := "pierce-client-v9.9.9-linux-x86_64.tar.gz"
	if err := os.WriteFile(filepath.Join(updateDir, name), data, 0o600); err != nil {
		t.Fatalf("write local package: %v", err)
	}
	sum := sha256.Sum256(data)
	asset := &Asset{Name: name, SHA256: hex.EncodeToString(sum[:]), Size: int64(len(data))}

	up := testUpdater(t, binPath, updateDir, &fakeSupervisor{})
	if _, _, _, err := up.installAttempt(context.Background(), "v9.9.9", asset, updateDir); err == nil {
		t.Fatal("installAttempt must refuse a client package")
	}
	got, err := os.ReadFile(binPath)
	if err != nil {
		t.Fatalf("read binary: %v", err)
	}
	if string(got) != "old-binary" {
		t.Fatalf("binary was modified despite wrong-kind package: %q", got)
	}
}
