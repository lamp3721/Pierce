package config_test

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"pierce/pierced/internal/config"
)

func TestLoadDefaultsTomlAndEnvOverrides(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "pierced.toml")
	if err := os.WriteFile(path, []byte(`
listen         = "127.0.0.1:9999"
data_dir       = "/var/lib/pierce"
gateway_listen = "127.0.0.1:8443"
`), 0o644); err != nil {
		t.Fatalf("write config: %v", err)
	}
	t.Setenv("PIERCE_LISTEN", "127.0.0.1:7777")
	t.Setenv("PIERCE_HEARTBEAT_SEC", "30")
	t.Setenv("PIERCE_POOL_TARGET", "8")
	t.Setenv("PIERCE_POOL_LOW", "2")
	t.Setenv("PIERCE_POOL_MAX", "32")
	t.Setenv("PIERCE_HTTP_IDLE_PER_TUNNEL", "16")
	t.Setenv("PIERCE_PORT_RANGE", "10000-20000")
	t.Setenv("PIERCE_INGRESS_ENABLED", "false")
	t.Setenv("PIERCE_INGRESS_HTTP_LISTEN", "127.0.0.1:18091")
	t.Setenv("PIERCE_INGRESS_HTTPS_LISTEN", "127.0.0.1:18444")
	t.Setenv("PIERCE_UPDATE_URL", "https://example.com/manifest.json")
	t.Setenv("PIERCE_UPDATE_INTERVAL_SEC", "120")
	t.Setenv("PIERCE_UPDATE_TIMEOUT_SEC", "90")
	t.Setenv("PIERCE_UPDATE_KEEP_BACKUPS", "2")
	t.Setenv("PIERCE_UPDATE_CHECK_INSECURE", "true")

	cfg, err := config.Load(path)
	if err != nil {
		t.Fatalf("load: %v", err)
	}
	if cfg.Listen != "127.0.0.1:7777" {
		t.Fatalf("env override listen = %q", cfg.Listen)
	}
	if cfg.DataDir != "/var/lib/pierce" {
		t.Fatalf("toml data_dir = %q", cfg.DataDir)
	}
	if cfg.GatewayListen != "127.0.0.1:8443" {
		t.Fatalf("toml gateway_listen = %q", cfg.GatewayListen)
	}
	// Defaults for fields absent from TOML.
	if cfg.RustBin != "../rust/target/release/pierce-server" {
		t.Fatalf("default rust_bin = %q", cfg.RustBin)
	}
	if cfg.TunnelListen != "0.0.0.0:7000" {
		t.Fatalf("default tunnel_listen = %q", cfg.TunnelListen)
	}
	if cfg.AdminUser != "admin" || cfg.AdminPassword != "admin123" {
		t.Fatalf("default admin = %q/%q", cfg.AdminUser, cfg.AdminPassword)
	}
	if cfg.WebDir != "../web/dist" {
		t.Fatalf("default web_dir = %q", cfg.WebDir)
	}
	if cfg.HeartbeatSec != 30 {
		t.Fatalf("env heartbeat_sec override = %d", cfg.HeartbeatSec)
	}
	if cfg.PoolTarget != 8 || cfg.PoolLow != 2 || cfg.PoolMax != 32 || cfg.HTTPIdlePerTunnel != 16 {
		t.Fatalf("env pool overrides = %d/%d/%d/%d",
			cfg.PoolTarget, cfg.PoolLow, cfg.PoolMax, cfg.HTTPIdlePerTunnel)
	}
	if cfg.PortRange != "10000-20000" {
		t.Fatalf("env port_range override = %q", cfg.PortRange)
	}
	if cfg.IngressEnabled || cfg.IngressHTTPListen != "127.0.0.1:18091" || cfg.IngressHTTPSListen != "127.0.0.1:18444" {
		t.Fatalf("env ingress overrides = %v/%q/%q",
			cfg.IngressEnabled, cfg.IngressHTTPListen, cfg.IngressHTTPSListen)
	}
	if cfg.UpdateURL != "https://example.com/manifest.json" || cfg.UpdateIntervalSec != 120 ||
		cfg.UpdateTimeoutSec != 90 || cfg.UpdateKeepBackups != 2 || !cfg.UpdateCheckInsecure {
		t.Fatalf("env update overrides = %q/%d/%d/%d/%v",
			cfg.UpdateURL, cfg.UpdateIntervalSec, cfg.UpdateTimeoutSec, cfg.UpdateKeepBackups, cfg.UpdateCheckInsecure)
	}
}

