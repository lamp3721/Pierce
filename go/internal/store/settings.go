package store

import (
	"fmt"
	"strconv"
	"strings"

	"pierce/pierced/internal/config"
)

// Settings keys stored in the settings table.
const (
	SettingTunnelListen      = "tunnel_listen"
	SettingPublicHTTPListen  = "public_http_listen"
	SettingPublicHTTPSListen = "public_https_listen"
	// SettingPublicListen is the legacy flat key; migrated once into the two
	// typed groups and deleted.
	SettingPublicListen      = "public_listen"
	SettingPoolTarget        = "pool_target"
	SettingPoolLow           = "pool_low"
	SettingPoolMax           = "pool_max"
	SettingHTTPIdlePerTunnel = "http_idle_per_tunnel"
	SettingPortRange         = "port_range"
	SettingHeartbeatSec      = "heartbeat_sec"
	// Self-hosted update sources; all three fall back to the TOML defaults.
	SettingUpdateDir     = "update_dir"
	SettingUpdateBaseURL = "update_base_url"
	SettingUpdateURL     = "update_url"
	// Runtime update policy (console-editable; store overrides TOML).
	SettingUpdateIntervalSec     = "update_interval_sec"
	SettingUpdateTimeoutSec      = "update_timeout_sec"
	SettingUpdateStallTimeoutSec = "update_stall_timeout_sec"
	SettingUpdateKeepBackups     = "update_keep_backups"
	SettingUpdateCheckInsecure   = "update_check_insecure"
)

// Removed pre-2.1 entry keys. They are only read to migrate into
// SettingTunnelListen/SettingPublicListen and are deleted afterwards.
const (
	legacySettingGatewayListen      = "gateway_listen"
	legacySettingIngressEnabled     = "ingress_enabled"
	legacySettingIngressHTTPListen  = "ingress_http_listen"
	legacySettingIngressHTTPSListen = "ingress_https_listen"
)

