package config

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func writeFakeBinary(t *testing.T, path string) {
	t.Helper()
	if err := os.WriteFile(path, []byte("#!/bin/sh\n"), 0o755); err != nil {
		t.Fatalf("write fake binary %s: %v", path, err)
	}
}

func TestResolveRustBinRelativeUsesPiercedDir(t *testing.T) {
	exeDir := t.TempDir()
	writeFakeBinary(t, filepath.Join(exeDir, "pierce-server"))

	got, fellBack, err := resolveRustBin("./pierce-server", exeDir)
	if err != nil {
		t.Fatalf("resolve: %v", err)
	}
	if fellBack {
		t.Fatalf("relative path must not report a fallback")
	}
	if want := filepath.Join(exeDir, "pierce-server"); got != want {
		t.Fatalf("resolved = %q, want %q", got, want)
	}
}

func TestResolveRustBinAbsoluteExists(t *testing.T) {
	exeDir := t.TempDir()
	other := t.TempDir()
	abs := filepath.Join(other, "pierce-server")
	writeFakeBinary(t, abs)

	got, fellBack, err := resolveRustBin(abs, exeDir)
	if err != nil {
		t.Fatalf("resolve: %v", err)
	}
	if fellBack {
		t.Fatalf("existing absolute path must not fall back")
	}
	if got != abs {
		t.Fatalf("resolved = %q, want %q", got, abs)
	}
}

func TestResolveRustBinAbsoluteMissingFallsBackToPiercedDir(t *testing.T) {
	exeDir := t.TempDir()
	writeFakeBinary(t, filepath.Join(exeDir, "pierce-server"))

	// Mimics the production layout: an absolute path from a build tree that no
	// longer exists, with the binary shipped next to pierced.
	got, fellBack, err := resolveRustBin("/opt/rust/target/release/pierce-server", exeDir)
	if err != nil {
		t.Fatalf("resolve: %v", err)
	}
	if !fellBack {
		t.Fatalf("missing absolute path should report fellBack=true")
	}
	if want := filepath.Join(exeDir, "pierce-server"); got != want {
		t.Fatalf("resolved = %q, want %q", got, want)
	}
}

func TestResolveRustBinMissingEverywhere(t *testing.T) {
	exeDir := t.TempDir()
	configured := "/opt/does-not-exist/pierce-server"

	_, fellBack, err := resolveRustBin(configured, exeDir)
	if err == nil {
		t.Fatalf("resolve should fail when nothing exists")
	}
	if fellBack {
		t.Fatalf("failed resolve must not report a fallback")
	}
	attempt := filepath.Join(exeDir, "pierce-server")
	if !strings.Contains(err.Error(), configured) {
		t.Fatalf("error must name the configured value %q: %v", configured, err)
	}
	if !strings.Contains(err.Error(), attempt) {
		t.Fatalf("error must name the attempted directory path %q: %v", attempt, err)
	}
}

func TestDefaultRustBinIsLocal(t *testing.T) {
	got := Default().RustBin
	if got != "./pierce-server" {
		t.Fatalf("Default().RustBin = %q, want ./pierce-server", got)
	}
	if strings.Contains(got, "/opt/") || strings.Contains(got, "../rust/target") {
		t.Fatalf("default rust_bin must not point into a build tree or hardcoded dir: %q", got)
	}
}

func TestResolveRustBinEmptyUsesDefault(t *testing.T) {
	exeDir := t.TempDir()
	writeFakeBinary(t, filepath.Join(exeDir, "pierce-server"))
	got, _, err := resolveRustBin("   ", exeDir)
	if err != nil {
		t.Fatalf("resolve: %v", err)
	}
	if want := filepath.Join(exeDir, "pierce-server"); got != want {
		t.Fatalf("resolved = %q, want %q", got, want)
	}
}
