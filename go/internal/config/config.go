// Package config loads pierced configuration from TOML and PIERCE_* environment
// variables. Contract: docs/contracts.md §5.
package config

import (
	"fmt"
	"net"
	"net/url"
	"os"
	"strconv"
	"strings"

	"github.com/BurntSushi/toml"
)

// DefaultUpdateURL is the stable latest-release manifest endpoint.
const DefaultUpdateURL = "https://github.com/lamp3721/Pierce/releases/latest/download/manifest.json"

// Config is the pierced control-plane configuration (go/pierced.toml).
type Config struct {
	Listen              string `toml:"listen"`
	DataDir             string `toml:"data_dir"`
	RustBin             string `toml:"rust_bin"`
	GatewayListen       string `toml:"gateway_listen"`
	TunnelListen        string `toml:"tunnel_listen"`
	IngressEnabled      bool   `toml:"ingress_enabled"`
	IngressHTTPListen   string `toml:"ingress_http_listen"`
	IngressHTTPSListen  string `toml:"ingress_https_listen"`
	AdminUser           string `toml:"admin_user"`
	AdminPassword       string `toml:"admin_password"`
	PoolTarget          int    `toml:"pool_target"`
	PoolLow             int    `toml:"pool_low"`
	PoolMax             int    `toml:"pool_max"`
	HTTPIdlePerTunnel   int    `toml:"http_idle_per_tunnel"`
	PortRange           string `toml:"port_range"`
	HeartbeatSec        int    `toml:"heartbeat_sec"`
	WebDir              string `toml:"web_dir"`
	UpdateURL           string `toml:"update_url"`
	UpdateIntervalSec   int    `toml:"update_interval_sec"`
	UpdateTimeoutSec    int    `toml:"update_timeout_sec"`
	UpdateKeepBackups   int    `toml:"update_keep_backups"`
	UpdateCheckInsecure bool   `toml:"update_check_insecure"`
}

// Default returns the contract defaults.
func Default() *Config {
	return &Config{
		Listen:              "0.0.0.0:8080",
		DataDir:             "./data",
		RustBin:             "../rust/target/release/pierce-server",
		GatewayListen:       "0.0.0.0:8443",
		TunnelListen:        "0.0.0.0:7000",
		IngressEnabled:      true,
		IngressHTTPListen:   "0.0.0.0:80",
		IngressHTTPSListen:  "0.0.0.0:443",
		AdminUser:           "admin",
		AdminPassword:       "admin123",
		PoolTarget:          32,
		PoolLow:             8,
		PoolMax:             128,
		HTTPIdlePerTunnel:   32,
		PortRange:           "",
		HeartbeatSec:        15,
		WebDir:              "../web/dist",
		UpdateURL:           DefaultUpdateURL,
		UpdateIntervalSec:   3600,
		UpdateTimeoutSec:    300,
		UpdateKeepBackups:   1,
		UpdateCheckInsecure: false,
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
	cfg.UpdateURL = strings.TrimSpace(cfg.UpdateURL)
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
	boolVal := func(key string, dst *bool) error {
		if v, ok := os.LookupEnv(key); ok && strings.TrimSpace(v) != "" {
			b, err := strconv.ParseBool(strings.TrimSpace(v))
			if err != nil {
				return fmt.Errorf("invalid %s: %w", key, err)
			}
			*dst = b
		}
		return nil
	}

	str("PIERCE_LISTEN", &cfg.Listen)
	str("PIERCE_DATA_DIR", &cfg.DataDir)
	str("PIERCE_RUST_BIN", &cfg.RustBin)
	str("PIERCE_GATEWAY_LISTEN", &cfg.GatewayListen)
	str("PIERCE_TUNNEL_LISTEN", &cfg.TunnelListen)
	str("PIERCE_INGRESS_HTTP_LISTEN", &cfg.IngressHTTPListen)
	str("PIERCE_INGRESS_HTTPS_LISTEN", &cfg.IngressHTTPSListen)
	str("PIERCE_ADMIN_USER", &cfg.AdminUser)
	str("PIERCE_ADMIN_PASSWORD", &cfg.AdminPassword)
	str("PIERCE_PORT_RANGE", &cfg.PortRange)
	str("PIERCE_WEB_DIR", &cfg.WebDir)
	if v, ok := os.LookupEnv("PIERCE_UPDATE_URL"); ok {
		cfg.UpdateURL = strings.TrimSpace(v)
	}
	if err := boolVal("PIERCE_INGRESS_ENABLED", &cfg.IngressEnabled); err != nil {
		return err
	}
	if err := boolVal("PIERCE_UPDATE_CHECK_INSECURE", &cfg.UpdateCheckInsecure); err != nil {
		return err
	}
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
	if err := intVal("PIERCE_HEARTBEAT_SEC", &cfg.HeartbeatSec); err != nil {
		return err
	}
	if err := intVal("PIERCE_UPDATE_INTERVAL_SEC", &cfg.UpdateIntervalSec); err != nil {
		return err
	}
	if err := intVal("PIERCE_UPDATE_TIMEOUT_SEC", &cfg.UpdateTimeoutSec); err != nil {
		return err
	}
	if err := intVal("PIERCE_UPDATE_KEEP_BACKUPS", &cfg.UpdateKeepBackups); err != nil {
		return err
	}
	return nil
}

// validateOptionalListen accepts an empty address (listener disabled) or host:port.
func validateOptionalListen(field, addr string) error {
	addr = strings.TrimSpace(addr)
	if addr == "" {
		return nil
	}
	host, portStr, err := net.SplitHostPort(addr)
	if err != nil {
		return fmt.Errorf("%s must be in host:port format (or empty to disable)", field)
	}
	if strings.ContainsAny(host, " \t") {
		return fmt.Errorf("%s has an invalid host", field)
	}
	port, err := strconv.Atoi(portStr)
	if err != nil || port < 1 || port > 65535 {
		return fmt.Errorf("%s must have a port between 1 and 65535", field)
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
	if c.IngressEnabled {
		if err := validateOptionalListen("ingress_http_listen", c.IngressHTTPListen); err != nil {
			return err
		}
		if err := validateOptionalListen("ingress_https_listen", c.IngressHTTPSListen); err != nil {
			return err
		}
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
	if c.HeartbeatSec <= 0 {
		return fmt.Errorf("heartbeat_sec must be > 0")
	}
	if c.AdminUser == "" {
		return fmt.Errorf("admin_user must not be empty")
	}
	if c.UpdateIntervalSec < 60 {
		return fmt.Errorf("update_interval_sec must be >= 60")
	}
	if c.UpdateTimeoutSec <= 0 {
		return fmt.Errorf("update_timeout_sec must be > 0")
	}
	if c.UpdateKeepBackups < 0 {
		return fmt.Errorf("update_keep_backups must be >= 0")
	}
	if strings.TrimSpace(c.UpdateURL) != "" {
		u, err := url.Parse(strings.TrimSpace(c.UpdateURL))
		if err != nil || u.Scheme != "https" || u.Host == "" {
			return fmt.Errorf("update_url must be a valid https URL (or empty to disable)")
		}
	}
	return nil
}