// RuntimeSettings are the data-plane settings editable from the console.
type RuntimeSettings struct {
	TunnelListen      []string
	PublicHTTPListen  []string
	PublicHTTPSListen []string
	PoolTarget        int
	PoolLow           int
	PoolMax           int
	HTTPIdlePerTunnel int
	PortRange         string
	HeartbeatSec      int
	// UpdateDir is the self-hosted release directory (absolute); empty
	// disables self-hosting.
	UpdateDir string
	// UpdateBaseURL is the public root used to build download URLs; empty
	// derives it from the current request.
	UpdateBaseURL string
	// UpdateURL is the release manifest used for server self-updates and for
	// client updates when no local package exists; empty disables it.
	UpdateURL string
	// Runtime update policy; store values override the TOML defaults.
	UpdateIntervalSec     int
	UpdateTimeoutSec      int
	UpdateStallTimeoutSec int
	UpdateKeepBackups     int
	UpdateCheckInsecure   bool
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

// DeleteSettings removes the given keys in one transaction.
func (s *Store) DeleteSettings(keys ...string) error {
	if len(keys) == 0 {
		return nil
	}
	tx, err := s.db.Begin()
	if err != nil {
		return fmt.Errorf("begin delete settings: %w", err)
	}
	defer func() { _ = tx.Rollback() }()
	stmt, err := tx.Prepare(`DELETE FROM settings WHERE key = ?`)
	if err != nil {
		return fmt.Errorf("prepare delete settings: %w", err)
	}
	defer stmt.Close()
	for _, k := range keys {
		if _, err := stmt.Exec(k); err != nil {
			return fmt.Errorf("delete setting %q: %w", k, err)
		}
	}
	if err := tx.Commit(); err != nil {
		return fmt.Errorf("commit delete settings: %w", err)
	}
	return nil
}

// JoinEntryList renders an entry list for storage (comma separated).
func JoinEntryList(list []string) string { return strings.Join(list, ",") }

// legacyEntrySettings reports whether vals still holds any removed pre-2.1
// entry key, and synthesizes the equivalent tunnel/public lists from them.
// The old tunnel_listen is intentionally abandoned: it becomes the new default
// (0.0.0.0:5000); gateway_listen and the ingress pair become public_listen.
// A lone `tunnel_listen` key is treated as new-style and left untouched.
func legacyEntrySettings(vals map[string]string) (tunnel, public []string, present bool, oldTunnel string) {
	gateway, hasGateway := vals[legacySettingGatewayListen]
	ingressEnabledRaw, hasIngressEnabled := vals[legacySettingIngressEnabled]
	ingressHTTP, hasIngressHTTP := vals[legacySettingIngressHTTPListen]
	ingressHTTPS, hasIngressHTTPS := vals[legacySettingIngressHTTPSListen]
	legacyTunnel, hasLegacyTunnel := vals[SettingTunnelListen]
	if !hasGateway && !hasIngressEnabled && !hasIngressHTTP && !hasIngressHTTPS {
		return nil, nil, false, ""
	}
	ingressEnabled := true
	if hasIngressEnabled {
		switch strings.ToLower(strings.TrimSpace(ingressEnabledRaw)) {
		case "0", "false", "off", "no":
			ingressEnabled = false
		}
	}
	tunnel, public = config.MergeLegacyEntry(legacyTunnel, gateway, ingressHTTP, ingressHTTPS, ingressEnabled)
	if hasLegacyTunnel {
		oldTunnel = legacyTunnel
	}
	return tunnel, public, true, oldTunnel
}

// legacySettingKeys are the removed keys dropped after migration. The old
// tunnel_listen shares the new key name, so it is overwritten (not deleted).
func legacySettingKeys() []string {
	return []string{
		legacySettingGatewayListen,
		legacySettingIngressEnabled,
		legacySettingIngressHTTPListen,
		legacySettingIngressHTTPSListen,
	}
}

// EffectiveSettings resolves runtime settings with SQLite settings overriding
// the provided TOML defaults. Stored pre-2.1 entry keys are migrated into
// tunnel_listen/public_listen once (idempotent) so existing deployments keep
// working.
func (s *Store) EffectiveSettings(defaults RuntimeSettings) (RuntimeSettings, error) {
	vals, err := s.AllSettings()
	if err != nil {
		return defaults, err
	}
	out := defaults
	_, hasTunnelKey := vals[SettingTunnelListen]
	_, hasHTTPKey := vals[SettingPublicHTTPListen]
	_, hasHTTPSKey := vals[SettingPublicHTTPSListen]
	_, hasLegacyPublic := vals[SettingPublicListen]
	if hasTunnelKey {
		out.TunnelListen = config.SplitEntryList(vals[SettingTunnelListen])
	}
	if hasHTTPKey {
		out.PublicHTTPListen = config.SplitEntryList(vals[SettingPublicHTTPListen])
	}
	if hasHTTPSKey {
		out.PublicHTTPSListen = config.SplitEntryList(vals[SettingPublicHTTPSListen])
	}
	// Legacy flat public_listen: split once into the typed groups, persist the
	// missing group(s), then drop the old key.
	if hasLegacyPublic {
		httpList, httpsList := config.SplitPublicAddresses(config.SplitEntryList(vals[SettingPublicListen]))
		updates := map[string]string{}
		if !hasHTTPKey {
			out.PublicHTTPListen = httpList
			updates[SettingPublicHTTPListen] = JoinEntryList(httpList)
		}
		if !hasHTTPSKey {
			out.PublicHTTPSListen = httpsList
			updates[SettingPublicHTTPSListen] = JoinEntryList(httpsList)
		}
		if len(updates) > 0 {
			if err := s.SaveSettings(updates); err != nil {
				return out, fmt.Errorf("migrate public_listen settings: %w", err)
			}
		}
		if err := s.DeleteSettings(SettingPublicListen); err != nil {
			return out, fmt.Errorf("drop legacy public_listen setting: %w", err)
		}
	}
	if tunnel, public, legacy, oldTunnel := legacyEntrySettings(vals); legacy {
		// Pre-2.1 rows: the stored tunnel_listen is abandoned for the new
		// 0.0.0.0:5000 default; gateway/ingress become public entries once.
		out.TunnelListen = tunnel
		updates := map[string]string{SettingTunnelListen: JoinEntryList(tunnel)}
		httpList, httpsList := config.SplitPublicAddresses(public)
		if !hasHTTPKey {
			out.PublicHTTPListen = httpList
			updates[SettingPublicHTTPListen] = JoinEntryList(httpList)
		}
		if !hasHTTPSKey {
			out.PublicHTTPSListen = httpsList
			updates[SettingPublicHTTPSListen] = JoinEntryList(httpsList)
		}
		if err := s.SaveSettings(updates); err != nil {
			return out, fmt.Errorf("migrate entry settings: %w", err)
		}
		if err := s.DeleteSettings(legacySettingKeys()...); err != nil {
			return out, fmt.Errorf("drop legacy entry settings: %w", err)
		}
		_ = oldTunnel
	}
	if v, ok := vals[SettingPortRange]; ok {
		out.PortRange = v
	}
	// A stored empty value is meaningful here: it disables the source instead
	// of falling back to the TOML default.
	stringVal := func(key string, dst *string) {
		if v, ok := vals[key]; ok {
			*dst = strings.TrimSpace(v)
		}
	}
	stringVal(SettingUpdateDir, &out.UpdateDir)
	stringVal(SettingUpdateBaseURL, &out.UpdateBaseURL)
	stringVal(SettingUpdateURL, &out.UpdateURL)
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
	if err := parseInt(SettingUpdateIntervalSec, &out.UpdateIntervalSec); err != nil {
		return out, err
	}
	if err := parseInt(SettingUpdateTimeoutSec, &out.UpdateTimeoutSec); err != nil {
		return out, err
	}
	if err := parseInt(SettingUpdateStallTimeoutSec, &out.UpdateStallTimeoutSec); err != nil {
		return out, err
	}
	if err := parseInt(SettingUpdateKeepBackups, &out.UpdateKeepBackups); err != nil {
		return out, err
	}
	if v, ok := vals[SettingUpdateCheckInsecure]; ok {
		b, err := strconv.ParseBool(strings.TrimSpace(v))
		if err != nil {
			return out, fmt.Errorf("invalid stored %s %q: %w", SettingUpdateCheckInsecure, v, err)
		}
		out.UpdateCheckInsecure = b
	}
	return out, nil
}
