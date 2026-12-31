package store

import (
	"fmt"
	"strconv"
	"strings"
)

// Settings keys stored in the settings table.
const (
	SettingGatewayListen      = "gateway_listen"
	SettingTunnelListen       = "tunnel_listen"
	SettingIngressEnabled     = "ingress_enabled"
	SettingIngressHTTPListen  = "ingress_http_listen"
	SettingIngressHTTPSListen = "ingress_https_listen"
	SettingPoolTarget         = "pool_target"
	SettingPoolLow            = "pool_low"
	SettingPoolMax            = "pool_max"
	SettingHTTPIdlePerTunnel  = "http_idle_per_tunnel"
	SettingPortRange          = "port_range"
	SettingHeartbeatSec       = "heartbeat_sec"
)

// RuntimeSettings are the data-plane settings editable from the console.
type RuntimeSettings struct {
	GatewayListen      string
	TunnelListen       string
	IngressEnabled     bool
	IngressHTTPListen  string
	IngressHTTPSListen string
	PoolTarget         int
	PoolLow            int
	PoolMax            int
	HTTPIdlePerTunnel  int
	PortRange          string
	HeartbeatSec       int
}

// AllSettings returns every key/value pair in the settings table.
func (s *Store) AllSettings() (map[string]string, error) {
	rows, err := s.db.Query(`SELECT key, value FROM settings`)
	if err != nil {
		return nil, fmt.Errorf("list settings: %w", err)
	}
	defer rows.Close()
	out := make(map[string]string)
	for rows.Next() {
		var k, v string
		if err := rows.Scan(&k, &v); err != nil {
			return nil, fmt.Errorf("scan setting: %w", err)
		}
		out[k] = v
	}
	return out, rows.Err()
}

// SaveSettings upserts the given key/value pairs in one transaction.
func (s *Store) SaveSettings(values map[string]string) error {
	if len(values) == 0 {
		return nil
	}
	tx, err := s.db.Begin()
	if err != nil {
		return fmt.Errorf("begin save settings: %w", err)
	}
	defer func() { _ = tx.Rollback() }()
	stmt, err := tx.Prepare(
		`INSERT INTO settings (key, value) VALUES (?, ?)
		 ON CONFLICT(key) DO UPDATE SET value = excluded.value`)
	if err != nil {
		return fmt.Errorf("prepare save settings: %w", err)
	}
	defer stmt.Close()
	for k, v := range values {
		if _, err := stmt.Exec(k, v); err != nil {
			return fmt.Errorf("save setting %q: %w", k, err)
		}
	}
	if err := tx.Commit(); err != nil {
		return fmt.Errorf("commit save settings: %w", err)
	}
	return nil
}

// EffectiveSettings resolves runtime settings with SQLite settings overriding
// the provided TOML defaults.
func (s *Store) EffectiveSettings(defaults RuntimeSettings) (RuntimeSettings, error) {
	vals, err := s.AllSettings()
	if err != nil {
		return defaults, err
	}
	out := defaults
	if v, ok := vals[SettingGatewayListen]; ok {
		out.GatewayListen = v
	}
	if v, ok := vals[SettingTunnelListen]; ok {
		out.TunnelListen = v
	}
	if v, ok := vals[SettingIngressEnabled]; ok {
		switch strings.ToLower(strings.TrimSpace(v)) {
		case "0", "false", "off", "no":
			out.IngressEnabled = false
		default:
			// "1", "true", empty or malformed all mean enabled (default true).
			out.IngressEnabled = true
		}
	}
	if v, ok := vals[SettingIngressHTTPListen]; ok {
		out.IngressHTTPListen = v
	}
	if v, ok := vals[SettingIngressHTTPSListen]; ok {
		out.IngressHTTPSListen = v
	}
	if v, ok := vals[SettingPortRange]; ok {
		out.PortRange = v
	}
	parseInt := func(key string, dst *int) error {
		v, ok := vals[key]
		if !ok {
			return nil
		}
		v = strings.TrimSpace(v)
		if v == "" {
			return nil
		}
		n, err := strconv.Atoi(v)
		if err != nil {
			return fmt.Errorf("invalid stored %s %q: %w", key, v, err)
		}
		*dst = n
		return nil
	}
	if err := parseInt(SettingPoolTarget, &out.PoolTarget); err != nil {
		return out, err
	}
	if err := parseInt(SettingPoolLow, &out.PoolLow); err != nil {
		return out, err
	}
	if err := parseInt(SettingPoolMax, &out.PoolMax); err != nil {
		return out, err
	}
	if err := parseInt(SettingHTTPIdlePerTunnel, &out.HTTPIdlePerTunnel); err != nil {
		return out, err
	}
	if err := parseInt(SettingHeartbeatSec, &out.HeartbeatSec); err != nil {
		return out, err
	}
	return out, nil
}
