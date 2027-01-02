package updater

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func makeDualPackage(t *testing.T, serverContent, selfContent []byte, version, target string) ([]byte, string, int64) {
	t.Helper()
	return makeDualPackageWeb(t, serverContent, selfContent, version, target, nil)
}

func makeDualPackageWeb(t *testing.T, serverContent, selfContent []byte, version, target string, web map[string]string) ([]byte, string, int64) {
	t.Helper()
	var buf bytes.Buffer
	gz := gzip.NewWriter(&buf)
	tw := tar.NewWriter(gz)
	dir := "pierce-server-" + version + "-" + target
	manifest := fmt.Sprintf(`{"package":"pierce","kind":"server","version":%q,"target":%q,"files":["pierce-server","pierced"]}`, version, target)
	entries := []struct {
		name    string
		content []byte
	}{
		{dir + "/pierce-server", serverContent},
		{dir + "/pierced", selfContent},
		{dir + "/manifest.json", []byte(manifest)},
	}
	for name, content := range web {
		entries = append(entries, struct {
			name    string
			content []byte
		}{dir + "/web/" + name, []byte(content)})
	}
	for _, e := range entries {
		if err := tw.WriteHeader(&tar.Header{Name: e.name, Mode: 0o755, Size: int64(len(e.content))}); err != nil {
			t.Fatalf("tar header: %v", err)
		}
		if _, err := tw.Write(e.content); err != nil {
			t.Fatalf("tar write: %v", err)
		}
	}
	if err := tw.Close(); err != nil {
		t.Fatalf("tar close: %v", err)
	}
	if err := gz.Close(); err != nil {
		t.Fatalf("gzip close: %v", err)
	}
	data := buf.Bytes()
	sum := sha256.Sum256(data)
	return data, hex.EncodeToString(sum[:]), int64(len(data))
}

func writeLocalDualPackage(t *testing.T, dir, version, target string, serverContent, selfContent []byte) {
	t.Helper()
	pkg, _, _ := makeDualPackage(t, serverContent, selfContent, version, target)
	name := fmt.Sprintf("pierce-server-%s-%s.tar.gz", version, target)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatalf("mkdir update dir: %v", err)
	}
	if err := os.WriteFile(filepath.Join(dir, name), pkg, 0o644); err != nil {
		t.Fatalf("write package: %v", err)
	}
}

func newSelfUpdater(t *testing.T, binPath, selfPath, dataDir, updateDir string, keep int, exitCode *int) *Updater {
	t.Helper()
	return newSelfUpdaterWithWeb(t, binPath, selfPath, dataDir, updateDir, "", keep, exitCode)
}

