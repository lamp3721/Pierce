package config

import (
	"os"
	"path/filepath"
	"testing"
)

func TestResolveConfigPath(t *testing.T) {
	exeDir := "/opt/pierce/app"
	cases := []struct{ in, want string }{
		{"", filepath.Join(exeDir, "pierced.toml")},
		{"pierced.toml", filepath.Join(exeDir, "pierced.toml")},
		{"conf/pierced.toml", filepath.Join(exeDir, "conf/pierced.toml")},
		{"/etc/pierce/pierced.toml", "/etc/pierce/pierced.toml"},
	}
	for _, c := range cases {
		if got := ResolveConfigPath(c.in, exeDir); got != c.want {
			t.Fatalf("ResolveConfigPath(%q) = %q, want %q", c.in, got, c.want)
		}
	}
}

func TestLoadAnchorsRelativePathsToConfigDir(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "pierced.toml")
	body := "data_dir = \"./data\"\nweb_dir = \"./web\"\nrust_bin = \"./pierce-server\"\n"
	if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
		t.Fatalf("write config: %v", err)
	}

	// The working directory must not matter: run from an unrelated place.
	t.Chdir(t.TempDir())

	cfg, err := Load(path)
	if err != nil {
		t.Fatalf("load: %v", err)
	}
	if want := filepath.Join(dir, "data"); cfg.DataDir != want {
		t.Fatalf("data_dir = %q, want %q", cfg.DataDir, want)
	}
	if want := filepath.Join(dir, "web"); cfg.WebDir != want {
		t.Fatalf("web_dir = %q, want %q", cfg.WebDir, want)
	}
	if want := filepath.Join(dir, "pierce-server"); cfg.RustBin != want {
		t.Fatalf("rust_bin = %q, want %q", cfg.RustBin, want)
	}
}

func TestLoadKeepsAbsolutePaths(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "pierced.toml")
	body := "data_dir = \"/var/lib/pierce\"\nweb_dir = \"/srv/pierce/web\"\nrust_bin = \"/usr/local/bin/pierce-server\"\n"
	if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
		t.Fatalf("write config: %v", err)
	}
	t.Chdir(t.TempDir())

	cfg, err := Load(path)
	if err != nil {
		t.Fatalf("load: %v", err)
	}
	if cfg.DataDir != "/var/lib/pierce" || cfg.WebDir != "/srv/pierce/web" ||
		cfg.RustBin != "/usr/local/bin/pierce-server" {
		t.Fatalf("absolute paths were rewritten: %+v", cfg)
	}
}

func TestLoadDefaultsStayInsideConfigDir(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "pierced.toml")
	if err := os.WriteFile(path, []byte("listen = \"127.0.0.1:18080\"\n"), 0o644); err != nil {
		t.Fatalf("write config: %v", err)
	}
	t.Chdir(t.TempDir())

	cfg, err := Load(path)
	if err != nil {
		t.Fatalf("load: %v", err)
	}
	for name, got := range map[string]string{
		"data_dir": cfg.DataDir,
		"web_dir":  cfg.WebDir,
		"rust_bin": cfg.RustBin,
	} {
		if filepath.Dir(got) != dir {
			t.Fatalf("%s = %q must stay inside the config dir %q", name, got, dir)
		}
	}
}
