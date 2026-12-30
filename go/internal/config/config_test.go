package config_test

import (
	"os"
	"path/filepath"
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
	t.Setenv("PIERCE_STREAM_WINDOW", "1048576")
	t.Setenv("PIERCE_TRANSPORT", "mux")
	t.Setenv("PIERCE_POOL_TARGET", "8")
	t.Setenv("PIERCE_POOL_LOW", "2")
	t.Setenv("PIERCE_POOL_MAX", "32")
	t.Setenv("PIERCE_HTTP_IDLE_PER_TUNNEL", "16")
	t.Setenv("PIERCE_PORT_RANGE", "10000-20000")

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
	if cfg.RustBin != "../rust/target/release/pierce-core" {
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
	if cfg.HeartbeatSec != 30 || cfg.StreamWindow != 1048576 {
		t.Fatalf("env numeric overrides = %d/%d", cfg.HeartbeatSec, cfg.StreamWindow)
	}
	if cfg.Transport != "mux" || cfg.PoolTarget != 8 || cfg.PoolLow != 2 || cfg.PoolMax != 32 || cfg.HTTPIdlePerTunnel != 16 {
		t.Fatalf("env transport/pool overrides = %q/%d/%d/%d/%d",
			cfg.Transport, cfg.PoolTarget, cfg.PoolLow, cfg.PoolMax, cfg.HTTPIdlePerTunnel)
	}
	if cfg.PortRange != "10000-20000" {
		t.Fatalf("env port_range override = %q", cfg.PortRange)
	}
}

func TestLoadMissingFileUsesDefaults(t *testing.T) {
	cfg, err := config.Load(filepath.Join(t.TempDir(), "missing.toml"))
	if err != nil {
		t.Fatalf("load missing: %v", err)
	}
	if cfg.Listen != "0.0.0.0:8080" || cfg.StreamWindow != 4194304 {
		t.Fatalf("unexpected defaults: %+v", cfg)
	}
	if cfg.Transport != "pool" || cfg.PoolTarget != 32 || cfg.PoolLow != 8 || cfg.PoolMax != 128 || cfg.HTTPIdlePerTunnel != 32 {
		t.Fatalf("unexpected pool defaults: %+v", cfg)
	}
	if cfg.PortRange != "" {
		t.Fatalf("default port_range = %q", cfg.PortRange)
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