func TestLoadMissingFileUsesDefaults(t *testing.T) {
	cfg, err := config.Load(filepath.Join(t.TempDir(), "missing.toml"))
	if err != nil {
		t.Fatalf("load missing: %v", err)
	}
	if cfg.Listen != "0.0.0.0:8080" {
		t.Fatalf("unexpected defaults: %+v", cfg)
	}
	if cfg.PoolTarget != 32 || cfg.PoolLow != 8 || cfg.PoolMax != 128 || cfg.HTTPIdlePerTunnel != 32 {
		t.Fatalf("unexpected pool defaults: %+v", cfg)
	}
	if cfg.PortRange != "" {
		t.Fatalf("default port_range = %q", cfg.PortRange)
	}
	if !cfg.IngressEnabled || cfg.IngressHTTPListen != "0.0.0.0:80" || cfg.IngressHTTPSListen != "0.0.0.0:443" {
		t.Fatalf("unexpected ingress defaults: %v/%q/%q",
			cfg.IngressEnabled, cfg.IngressHTTPListen, cfg.IngressHTTPSListen)
	}
	if cfg.UpdateURL != config.DefaultUpdateURL || cfg.UpdateIntervalSec != 3600 ||
		cfg.UpdateTimeoutSec != 300 || cfg.UpdateKeepBackups != 1 || cfg.UpdateCheckInsecure {
		t.Fatalf("unexpected update defaults: %+v", cfg)
	}
}

func TestUpdateConfigValidation(t *testing.T) {
	dir := t.TempDir()
	write := func(name, body string) string {
		p := filepath.Join(dir, name)
		if err := os.WriteFile(p, []byte(body), 0o644); err != nil {
			t.Fatalf("write config: %v", err)
		}
		return p
	}
	if _, err := config.Load(write("http.toml", `update_url = "http://example.com/manifest.json"`)); err == nil {
		t.Fatalf("http update_url must be rejected")
	}
	if _, err := config.Load(write("interval.toml", `update_interval_sec = 59`)); err == nil {
		t.Fatalf("update_interval_sec < 60 must be rejected")
	}
	if _, err := config.Load(write("timeout.toml", `update_timeout_sec = 0`)); err == nil {
		t.Fatalf("update_timeout_sec <= 0 must be rejected")
	}
	cfg, err := config.Load(write("disabled.toml", `update_url = ""`))
	if err != nil {
		t.Fatalf("empty update_url should disable update: %v", err)
	}
	if cfg.UpdateURL != "" {
		t.Fatalf("update_url = %q, want empty", cfg.UpdateURL)
	}
}

func TestResolveIngressAddrs(t *testing.T) {
	h, s := config.ResolveIngressAddrs(true, "", "")
	if h != "0.0.0.0:80" || s != "0.0.0.0:443" {
		t.Fatalf("enabled empty addrs = %q/%q", h, s)
	}
	h, s = config.ResolveIngressAddrs(true, "127.0.0.1:18091", "")
	if h != "127.0.0.1:18091" || s != "0.0.0.0:443" {
		t.Fatalf("enabled custom addrs = %q/%q", h, s)
	}
	h, s = config.ResolveIngressAddrs(false, "127.0.0.1:18091", "127.0.0.1:18444")
	if h != "" || s != "" {
		t.Fatalf("disabled addrs must be empty, got %q/%q", h, s)
	}
}

func TestEnsureFileCreatesCommentedDefaultConfig(t *testing.T) {
	clearPierceEnv(t)
	path := filepath.Join(t.TempDir(), "pierced.toml")
	created, err := config.EnsureFile(path)
	if err != nil {
		t.Fatalf("EnsureFile: %v", err)
	}
	if !created {
		t.Fatalf("EnsureFile created = false, want true")
	}
	fi, err := os.Stat(path)
	if err != nil {
		t.Fatalf("stat generated config: %v", err)
	}
	if mode := fi.Mode().Perm(); mode != 0o600 {
		t.Fatalf("generated config mode = %o, want 600", mode)
	}
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read generated config: %v", err)
	}
	text := string(data)
	for _, want := range []string{"# pierced", "listen = ", "ingress_enabled = ", "update_url = ", "rust_bin = ", "web_dir = ", "admin_user = ", "admin_password = "} {
		if !strings.Contains(text, want) {
			t.Fatalf("generated config missing %q:\n%s", want, text)
		}
	}

	cfg, err := config.Load(path)
	if err != nil {
		t.Fatalf("Load generated config: %v", err)
	}
	want := config.Default()
	if cfg.Listen != want.Listen || cfg.DataDir != want.DataDir || cfg.RustBin != want.RustBin ||
		cfg.GatewayListen != want.GatewayListen || cfg.TunnelListen != want.TunnelListen ||
		cfg.IngressEnabled != want.IngressEnabled || cfg.IngressHTTPListen != want.IngressHTTPListen ||
		cfg.IngressHTTPSListen != want.IngressHTTPSListen || cfg.AdminUser != want.AdminUser ||
		cfg.AdminPassword != want.AdminPassword || cfg.PoolTarget != want.PoolTarget ||
		cfg.PoolLow != want.PoolLow || cfg.PoolMax != want.PoolMax ||
		cfg.HTTPIdlePerTunnel != want.HTTPIdlePerTunnel || cfg.PortRange != want.PortRange ||
		cfg.HeartbeatSec != want.HeartbeatSec || cfg.WebDir != want.WebDir ||
		cfg.UpdateURL != want.UpdateURL || cfg.UpdateIntervalSec != want.UpdateIntervalSec ||
		cfg.UpdateTimeoutSec != want.UpdateTimeoutSec || cfg.UpdateKeepBackups != want.UpdateKeepBackups ||
		cfg.UpdateCheckInsecure != want.UpdateCheckInsecure {
		t.Fatalf("generated config does not match Default:\n got=%+v\nwant=%+v", cfg, want)
	}
}

