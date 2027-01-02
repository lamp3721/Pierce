package updater

import (
	"bytes"
	"context"
	"errors"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func writePackageFile(t *testing.T, dir, name string, data []byte) {
	t.Helper()
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatalf("mkdir update dir: %v", err)
	}
	if err := os.WriteFile(filepath.Join(dir, name), data, 0o644); err != nil {
		t.Fatalf("write package: %v", err)
	}
}

func TestSelfUpdateInstallsWebResources(t *testing.T) {
	dir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	selfPath := filepath.Join(dir, "pierced")
	if err := os.WriteFile(binPath, []byte("old-server"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(selfPath, []byte("old-pierced"), 0o755); err != nil {
		t.Fatal(err)
	}
	dataDir := filepath.Join(dir, "data")
	updateDir := filepath.Join(dir, "update")
	webDir := filepath.Join(dir, "web")
	if err := os.MkdirAll(filepath.Join(webDir, "assets"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(webDir, "index.html"), []byte("old-index"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(webDir, "old.js"), []byte("old-js"), 0o644); err != nil {
		t.Fatal(err)
	}

	pkg, _, _ := makeDualPackageWeb(t, []byte("new-server"), []byte("new-pierced"), "v2.0.0", "linux-x86_64", map[string]string{
		"index.html":    "new-index",
		"assets/app.js": "new-app",
	})
	writePackageFile(t, updateDir, "pierce-server-v2.0.0-linux-x86_64.tar.gz", pkg)

	exitCode := -1
	up := newSelfUpdaterWithWeb(t, binPath, selfPath, dataDir, updateDir, webDir, 1, &exitCode)
	up.InstallLocal(context.Background())
	waitFor(t, "self-update restart", 2*time.Second, func() bool { return exitCode == ExitRestartForUpdate })

	if st := up.Status(); st.State != StateUpdated || st.CurrentVersion != "v2.0.0" {
		t.Fatalf("status = %+v, want updated v2.0.0", st)
	}
	if exitCode != ExitRestartForUpdate {
		t.Fatalf("exit code = %d, want %d", exitCode, ExitRestartForUpdate)
	}
	if got, _ := os.ReadFile(filepath.Join(webDir, "index.html")); string(got) != "new-index" {
		t.Fatalf("web index = %q, want new-index", got)
	}
	if got, _ := os.ReadFile(filepath.Join(webDir, "assets", "app.js")); string(got) != "new-app" {
		t.Fatalf("web asset = %q, want new-app", got)
	}
	if _, err := os.Stat(filepath.Join(webDir, "old.js")); !os.IsNotExist(err) {
		t.Fatalf("old web file must be gone after swap: %v", err)
	}
	backup := webDir + ".bak-v2.0.0"
	if got, _ := os.ReadFile(filepath.Join(backup, "index.html")); string(got) != "old-index" {
		t.Fatalf("web backup index = %q, want old-index", got)
	}
	m, err := ReadMarker(MarkerPath(dataDir))
	if err != nil || m == nil {
		t.Fatalf("read marker: %v m=%+v", err, m)
	}
	if m.WebBackup != backup {
		t.Fatalf("marker web_backup = %q, want %q", m.WebBackup, backup)
	}
}

func TestSelfUpdateWithoutWebKeepsWebDir(t *testing.T) {
	dir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	selfPath := filepath.Join(dir, "pierced")
	_ = os.WriteFile(binPath, []byte("old-server"), 0o755)
	_ = os.WriteFile(selfPath, []byte("old-pierced"), 0o755)
	dataDir := filepath.Join(dir, "data")
	updateDir := filepath.Join(dir, "update")
	webDir := filepath.Join(dir, "web")
	if err := os.MkdirAll(webDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(webDir, "index.html"), []byte("old-index"), 0o644); err != nil {
		t.Fatal(err)
	}

	pkg, _, _ := makeDualPackage(t, []byte("new-server"), []byte("new-pierced"), "v2.0.0", "linux-x86_64")
	writePackageFile(t, updateDir, "pierce-server-v2.0.0-linux-x86_64.tar.gz", pkg)

	exitCode := -1
	up := newSelfUpdaterWithWeb(t, binPath, selfPath, dataDir, updateDir, webDir, 1, &exitCode)
	up.InstallLocal(context.Background())
	waitFor(t, "self-update restart", 2*time.Second, func() bool { return exitCode == ExitRestartForUpdate })

	if st := up.Status(); st.State != StateUpdated || st.CurrentVersion != "v2.0.0" {
		t.Fatalf("status = %+v, want updated v2.0.0", st)
	}
	if got, _ := os.ReadFile(filepath.Join(webDir, "index.html")); string(got) != "old-index" {
		t.Fatalf("web must stay untouched when the package has no web/: %q", got)
	}
	if _, err := os.Stat(webDir + ".bak-v2.0.0"); !os.IsNotExist(err) {
		t.Fatalf("unexpected web backup: %v", err)
	}
	m, err := ReadMarker(MarkerPath(dataDir))
	if err != nil || m == nil {
		t.Fatalf("read marker: %v m=%+v", err, m)
	}
	if m.WebBackup != "" {
		t.Fatalf("marker web_backup = %q, want empty", m.WebBackup)
	}
}

func TestSelfUpdateMissingWebDirSkipsWeb(t *testing.T) {
	dir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	selfPath := filepath.Join(dir, "pierced")
	_ = os.WriteFile(binPath, []byte("old-server"), 0o755)
	_ = os.WriteFile(selfPath, []byte("old-pierced"), 0o755)
	dataDir := filepath.Join(dir, "data")
	updateDir := filepath.Join(dir, "update")
	webDir := filepath.Join(dir, "missing-web")

	pkg, _, _ := makeDualPackageWeb(t, []byte("new-server"), []byte("new-pierced"), "v2.0.0", "linux-x86_64", map[string]string{
		"index.html": "new-index",
	})
	writePackageFile(t, updateDir, "pierce-server-v2.0.0-linux-x86_64.tar.gz", pkg)

	exitCode := -1
	up := newSelfUpdaterWithWeb(t, binPath, selfPath, dataDir, updateDir, webDir, 1, &exitCode)
	var logs bytes.Buffer
	up.log = slog.New(slog.NewTextHandler(&logs, &slog.HandlerOptions{Level: slog.LevelWarn}))
	up.InstallLocal(context.Background())
	waitFor(t, "self-update restart", 2*time.Second, func() bool { return exitCode == ExitRestartForUpdate })

	if st := up.Status(); st.State != StateUpdated || st.CurrentVersion != "v2.0.0" {
		t.Fatalf("status = %+v, web skip must not block the binary update", st)
	}
	if !strings.Contains(logs.String(), "web resources not updated") {
		t.Fatalf("missing web skip warning: %s", logs.String())
	}
	if _, err := os.Stat(webDir); !os.IsNotExist(err) {
		t.Fatalf("missing web_dir must not be created: %v", err)
	}
	m, err := ReadMarker(MarkerPath(dataDir))
	if err != nil || m == nil {
		t.Fatalf("read marker: %v m=%+v", err, m)
	}
	if m.WebBackup != "" {
		t.Fatalf("marker web_backup = %q, want empty", m.WebBackup)
	}
}

func TestSelfUpdateWebWithoutIndexSkips(t *testing.T) {
	dir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	selfPath := filepath.Join(dir, "pierced")
	_ = os.WriteFile(binPath, []byte("old-server"), 0o755)
	_ = os.WriteFile(selfPath, []byte("old-pierced"), 0o755)
	dataDir := filepath.Join(dir, "data")
	updateDir := filepath.Join(dir, "update")
	webDir := filepath.Join(dir, "web")
	if err := os.MkdirAll(webDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(webDir, "index.html"), []byte("old-index"), 0o644); err != nil {
		t.Fatal(err)
	}

	pkg, _, _ := makeDualPackageWeb(t, []byte("new-server"), []byte("new-pierced"), "v2.0.0", "linux-x86_64", map[string]string{
		"assets/app.js": "new-app", // web/ present but no index.html
	})
	writePackageFile(t, updateDir, "pierce-server-v2.0.0-linux-x86_64.tar.gz", pkg)

	exitCode := -1
	up := newSelfUpdaterWithWeb(t, binPath, selfPath, dataDir, updateDir, webDir, 1, &exitCode)
	var logs bytes.Buffer
	up.log = slog.New(slog.NewTextHandler(&logs, &slog.HandlerOptions{Level: slog.LevelWarn}))
	up.InstallLocal(context.Background())
	waitFor(t, "self-update restart", 2*time.Second, func() bool { return exitCode == ExitRestartForUpdate })

	if st := up.Status(); st.State != StateUpdated || st.CurrentVersion != "v2.0.0" {
		t.Fatalf("status = %+v, missing index must not block binaries", st)
	}
	if !strings.Contains(logs.String(), "no index.html") {
		t.Fatalf("missing index warning absent: %s", logs.String())
	}
	if got, _ := os.ReadFile(filepath.Join(webDir, "index.html")); string(got) != "old-index" {
		t.Fatalf("web must stay untouched without index.html: %q", got)
	}
	if _, err := os.Stat(webDir + ".bak-v2.0.0"); !os.IsNotExist(err) {
		t.Fatalf("unexpected web backup: %v", err)
	}
}

func TestUpdaterRollbackRestoresWebBackup(t *testing.T) {
	dir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	selfPath := filepath.Join(dir, "pierced")
	_ = os.WriteFile(binPath, []byte("new-server"), 0o755)
	_ = os.WriteFile(selfPath, []byte("new-pierced"), 0o755)
	binBackup := binPath + ".bak"
	if err := os.WriteFile(binBackup, []byte("old-server"), 0o755); err != nil {
		t.Fatal(err)
	}
	webDir := filepath.Join(dir, "web")
	if err := os.MkdirAll(webDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(webDir, "index.html"), []byte("new-index"), 0o644); err != nil {
		t.Fatal(err)
	}
	webBackup := webDir + ".bak-v2.0.0"
	if err := os.MkdirAll(webBackup, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(webBackup, "index.html"), []byte("old-index"), 0o644); err != nil {
		t.Fatal(err)
	}

	up := newSelfUpdaterWithWeb(t, binPath, selfPath, filepath.Join(dir, "data"), "", webDir, 1, nil)
	if err := up.rollback(binBackup, "v2.0.0", "v1.0.0", errors.New("health check failed"), webBackup); err != nil {
		t.Fatalf("rollback: %v", err)
	}
	if got, _ := os.ReadFile(binPath); string(got) != "old-server" {
		t.Fatalf("binary = %q, want old-server", got)
	}
	if got, _ := os.ReadFile(filepath.Join(webDir, "index.html")); string(got) != "old-index" {
		t.Fatalf("web = %q, want old-index", got)
	}
	if _, err := os.Stat(webBackup); !os.IsNotExist(err) {
		t.Fatalf("web backup must be consumed: %v", err)
	}
}
