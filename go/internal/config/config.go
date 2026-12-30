// Package config loads pierced configuration from TOML and PIERCE_* environment
// variables. Contract: docs/contracts.md §5.
package config

import (
	"fmt"
	"os"
	"strconv"
	"strings"

	"github.com/BurntSushi/toml"
)

// Config is the pierced control-plane configuration (go/pierced.toml).
type Config struct {
	Listen            string `toml:"listen"`
	DataDir           string `toml:"data_dir"`
	RustBin           string `toml:"rust_bin"`
	GatewayListen     string `toml:"gateway_listen"`
	TunnelListen      string `toml:"tunnel_listen"`
	AdminUser         string `toml:"admin_user"`
	AdminPassword     string `toml:"admin_password"`
	Transport         string `toml:"transport"`
	PoolTarget        int    `toml:"pool_target"`
	PoolLow           int    `toml:"pool_low"`
	PoolMax           int    `toml:"pool_max"`
	HTTPIdlePerTunnel int    `toml:"http_idle_per_tunnel"`
	PortRange         string `toml:"port_range"`
	StreamWindow      int64  `toml:"stream_window"`
	HeartbeatSec      int    `toml:"heartbeat_sec"`
	WebDir            string `toml:"web_dir"`
}

// Default returns the contract defaults.
func Default() *Config {
	return &Config{
		Listen:            "0.0.0.0:8080",
		DataDir:           "./data",
		RustBin:           "../rust/target/release/pierce-core",
		GatewayListen:     "0.0.0.0:8443",
		TunnelListen:      "0.0.0.0:7000",
		AdminUser:         "admin",
		AdminPassword:     "admin123",
		Transport:         "pool",
		PoolTarget:        32,
		PoolLow:           8,
		PoolMax:           128,
		HTTPIdlePerTunnel: 32,
		PortRange:         "",
		StreamWindow:      4194304,
		HeartbeatSec:      15,
		WebDir:            "../web/dist",
	}
}

// Load reads TOML from path (missing file keeps defaults), then applies
// PIERCE_* environment overrides.
func Load(path string) (*Config, error) {
	cfg := Default()
	if path != "" {
		if _, err := os.Stat(path); err == nil {
			if _, err := toml.DecodeFile(path, cfg); err != nil {
				return nil, fmt.Errorf("parse config %s: %w", path, err)
			}
		} else if !os.IsNotExist(err) {
			return nil, fmt.Errorf("stat config %s: %w", path, err)
		}
	}
	if err := applyEnv(cfg); err != nil {
		return nil, err
	}
	cfg.Transport = strings.ToLower(strings.TrimSpace(cfg.Transport))
	if err := cfg.Validate(); err != nil {
		return nil, err
	}
	return cfg, nil
}

func applyEnv(cfg *Config) error {
	str := func(key string, dst *string) {
		if v, ok := os.LookupEnv(key); ok && v != "" {
			*dst = v
		}
	}
	int64Val := func(key string, dst *int64) error {
		if v, ok := os.LookupEnv(key); ok && strings.TrimSpace(v) != "" {
			n, err := strconv.ParseInt(strings.TrimSpace(v), 10, 64)
			if err != nil {
				return fmt.Errorf("invalid %s: %w", key, err)
			}
			*dst = n
		}
		return nil
	}
	intVal := func(key string, dst *int) error {
		if v, ok := os.LookupEnv(key); ok && strings.TrimSpace(v) != "" {
			n, err := strconv.Atoi(strings.TrimSpace(v))
			if err != nil {
				return fmt.Errorf("invalid %s: %w", key, err)
			}
			*dst = n
		}
		return nil
	}

	str("PIERCE_LISTEN", &cfg.Listen)
	str("PIERCE_DATA_DIR", &cfg.DataDir)
	str("PIERCE_RUST_BIN", &cfg.RustBin)
	str("PIERCE_GATEWAY_LISTEN", &cfg.GatewayListen)
	str("PIERCE_TUNNEL_LISTEN", &cfg.TunnelListen)
	str("PIERCE_ADMIN_USER", &cfg.AdminUser)
	str("PIERCE_ADMIN_PASSWORD", &cfg.AdminPassword)
	str("PIERCE_TRANSPORT", &cfg.Transport)
	str("PIERCE_PORT_RANGE", &cfg.PortRange)
	str("PIERCE_WEB_DIR", &cfg.WebDir)
	if err := intVal("PIERCE_POOL_TARGET", &cfg.PoolTarget); err != nil {
		return err
	}
	if err := intVal("PIERCE_POOL_LOW", &cfg.PoolLow); err != nil {
		return err
	}
	if err := intVal("PIERCE_POOL_MAX", &cfg.PoolMax); err != nil {
		return err
	}
	if err := intVal("PIERCE_HTTP_IDLE_PER_TUNNEL", &cfg.HTTPIdlePerTunnel); err != nil {
		return err
	}
	if err := int64Val("PIERCE_STREAM_WINDOW", &cfg.StreamWindow); err != nil {
		return err
	}
	if err := intVal("PIERCE_HEARTBEAT_SEC", &cfg.HeartbeatSec); err != nil {
		return err
	}
	return nil
}

// Validate checks the invariants required by the data plane.
func (c *Config) Validate() error {
	if c.Listen == "" {
		return fmt.Errorf("listen must not be empty")
	}
	if c.DataDir == "" {
		return fmt.Errorf("data_dir must not be empty")
	}
	if c.GatewayListen == "" {
		return fmt.Errorf("gateway_listen must not be empty")
	}
	if c.TunnelListen == "" {
		return fmt.Errorf("tunnel_listen must not be empty")
	}
	if c.Transport != "pool" && c.Transport != "mux" {
		return fmt.Errorf(`transport must be "pool" or "mux"`)
	}
	if c.PoolTarget <= 0 {
		return fmt.Errorf("pool_target must be > 0")
	}
	if c.PoolLow < 0 {
		return fmt.Errorf("pool_low must be >= 0")
	}
	if c.PoolMax <= 0 {
		return fmt.Errorf("pool_max must be > 0")
	}
	if c.PoolMax < c.PoolTarget {
		return fmt.Errorf("pool_max must be >= pool_target")
	}
	if c.HTTPIdlePerTunnel <= 0 {
		return fmt.Errorf("http_idle_per_tunnel must be > 0")
	}
	if strings.TrimSpace(c.PortRange) != "" {
		if _, err := ParsePortRanges(c.PortRange); err != nil {
			return fmt.Errorf("port_range: %w", err)
		}
	}
	if c.StreamWindow <= 0 {
		return fmt.Errorf("stream_window must be > 0")
	}
	if c.HeartbeatSec <= 0 {
		return fmt.Errorf("heartbeat_sec must be > 0")
	}
	if c.AdminUser == "" {
		return fmt.Errorf("admin_user must not be empty")
	}
	return nil
}
