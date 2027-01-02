package config_test

import (
	"bytes"
	"log/slog"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"pierce/pierced/internal/config"
)

func TestLoadDefaultsTomlAndEnvOverrides(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "pierced.toml")
	if err := os.WriteFile(path, []byte(`
listen        = "127.0.0.1:9999"
data_dir      = "/var/lib/pierce"
tunnel_listen = ["127.0.0.1:15000"]
public_listen = ["127.0.0.1:18091"]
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
	t.Setenv("PIERCE_ALLOW_PLAIN_TOKEN", "false")
	t.Setenv("PIERCE_TUNNEL_LISTEN", "127.0.0.1:16000")
	t.Setenv("PIERCE_PUBLIC_LISTEN", "127.0.0.1:18444,127.0.0.1:18445")
	t.Setenv("PIERCE_UPDATE_URL", "https://example.com/manifest.json")
	t.Setenv("PIERCE_UPDATE_INTERVAL_SEC", "120")
	t.Setenv("PIERCE_UPDATE_TIMEOUT_SEC", "90")
	t.Setenv("PIERCE_UPDATE_STALL_TIMEOUT_SEC", "45")
	t.Setenv("PIERCE_UPDATE_KEEP_BACKUPS", "2")
	t.Setenv("PIERCE_UPDATE_CHECK_INSECURE", "true")
	t.Setenv("PIERCE_UPDATE_DIR", "releases")
	t.Setenv("PIERCE_UPDATE_BASE_URL", "https://pierce.example.com/")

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
	if want := []string{"127.0.0.1:16000"}; !reflect.DeepEqual(cfg.TunnelListen, want) {
		t.Fatalf("env tunnel_listen = %v, want %v", cfg.TunnelListen, want)
	}
	if want := []string{"127.0.0.1:18444", "127.0.0.1:18445"}; !reflect.DeepEqual(cfg.PublicListen, want) {
		t.Fatalf("env public_listen = %v, want %v", cfg.PublicListen, want)
	}
	if want := filepath.Join(dir, "pierce-server"); cfg.RustBin != want {
		t.Fatalf("rust_bin = %q, want %q (anchored to the config dir)", cfg.RustBin, want)
	}
	if cfg.AdminUser != "admin" || cfg.AdminPassword != "admin123" {
		t.Fatalf("default admin = %q/%q", cfg.AdminUser, cfg.AdminPassword)
	}
	if want := filepath.Join(dir, "web"); cfg.WebDir != want {
		t.Fatalf("web_dir = %q, want %q (anchored to the config dir)", cfg.WebDir, want)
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
	if cfg.AllowPlainToken {
		t.Fatalf("env allow_plain_token override = true, want false")
	}
	if want := filepath.Join(dir, "releases"); cfg.UpdateDir != want {
		t.Fatalf("update_dir = %q, want %q (anchored to the config dir)", cfg.UpdateDir, want)
	}
	if cfg.UpdateBaseURL != "https://pierce.example.com" {
		t.Fatalf("update_base_url = %q, want trailing slash trimmed", cfg.UpdateBaseURL)
	}
	if cfg.UpdateURL != "https://example.com/manifest.json" || cfg.UpdateIntervalSec != 120 ||
		cfg.UpdateTimeoutSec != 90 || cfg.UpdateStallTimeoutSec != 45 ||
		cfg.UpdateKeepBackups != 2 || !cfg.UpdateCheckInsecure {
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
	if want := []string{"0.0.0.0:5000"}; !reflect.DeepEqual(cfg.TunnelListen, want) {
		t.Fatalf("default tunnel_listen = %v, want %v", cfg.TunnelListen, want)
	}
	if want := []string{"0.0.0.0:80", "0.0.0.0:443"}; !reflect.DeepEqual(cfg.PublicListen, want) {
		t.Fatalf("default public_listen = %v, want %v", cfg.PublicListen, want)
	}
	for _, addr := range append(append([]string{}, cfg.TunnelListen...), cfg.PublicListen...) {
		if strings.Contains(addr, ":8443") || strings.Contains(addr, ":7000") {
			t.Fatalf("default lists must not contain 8443/7000: %v", addr)
		}
	}
	if cfg.PoolTarget != 32 || cfg.PoolLow != 8 || cfg.PoolMax != 128 || cfg.HTTPIdlePerTunnel != 32 {
		t.Fatalf("unexpected pool defaults: %+v", cfg)
	}
	if cfg.PortRange != "" {
		t.Fatalf("default port_range = %q", cfg.PortRange)
	}
	if !cfg.AllowPlainToken {
		t.Fatalf("default allow_plain_token = false, want true")
	}
	if cfg.UpdateURL != config.DefaultUpdateURL || cfg.UpdateIntervalSec != 3600 ||
		cfg.UpdateTimeoutSec != 300 || cfg.UpdateStallTimeoutSec != 60 ||
		cfg.UpdateKeepBackups != 1 || cfg.UpdateCheckInsecure {
		t.Fatalf("unexpected update defaults: %+v", cfg)
	}
	if !strings.HasSuffix(cfg.UpdateDir, "update") {
		t.Fatalf("default update_dir = %q, want .../update", cfg.UpdateDir)
	}
	if cfg.UpdateBaseURL != "" {
		t.Fatalf("default update_base_url = %q, want empty (derived per request)", cfg.UpdateBaseURL)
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
	if _, err := config.Load(write("stall.toml", `update_stall_timeout_sec = 0`)); err == nil {
		t.Fatalf("update_stall_timeout_sec <= 0 must be rejected")
	}
	for _, body := range []string{
		`update_interval_sec = 86401`,
		`update_timeout_sec = 3601`,
		`update_stall_timeout_sec = 601`,
		`update_keep_backups = 11`,
	} {
		if _, err := config.Load(write("range.toml", body)); err == nil {
			t.Fatalf("%s must be rejected", body)
		}
	}
	cfg, err := config.Load(write("disabled.toml", `update_url = ""`))
	if err != nil {
		t.Fatalf("empty update_url should disable update: %v", err)
	}
	if cfg.UpdateURL != "" {
		t.Fatalf("update_url = %q, want empty", cfg.UpdateURL)
	}
}

func TestEntryListValidation(t *testing.T) {
	dir := t.TempDir()
	write := func(name, body string) string {
		p := filepath.Join(dir, name)
		if err := os.WriteFile(p, []byte(body), 0o644); err != nil {
			t.Fatalf("write config: %v", err)
		}
		return p
	}
	cases := map[string]string{
		"empty.toml":   `tunnel_listen = []`,
		"bad.toml":     `tunnel_listen = ["not-host-port"]`,
		"dup.toml":     `tunnel_listen = ["0.0.0.0:5000", "0.0.0.0:5000"]`,
		"cross.toml":   "tunnel_listen = [\"0.0.0.0:5000\"]\npublic_listen = [\"0.0.0.0:5000\"]",
		"console.toml": "listen = \"127.0.0.1:8080\"\ntunnel_listen = [\"127.0.0.1:8080\"]",
		"badport.toml": `tunnel_listen = ["0.0.0.0:99999"]`,
	}
	for name, body := range cases {
		if _, err := config.Load(write(name, body)); err == nil {
			t.Fatalf("%s must be rejected", name)
		}
	}
	// The public entry list may be empty (tunnel-only server).
	cfg, err := config.Load(write("tunnel-only.toml", "tunnel_listen = [\"127.0.0.1:15000\"]\npublic_listen = []"))
	if err != nil {
		t.Fatalf("tunnel-only server rejected: %v", err)
	}
	if len(cfg.PublicListen) != 0 {
		t.Fatalf("public_listen = %v, want empty", cfg.PublicListen)
	}
	// The v3.2 typed [public] table merges into one public_listen.
	cfg, err = config.Load(write("ok.toml", "tunnel_listen = [\"127.0.0.1:15000\"]\n[public]\nhttp = [\"127.0.0.1:18091\"]\nhttps = [\"127.0.0.1:18444\"]"))
	if err != nil {
		t.Fatalf("valid lists rejected: %v", err)
	}
	if want := []string{"127.0.0.1:15000"}; !reflect.DeepEqual(cfg.TunnelListen, want) {
		t.Fatalf("tunnel_listen = %v, want %v", cfg.TunnelListen, want)
	}
	if want := []string{"127.0.0.1:18091", "127.0.0.1:18444"}; !reflect.DeepEqual(cfg.PublicListen, want) {
		t.Fatalf("public_listen = %v, want %v", cfg.PublicListen, want)
	}
}

func TestLoadMigratesLegacyTomlKeys(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "legacy.toml")
	body := `
listen          = "127.0.0.1:8080"
gateway_listen  = "127.0.0.1:18443"
tunnel_listen   = "127.0.0.1:17000"
ingress_enabled      = true
ingress_http_listen  = "127.0.0.1:18091"
ingress_https_listen = "127.0.0.1:18444"
`
	if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
		t.Fatalf("write config: %v", err)
	}
	cfg, err := config.Load(path)
	if err != nil {
		t.Fatalf("load legacy: %v", err)
	}
	// Old tunnel_listen is abandoned for the new 5000 default.
	if want := []string{"0.0.0.0:5000"}; !reflect.DeepEqual(cfg.TunnelListen, want) {
		t.Fatalf("legacy tunnel_listen should fall back to 5000: %v", cfg.TunnelListen)
	}
	// gateway + ingress move into the single public_listen list.
	want := []string{"127.0.0.1:18443", "127.0.0.1:18091", "127.0.0.1:18444"}
	if !reflect.DeepEqual(cfg.PublicListen, want) {
		t.Fatalf("migrated public_listen = %v, want %v", cfg.PublicListen, want)
	}

	// ingress_enabled = false keeps 80/443 out of public_listen.
	offPath := filepath.Join(dir, "legacy-off.toml")
	off := `
gateway_listen  = "127.0.0.1:18443"
ingress_enabled = false
`
	if err := os.WriteFile(offPath, []byte(off), 0o644); err != nil {
		t.Fatalf("write config: %v", err)
	}
	cfg, err = config.Load(offPath)
	if err != nil {
		t.Fatalf("load legacy off: %v", err)
	}
	if want := []string{"127.0.0.1:18443"}; !reflect.DeepEqual(cfg.PublicListen, want) {
		t.Fatalf("ingress-disabled migration = %v, want %v", cfg.PublicListen, want)
	}

	// An explicit new-style list wins over the removed keys.
	bothPath := filepath.Join(dir, "both.toml")
	both := `
gateway_listen = "127.0.0.1:18443"
tunnel_listen  = ["127.0.0.1:19443"]
public_listen  = ["127.0.0.1:18444"]
`
	if err := os.WriteFile(bothPath, []byte(both), 0o644); err != nil {
		t.Fatalf("write config: %v", err)
	}
	cfg, err = config.Load(bothPath)
	if err != nil {
		t.Fatalf("load both: %v", err)
	}
	if want := []string{"127.0.0.1:19443"}; !reflect.DeepEqual(cfg.TunnelListen, want) {
		t.Fatalf("explicit tunnel_listen overwritten: %v", cfg.TunnelListen)
	}
	if want := []string{"127.0.0.1:18444"}; !reflect.DeepEqual(cfg.PublicListen, want) {
		t.Fatalf("explicit public_listen overwritten: %v", cfg.PublicListen)
	}
}

func TestLoadMigratesLegacyEnv(t *testing.T) {
	clearPierceEnv(t)
	t.Setenv("PIERCE_GATEWAY_LISTEN", "127.0.0.1:18443")
	t.Setenv("PIERCE_INGRESS_ENABLED", "false")
	cfg, err := config.Load(filepath.Join(t.TempDir(), "missing.toml"))
	if err != nil {
		t.Fatalf("load: %v", err)
	}
	if want := []string{"0.0.0.0:5000"}; !reflect.DeepEqual(cfg.TunnelListen, want) {
		t.Fatalf("env migrated tunnel_listen = %v, want %v", cfg.TunnelListen, want)
	}
	if want := []string{"127.0.0.1:18443"}; !reflect.DeepEqual(cfg.PublicListen, want) {
		t.Fatalf("env migrated public_listen = %v, want %v", cfg.PublicListen, want)
	}
}

func TestMergeLegacyEntry(t *testing.T) {
	tunnel, public := config.MergeLegacyEntry("0.0.0.0:7000", "0.0.0.0:8443", "0.0.0.0:80", "0.0.0.0:443", true)
	if want := []string{"0.0.0.0:5000"}; !reflect.DeepEqual(tunnel, want) {
		t.Fatalf("MergeLegacyEntry tunnel = %v, want %v", tunnel, want)
	}
	if want := []string{"0.0.0.0:8443", "0.0.0.0:80", "0.0.0.0:443"}; !reflect.DeepEqual(public, want) {
		t.Fatalf("MergeLegacyEntry public = %v, want %v", public, want)
	}
	_, public = config.MergeLegacyEntry("0.0.0.0:7000", "", "", "", false)
	if !reflect.DeepEqual(public, []string{"0.0.0.0:8443"}) {
		t.Fatalf("ingress-disabled legacy should keep only the gateway: %v", public)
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
	for _, want := range []string{"# pierced", "listen = ", "tunnel_listen = ", "public_listen = ", "allow_plain_token = ", "[update]", "url = ", "dir = ", "base_url = ", "interval_sec = ", "timeout_sec = ", "stall_timeout_sec = ", "keep_backups = ", "insecure = ", "rust_bin = ", "web_dir = ", "admin_user = ", "admin_password = "} {
		if !strings.Contains(text, want) {
			t.Fatalf("generated config missing %q:\n%s", want, text)
		}
	}
	for _, gone := range []string{"gateway_listen", "ingress_enabled", "ingress_http_listen", "ingress_https_listen", "entry_listen", "update_url = ", "update_dir = ", "update_base_url = ", "update_timeout_sec = "} {
		if strings.Contains(text, gone) {
			t.Fatalf("generated config must not contain removed key %q:\n%s", gone, text)
		}
	}

	cfg, err := config.Load(path)
	if err != nil {
		t.Fatalf("Load generated config: %v", err)
	}
	want := config.Default()
	cfgDir := filepath.Dir(path)
	want.DataDir = filepath.Join(cfgDir, "./data")
	want.RustBin = filepath.Join(cfgDir, "./pierce-server")
	want.WebDir = filepath.Join(cfgDir, "./web")
	want.UpdateDir = filepath.Join(cfgDir, "./update")
	if cfg.Listen != want.Listen || cfg.DataDir != want.DataDir || cfg.RustBin != want.RustBin ||
		!reflect.DeepEqual(cfg.TunnelListen, want.TunnelListen) ||
		!reflect.DeepEqual(cfg.PublicListen, want.PublicListen) ||
		cfg.AdminUser != want.AdminUser ||
		cfg.AdminPassword != want.AdminPassword || cfg.PoolTarget != want.PoolTarget ||
		cfg.PoolLow != want.PoolLow || cfg.PoolMax != want.PoolMax ||
		cfg.HTTPIdlePerTunnel != want.HTTPIdlePerTunnel || cfg.PortRange != want.PortRange ||
		cfg.HeartbeatSec != want.HeartbeatSec || cfg.AllowPlainToken != want.AllowPlainToken ||
		cfg.WebDir != want.WebDir ||
		cfg.UpdateURL != want.UpdateURL || cfg.UpdateIntervalSec != want.UpdateIntervalSec ||
		cfg.UpdateTimeoutSec != want.UpdateTimeoutSec || cfg.UpdateStallTimeoutSec != want.UpdateStallTimeoutSec ||
		cfg.UpdateKeepBackups != want.UpdateKeepBackups ||
		cfg.UpdateCheckInsecure != want.UpdateCheckInsecure || cfg.UpdateDir != want.UpdateDir ||
		cfg.UpdateBaseURL != want.UpdateBaseURL {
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
	t.Setenv("PIERCE_TUNNEL_LISTEN", "127.0.0.1:15000")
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
	if want := []string{"127.0.0.1:15000"}; !reflect.DeepEqual(cfg.TunnelListen, want) {
		t.Fatalf("tunnel_listen env override = %v, want %v", cfg.TunnelListen, want)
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

func writeConfigFile(t *testing.T, dir, name, body string) string {
	t.Helper()
	path := filepath.Join(dir, name)
	if err := os.WriteFile(path, []byte(body), 0o600); err != nil {
		t.Fatalf("write config %s: %v", name, err)
	}
	return path
}

func TestLoadUpdateTable(t *testing.T) {
	dir := t.TempDir()
	path := writeConfigFile(t, dir, "table.toml", `
[update]
url = "https://example.com/table.json"
dir = "packages"
base_url = "https://pierce.example.com/"
interval_sec = 120
timeout_sec = 30
stall_timeout_sec = 15
keep_backups = 2
insecure = true
`)
	cfg, err := config.Load(path)
	if err != nil {
		t.Fatalf("load [update] table: %v", err)
	}
	if cfg.UpdateURL != "https://example.com/table.json" ||
		cfg.UpdateDir != filepath.Join(dir, "packages") ||
		cfg.UpdateBaseURL != "https://pierce.example.com" ||
		cfg.UpdateIntervalSec != 120 || cfg.UpdateTimeoutSec != 30 ||
		cfg.UpdateStallTimeoutSec != 15 || cfg.UpdateKeepBackups != 2 ||
		!cfg.UpdateCheckInsecure {
		t.Fatalf("update table not applied: %+v", cfg)
	}
}

func TestLoadUpdateFlatKeysStillWork(t *testing.T) {
	dir := t.TempDir()
	path := writeConfigFile(t, dir, "flat.toml", `
update_url = "https://example.com/flat.json"
update_dir = "pkgs"
update_interval_sec = 90
update_timeout_sec = 20
update_stall_timeout_sec = 10
update_keep_backups = 3
update_check_insecure = true
`)
	cfg, err := config.Load(path)
	if err != nil {
		t.Fatalf("load flat update keys: %v", err)
	}
	if cfg.UpdateURL != "https://example.com/flat.json" ||
		cfg.UpdateDir != filepath.Join(dir, "pkgs") ||
		cfg.UpdateIntervalSec != 90 || cfg.UpdateTimeoutSec != 20 ||
		cfg.UpdateStallTimeoutSec != 10 || cfg.UpdateKeepBackups != 3 ||
		!cfg.UpdateCheckInsecure {
		t.Fatalf("flat update keys not applied: %+v", cfg)
	}
}

func TestLoadUpdateTableWinsOverFlatKeysAndWarns(t *testing.T) {
	dir := t.TempDir()
	path := writeConfigFile(t, dir, "both.toml", `
update_url = "https://example.com/flat.json"
update_interval_sec = 3600

[update]
url = "https://example.com/table.json"
interval_sec = 120
timeout_sec = 45
`)
	var logs bytes.Buffer
	old := slog.Default()
	slog.SetDefault(slog.New(slog.NewTextHandler(&logs, &slog.HandlerOptions{Level: slog.LevelWarn})))
	defer slog.SetDefault(old)

	cfg, err := config.Load(path)
	if err != nil {
		t.Fatalf("load mixed update config: %v", err)
	}
	if cfg.UpdateURL != "https://example.com/table.json" || cfg.UpdateIntervalSec != 120 || cfg.UpdateTimeoutSec != 45 {
		t.Fatalf("table must win over flat keys: %+v", cfg)
	}
	text := logs.String()
	for _, want := range []string{"update.url", "update_url", "update.interval_sec"} {
		if !strings.Contains(text, want) {
			t.Fatalf("migration warning missing %q: %s", want, text)
		}
	}
}

func TestLoadUpdateTableUnknownKeyRejected(t *testing.T) {
	dir := t.TempDir()
	path := writeConfigFile(t, dir, "unknown.toml", `
[update]
url = "https://example.com/a.json"
bogus = 1
`)
	_, err := config.Load(path)
	if err == nil {
		t.Fatal("[update] unknown key must be rejected")
	}
	for _, want := range []string{"unknown key", "bogus", "url", "dir", "stall_timeout_sec"} {
		if !strings.Contains(err.Error(), want) {
			t.Fatalf("error missing %q: %v", want, err)
		}
	}
}

func TestLoadPublicListenList(t *testing.T) {
	dir := t.TempDir()
	path := writeConfigFile(t, dir, "list.toml", `
public_listen = ["0.0.0.0:80", "0.0.0.0:443", "0.0.0.0:18443"]
`)
	cfg, err := config.Load(path)
	if err != nil {
		t.Fatalf("load public_listen: %v", err)
	}
	if want := []string{"0.0.0.0:80", "0.0.0.0:443", "0.0.0.0:18443"}; !reflect.DeepEqual(cfg.PublicListen, want) {
		t.Fatalf("public_listen = %v, want %v", cfg.PublicListen, want)
	}
}

func TestLoadPublicTableListenAlias(t *testing.T) {
	dir := t.TempDir()
	path := writeConfigFile(t, dir, "public-listen.toml", `
[public]
listen = ["0.0.0.0:18080", "0.0.0.0:18443"]
`)
	cfg, err := config.Load(path)
	if err != nil {
		t.Fatalf("load [public] listen: %v", err)
	}
	if want := []string{"0.0.0.0:18080", "0.0.0.0:18443"}; !reflect.DeepEqual(cfg.PublicListen, want) {
		t.Fatalf("public_listen = %v, want %v", cfg.PublicListen, want)
	}
}

func TestLoadPublicTypedGroupsMergeAndDedup(t *testing.T) {
	dir := t.TempDir()
	path := writeConfigFile(t, dir, "public.toml", `
[public]
http  = ["0.0.0.0:80", "0.0.0.0:18080"]
https = ["0.0.0.0:443", "0.0.0.0:18080", "0.0.0.0:18443"]
`)
	var logs bytes.Buffer
	old := slog.Default()
	slog.SetDefault(slog.New(slog.NewTextHandler(&logs, &slog.HandlerOptions{Level: slog.LevelWarn})))
	defer slog.SetDefault(old)

	cfg, err := config.Load(path)
	if err != nil {
		t.Fatalf("load [public] table: %v", err)
	}
	// Union of http then https, de-duplicated, order preserved; v3.3 has no
	// cross-group port conflict rule.
	want := []string{"0.0.0.0:80", "0.0.0.0:18080", "0.0.0.0:443", "0.0.0.0:18443"}
	if !reflect.DeepEqual(cfg.PublicListen, want) {
		t.Fatalf("public_listen = %v, want %v", cfg.PublicListen, want)
	}
	if !strings.Contains(logs.String(), "public_listen") {
		t.Fatalf("missing [public] merge warning: %s", logs.String())
	}
}

func TestLoadLegacyTypedPublicKeysMerge(t *testing.T) {
	dir := t.TempDir()
	path := writeConfigFile(t, dir, "typed.toml", `
public_listen = ["127.0.0.1:18091"]
public_http_listen  = ["127.0.0.1:18080"]
public_https_listen = ["127.0.0.1:18443"]
`)
	var logs bytes.Buffer
	old := slog.Default()
	slog.SetDefault(slog.New(slog.NewTextHandler(&logs, &slog.HandlerOptions{Level: slog.LevelWarn})))
	defer slog.SetDefault(old)

	cfg, err := config.Load(path)
	if err != nil {
		t.Fatalf("load legacy typed keys: %v", err)
	}
	want := []string{"127.0.0.1:18091", "127.0.0.1:18080", "127.0.0.1:18443"}
	if !reflect.DeepEqual(cfg.PublicListen, want) {
		t.Fatalf("public_listen = %v, want %v", cfg.PublicListen, want)
	}
	if !strings.Contains(logs.String(), "public_listen") {
		t.Fatalf("missing legacy typed-key warning: %s", logs.String())
	}
}

func TestLoadPublicTableUnknownKeyRejected(t *testing.T) {
	dir := t.TempDir()
	path := writeConfigFile(t, dir, "public-bad.toml", `
[public]
http = ["0.0.0.0:80"]
tls  = ["0.0.0.0:443"]
`)
	_, err := config.Load(path)
	if err == nil {
		t.Fatal("[public] unknown key must be rejected")
	}
	for _, want := range []string{"unknown key", "tls", "listen", "http", "https"} {
		if !strings.Contains(err.Error(), want) {
			t.Fatalf("error missing %q: %v", want, err)
		}
	}
}

func TestPublicTypedEnvMergesIntoPublicListen(t *testing.T) {
	clearPierceEnv(t)
	t.Setenv("PIERCE_PUBLIC_HTTP_LISTEN", "127.0.0.1:18080")
	t.Setenv("PIERCE_PUBLIC_HTTPS_LISTEN", "127.0.0.1:18443,127.0.0.1:18080")
	cfg, err := config.Load(filepath.Join(t.TempDir(), "missing.toml"))
	if err != nil {
		t.Fatalf("load: %v", err)
	}
	want := []string{"127.0.0.1:18080", "127.0.0.1:18443"}
	if !reflect.DeepEqual(cfg.PublicListen, want) {
		t.Fatalf("public_listen = %v, want %v", cfg.PublicListen, want)
	}

	// The canonical variable wins over the legacy typed pair.
	clearPierceEnv(t)
	t.Setenv("PIERCE_PUBLIC_LISTEN", "127.0.0.1:19090")
	t.Setenv("PIERCE_PUBLIC_HTTP_LISTEN", "127.0.0.1:18080")
	cfg, err = config.Load(filepath.Join(t.TempDir(), "missing.toml"))
	if err != nil {
		t.Fatalf("load canonical: %v", err)
	}
	if want := []string{"127.0.0.1:19090"}; !reflect.DeepEqual(cfg.PublicListen, want) {
		t.Fatalf("canonical public_listen = %v, want %v", cfg.PublicListen, want)
	}
}

func TestLoadAllowPlainToken(t *testing.T) {
	dir := t.TempDir()
	cfg, err := config.Load(writeConfigFile(t, dir, "off.toml", "allow_plain_token = false\n"))
	if err != nil {
		t.Fatalf("load allow_plain_token=false: %v", err)
	}
	if cfg.AllowPlainToken {
		t.Fatalf("allow_plain_token = true, want false")
	}

	// Absent from TOML keeps the compatible default (true).
	cfg, err = config.Load(writeConfigFile(t, dir, "absent.toml", ""))
	if err != nil {
		t.Fatalf("load default allow_plain_token: %v", err)
	}
	if !cfg.AllowPlainToken {
		t.Fatalf("default allow_plain_token = false, want true")
	}
}
