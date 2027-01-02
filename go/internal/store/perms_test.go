package store

import (
	"os"
	"path/filepath"
	"syscall"
	"testing"
)

// TestOpenUsesPrivateModesRegardlessOfUmask makes sure the data directory, the
// certs directory and the SQLite files are owner-only even when the process
// runs with a permissive umask.
func TestOpenUsesPrivateModesRegardlessOfUmask(t *testing.T) {
	old := syscall.Umask(0)
	defer syscall.Umask(old)

	root := t.TempDir()
	dataDir := filepath.Join(root, "data")
	// Pre-create the directory wide open: Open must tighten it, not just
	// honour the mode passed to MkdirAll.
	if err := os.MkdirAll(dataDir, 0o755); err != nil {
		t.Fatalf("pre-create data dir: %v", err)
	}
	if err := os.Chmod(dataDir, 0o755); err != nil {
		t.Fatalf("widen data dir: %v", err)
	}

	st, err := Open(dataDir)
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()

	// Force a WAL write so -wal/-shm exist on disk while the connection is open.
	if err := st.SetSetting("perm_probe", "1"); err != nil {
		t.Fatalf("write setting: %v", err)
	}

	if got := fileMode(t, dataDir); got != 0o700 {
		t.Fatalf("data_dir mode = %o, want 700", got)
	}
	if got := fileMode(t, filepath.Join(dataDir, "certs")); got != 0o700 {
		t.Fatalf("certs dir mode = %o, want 700", got)
	}
	dbPath := filepath.Join(dataDir, "pierced.db")
	if got := fileMode(t, dbPath); got != 0o600 {
		t.Fatalf("sqlite db mode = %o, want 600", got)
	}
	for _, suffix := range []string{"-wal", "-shm"} {
		path := dbPath + suffix
		if _, err := os.Stat(path); err != nil {
			// Side files are created lazily depending on the SQLite build; when
			// present they must be private.
			t.Logf("sqlite %s not present (skipped)", suffix)
			continue
		}
		if got := fileMode(t, path); got != 0o600 {
			t.Fatalf("sqlite %s mode = %o, want 600", suffix, got)
		}
		t.Logf("sqlite %s mode = 600", suffix)
	}
}

func fileMode(t *testing.T, path string) os.FileMode {
	t.Helper()
	info, err := os.Stat(path)
	if err != nil {
		t.Fatalf("stat %s: %v", path, err)
	}
	return info.Mode().Perm()
}