func newSelfUpdaterWithWeb(t *testing.T, binPath, selfPath, dataDir, updateDir, webDir string, keep int, exitCode *int) *Updater {
	t.Helper()
	sup := &fakeSupervisor{}
	up := New(Options{
		KeepBackups:    keep,
		CurrentVersion: "v1.0.0",
		TargetID:       "linux-x86_64",
		BinaryPath:     binPath,
		SelfPath:       selfPath,
		DataDir:        dataDir,
		WebDir:         webDir,
		HealthTimeout:  time.Second,
		Supervisor:     sup,
		UpdateDir:      updateDir,
		ExitFunc: func(code int) {
			if exitCode != nil {
				*exitCode = code
			}
		},
		Logger: slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	return up
}

func TestSelfUpdateReplacesServerAndControlPlane(t *testing.T) {
	dir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	selfPath := filepath.Join(dir, "pierced")
	if err := os.WriteFile(binPath, []byte("old-server"), 0o755); err != nil {
		t.Fatalf("write old server: %v", err)
	}
	if err := os.WriteFile(selfPath, []byte("old-pierced"), 0o755); err != nil {
		t.Fatalf("write old pierced: %v", err)
	}
	dataDir := filepath.Join(dir, "data")
	updateDir := filepath.Join(dir, "update")
	writeLocalDualPackage(t, updateDir, "v2.0.0", "linux-x86_64", []byte("new-server"), []byte("new-pierced"))

	exitCode := -1
	up := newSelfUpdater(t, binPath, selfPath, dataDir, updateDir, 1, &exitCode)
	up.InstallLocal(context.Background())
	waitFor(t, "self-update restart", 2*time.Second, func() bool { return exitCode == ExitRestartForUpdate })

	st := up.Status()
	if st.State != StateUpdated || st.CurrentVersion != "v2.0.0" {
		t.Fatalf("status = %+v, want updated v2.0.0", st)
	}
	if exitCode != ExitRestartForUpdate {
		t.Fatalf("exit code = %d, want %d", exitCode, ExitRestartForUpdate)
	}
	if got, _ := os.ReadFile(binPath); string(got) != "new-server" {
		t.Fatalf("pierce-server = %q", got)
	}
	if got, _ := os.ReadFile(selfPath); string(got) != "new-pierced" {
		t.Fatalf("pierced = %q", got)
	}
	backup := selfPath + ".bak-v1.0.0"
	if got, err := os.ReadFile(backup); err != nil || string(got) != "old-pierced" {
		t.Fatalf("backup %s = %q err=%v", backup, got, err)
	}
	m, err := ReadMarker(MarkerPath(dataDir))
	if err != nil {
		t.Fatalf("read marker: %v", err)
	}
	if m == nil {
		t.Fatalf("update marker not written")
	}
	if m.State != MarkerStatePending || m.OldVersion != "v1.0.0" || m.NewVersion != "v2.0.0" || m.Backup != backup {
		t.Fatalf("marker = %+v", m)
	}
	info, err := os.Stat(MarkerPath(dataDir))
	if err != nil {
		t.Fatalf("stat marker: %v", err)
	}
	if info.Mode().Perm() != 0o600 {
		t.Fatalf("marker mode = %o, want 600", info.Mode().Perm())
	}
}

func TestSelfUpdateRotatesControlPlaneBackups(t *testing.T) {
	dir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	selfPath := filepath.Join(dir, "pierced")
	if err := os.WriteFile(binPath, []byte("old-server"), 0o755); err != nil {
		t.Fatalf("write old server: %v", err)
	}
	if err := os.WriteFile(selfPath, []byte("old-pierced"), 0o755); err != nil {
		t.Fatalf("write old pierced: %v", err)
	}
	oldBackup := selfPath + ".bak-v0.9.0"
	if err := os.WriteFile(oldBackup, []byte("ancient"), 0o755); err != nil {
		t.Fatalf("write old backup: %v", err)
	}
	past := time.Now().Add(-time.Hour)
	if err := os.Chtimes(oldBackup, past, past); err != nil {
		t.Fatalf("chtimes: %v", err)
	}
	dataDir := filepath.Join(dir, "data")
	updateDir := filepath.Join(dir, "update")
	writeLocalDualPackage(t, updateDir, "v2.0.0", "linux-x86_64", []byte("new-server"), []byte("new-pierced"))

	up := newSelfUpdater(t, binPath, selfPath, dataDir, updateDir, 1, nil)
	up.InstallLocal(context.Background())
	waitFor(t, "old control-plane backup pruned", 2*time.Second, func() bool {
		_, err := os.Stat(oldBackup)
		return os.IsNotExist(err)
	})

	if _, err := os.Stat(oldBackup); !os.IsNotExist(err) {
		t.Fatalf("old backup should have been pruned, err=%v", err)
	}
	if _, err := os.Stat(selfPath + ".bak-v1.0.0"); err != nil {
		t.Fatalf("new backup missing: %v", err)
	}
}

func TestSelfUpdateReadOnlyControlPlaneDir(t *testing.T) {
	dir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	if err := os.WriteFile(binPath, []byte("old-server"), 0o755); err != nil {
		t.Fatalf("write old server: %v", err)
	}
	// A regular file where the control-plane directory would be makes the
	// directory unwritable even for root.
	blocker := filepath.Join(dir, "readonly")
	if err := os.WriteFile(blocker, []byte("x"), 0o644); err != nil {
		t.Fatalf("write blocker: %v", err)
	}
	selfPath := filepath.Join(blocker, "pierced")
	dataDir := filepath.Join(dir, "data")
	updateDir := filepath.Join(dir, "update")
	writeLocalDualPackage(t, updateDir, "v2.0.0", "linux-x86_64", []byte("new-server"), []byte("new-pierced"))

	exitCode := -1
	up := newSelfUpdater(t, binPath, selfPath, dataDir, updateDir, 1, &exitCode)
	up.InstallLocal(context.Background())
	waitFor(t, "read-only note", 2*time.Second, func() bool {
		return strings.Contains(up.Status().Note, "控制面需重建镜像/手动替换")
	})

	st := up.Status()
	if st.State != StateUpdated || st.CurrentVersion != "v2.0.0" {
		t.Fatalf("status = %+v, want updated v2.0.0", st)
	}
	if !strings.Contains(st.Note, "控制面需重建镜像/手动替换") {
		t.Fatalf("note = %q, want read-only control-plane hint", st.Note)
	}
	if exitCode != -1 {
		t.Fatalf("exit code = %d, want no restart", exitCode)
	}
	if m, err := ReadMarker(MarkerPath(dataDir)); err != nil || m != nil {
		t.Fatalf("marker = %+v err=%v, want none", m, err)
	}
	if got, _ := os.ReadFile(binPath); string(got) != "new-server" {
		t.Fatalf("pierce-server = %q", got)
	}
}

func TestWatchUpdateMarkerHealthy(t *testing.T) {
	dir := t.TempDir()
	up := New(Options{
		CurrentVersion: "v2.0.0",
		TargetID:       "linux-x86_64",
		DataDir:        dir,
		Logger:         slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	path := MarkerPath(dir)
	if err := WriteMarker(path, &UpdateMarker{
		OldVersion: "v1.0.0", NewVersion: "v2.0.0", State: MarkerStateHealthy, At: time.Now().Unix(),
	}); err != nil {
		t.Fatalf("write marker: %v", err)
	}
	up.WatchUpdateMarker(context.Background())
	st := up.Status()
	if st.State != StateUpdated || st.LastUpdatedAt == 0 || st.LastError != "" {
		t.Fatalf("status = %+v, want updated with last_updated_at", st)
	}
	if _, err := os.Stat(path); !os.IsNotExist(err) {
		t.Fatalf("marker should be removed, err=%v", err)
	}
}

func TestWatchUpdateMarkerRolledBackSkipsRetry(t *testing.T) {
	dir := t.TempDir()
	dataDir := filepath.Join(dir, "data")
	updateDir := filepath.Join(dir, "update")
	writeLocalDualPackage(t, updateDir, "v2.0.0", "linux-x86_64", []byte("bad-server"), []byte("bad-pierced"))
	binPath := filepath.Join(dir, "pierce-server")
	selfPath := filepath.Join(dir, "pierced")
	if err := os.WriteFile(binPath, []byte("old-server"), 0o755); err != nil {
		t.Fatalf("write old server: %v", err)
	}
	if err := os.WriteFile(selfPath, []byte("old-pierced"), 0o755); err != nil {
		t.Fatalf("write old pierced: %v", err)
	}
	sup := &fakeSupervisor{}
	up := New(Options{
		KeepBackups:    1,
		CurrentVersion: "v1.0.0",
		TargetID:       "linux-x86_64",
		BinaryPath:     binPath,
		SelfPath:       selfPath,
		DataDir:        dataDir,
		HealthTimeout:  time.Second,
		Supervisor:     sup,
		UpdateDir:      updateDir,
		Logger:         slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	path := MarkerPath(dataDir)
	if err := WriteMarker(path, &UpdateMarker{
		OldVersion: "v1.0.0", NewVersion: "v2.0.0", State: MarkerStateRolledBack, Error: "boom", At: time.Now().Unix(),
	}); err != nil {
		t.Fatalf("write marker: %v", err)
	}
	up.WatchUpdateMarker(context.Background())
	st := up.Status()
	if st.State != StateRolledBack || st.LastError != "boom" {
		t.Fatalf("status = %+v, want rolled_back with error", st)
	}
	if _, err := os.Stat(path); !os.IsNotExist(err) {
		t.Fatalf("marker should be removed, err=%v", err)
	}
	if sup.Calls() != 0 {
		t.Fatalf("restart calls = %d, want 0", sup.Calls())
	}
	if got, _ := os.ReadFile(binPath); string(got) != "old-server" {
		t.Fatalf("pierce-server should stay old, got %q", got)
	}
}