func TestEnsureFileNeverOverwritesExisting(t *testing.T) {
	path := filepath.Join(t.TempDir(), "pierced.toml")
	custom := []byte("# custom\nlisten = \"127.0.0.1:19999\"\n")
	if err := os.WriteFile(path, custom, 0o600); err != nil {
		t.Fatalf("write custom config: %v", err)
	}
	created, err := config.EnsureFile(path)
	if err != nil {
		t.Fatalf("EnsureFile: %v", err)
	}
	if created {
		t.Fatalf("EnsureFile created = true for existing file")
	}
	got, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read custom config: %v", err)
	}
	if string(got) != string(custom) {
		t.Fatalf("existing config modified:\n got=%q\nwant=%q", got, custom)
	}
}

func TestEnsureFileCreatesParentDirs(t *testing.T) {
	clearPierceEnv(t)
	path := filepath.Join(t.TempDir(), "nested", "dir", "pierced.toml")
	created, err := config.EnsureFile(path)
	if err != nil {
		t.Fatalf("EnsureFile: %v", err)
	}
	if !created {
		t.Fatalf("EnsureFile created = false, want true")
	}
	if _, err := os.Stat(path); err != nil {
		t.Fatalf("generated config missing: %v", err)
	}
}

func TestEnsureFileEmptyPath(t *testing.T) {
	created, err := config.EnsureFile("")
	if err != nil {
		t.Fatalf("EnsureFile empty path: %v", err)
	}
	if created {
		t.Fatalf("EnsureFile empty path created = true, want false")
	}
}

func TestEnsureFileAppliesEnvOverrides(t *testing.T) {
	clearPierceEnv(t)
	t.Setenv("PIERCE_LISTEN", "127.0.0.1:18080")
	t.Setenv("PIERCE_UPDATE_URL", "")
	path := filepath.Join(t.TempDir(), "pierced.toml")
	created, err := config.EnsureFile(path)
	if err != nil {
		t.Fatalf("EnsureFile: %v", err)
	}
	if !created {
		t.Fatalf("EnsureFile created = false, want true")
	}
	cfg, err := config.Load(path)
	if err != nil {
		t.Fatalf("Load: %v", err)
	}
	if cfg.Listen != "127.0.0.1:18080" || cfg.UpdateURL != "" {
		t.Fatalf("env overrides not reflected: %+v", cfg)
	}
}

// clearPierceEnv removes any inherited PIERCE_* variables so generated defaults
// match config.Default() in these tests, then restores them afterwards.
func clearPierceEnv(t *testing.T) {
	t.Helper()
	for _, kv := range os.Environ() {
		key, _, ok := strings.Cut(kv, "=")
		if !ok || !strings.HasPrefix(key, "PIERCE_") {
			continue
		}
		old, had := os.LookupEnv(key)
		_ = os.Unsetenv(key)
		t.Cleanup(func() {
			if had {
				_ = os.Setenv(key, old)
			} else {
				_ = os.Unsetenv(key)
			}
		})
	}
}

func TestPortRangeAllows(t *testing.T) {
	if !config.PortRangeAllows("", 80) || !config.PortRangeAllows("  ", 80) {
		t.Fatalf("empty port_range must allow everything")
	}
	if !config.PortRangeAllows("10000-20000", 10000) || !config.PortRangeAllows("10000-20000", 20000) {
		t.Fatalf("range boundaries must be inclusive")
	}
	if config.PortRangeAllows("10000-20000", 9999) || config.PortRangeAllows("10000-20000", 20001) {
		t.Fatalf("out-of-range ports must be rejected")
	}
	if !config.PortRangeAllows("10000-10010,2222", 2222) {
		t.Fatalf("comma separated ranges must be supported")
	}
	if _, err := config.ParsePortRanges("bad"); err == nil {
		t.Fatalf("invalid port_range must fail")
	}
}
