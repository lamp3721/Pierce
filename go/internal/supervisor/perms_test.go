package supervisor

import (
	"os"
	"path/filepath"
	"syscall"
	"testing"

	"pierce/pierced/internal/config"
	"pierce/pierced/internal/store"
)

// TestBuildConfigWritesPrivateCertKeyRegardlessOfUmask checks that the certs
// directory and the private key material stay owner-only with a permissive
// process umask (the key is what actually protects the TLS identity).
func TestBuildConfigWritesPrivateCertKeyRegardlessOfUmask(t *testing.T) {
	old := syscall.Umask(0)
	defer syscall.Umask(old)

	st, err := store.Open(t.TempDir())
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	defer func() { _ = st.Close() }()

	if err := st.CreateCert(store.Cert{
		ID: "cert1", Domain: "app.example.com",
		CertPEM: "CERT-PEM", KeyPEM: "KEY-PEM", CreatedAt: 1,
	}); err != nil {
		t.Fatalf("create cert: %v", err)
	}
	cfg := config.Default()
	cfg.DataDir = st.DataDir()
	if _, err := BuildConfig(st, cfg); err != nil {
		t.Fatalf("build config: %v", err)
	}

	certDir := filepath.Join(st.DataDir(), "certs")
	if got := modeOf(t, certDir); got != 0o700 {
		t.Fatalf("certs dir mode = %o, want 700", got)
	}
	if got := modeOf(t, filepath.Join(certDir, "cert1.key")); got != 0o600 {
		t.Fatalf("cert private key mode = %o, want 600", got)
	}
}

func modeOf(t *testing.T, path string) os.FileMode {
	t.Helper()
	info, err := os.Stat(path)
	if err != nil {
		t.Fatalf("stat %s: %v", path, err)
	}
	return info.Mode().Perm()
}
