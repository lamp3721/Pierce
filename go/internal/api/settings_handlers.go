package api

import (
	"fmt"
	"net"
	"net/http"
	"strconv"
	"strings"

	"pierce/pierced/internal/config"
	"pierce/pierced/internal/store"
)

// SettingsDTO matches the contract Settings type.
type SettingsDTO struct {
	GatewayListen      string `json:"gateway_listen"`
	TunnelListen       string `json:"tunnel_listen"`
	IngressEnabled     bool   `json:"ingress_enabled"`
	IngressHTTPListen  string `json:"ingress_http_listen"`
	IngressHTTPSListen string `json:"ingress_https_listen"`
	PoolTarget         int    `json:"pool_target"`
	PoolLow            int    `json:"pool_low"`
	PoolMax            int    `json:"pool_max"`
	HTTPIdlePerTunnel  int    `json:"http_idle_per_tunnel"`
	PortRange          string `json:"port_range"`
	HeartbeatSec       int    `json:"heartbeat_sec"`
}

type settingsPatch struct {
	GatewayListen      *string `json:"gateway_listen"`
	TunnelListen       *string `json:"tunnel_listen"`
	IngressEnabled     *bool   `json:"ingress_enabled"`
	IngressHTTPListen  *string `json:"ingress_http_listen"`
	IngressHTTPSListen *string `json:"ingress_https_listen"`
	PoolTarget         *int    `json:"pool_target"`
	PoolLow            *int    `json:"pool_low"`
	PoolMax            *int    `json:"pool_max"`
	HTTPIdlePerTunnel  *int    `json:"http_idle_per_tunnel"`
	PortRange          *string `json:"port_range"`
	HeartbeatSec       *int    `json:"heartbeat_sec"`
}

func settingsDTO(rs store.RuntimeSettings) SettingsDTO {
	return SettingsDTO{
		GatewayListen:      rs.GatewayListen,
		TunnelListen:       rs.TunnelListen,
		IngressEnabled:     rs.IngressEnabled,
		IngressHTTPListen:  rs.IngressHTTPListen,
		IngressHTTPSListen: rs.IngressHTTPSListen,
		PoolTarget:         rs.PoolTarget,
		PoolLow:            rs.PoolLow,
		PoolMax:            rs.PoolMax,
		HTTPIdlePerTunnel:  rs.HTTPIdlePerTunnel,
		PortRange:          rs.PortRange,
		HeartbeatSec:       rs.HeartbeatSec,
	}
}

func (s *Server) settingsDefaults() store.RuntimeSettings {
	def := config.Default()
	cfg := def
	if s.cfg != nil {
		cfg = s.cfg
	}
	rs := store.RuntimeSettings{
		GatewayListen:      cfg.GatewayListen,
		TunnelListen:       cfg.TunnelListen,
		IngressEnabled:     cfg.IngressEnabled,
		IngressHTTPListen:  cfg.IngressHTTPListen,
		IngressHTTPSListen: cfg.IngressHTTPSListen,
		PoolTarget:         cfg.PoolTarget,
		PoolLow:            cfg.PoolLow,
		PoolMax:            cfg.PoolMax,
		HTTPIdlePerTunnel:  cfg.HTTPIdlePerTunnel,
		PortRange:          cfg.PortRange,
		HeartbeatSec:       cfg.HeartbeatSec,
	}
	if rs.GatewayListen == "" {
		rs.GatewayListen = def.GatewayListen
	}
	if rs.TunnelListen == "" {
		rs.TunnelListen = def.TunnelListen
	}
	if rs.IngressHTTPListen == "" {
		rs.IngressHTTPListen = def.IngressHTTPListen
	}
	if rs.IngressHTTPSListen == "" {
		rs.IngressHTTPSListen = def.IngressHTTPSListen
	}
	if rs.PoolTarget <= 0 {
		rs.PoolTarget = def.PoolTarget
	}
	if rs.PoolLow <= 0 {
		rs.PoolLow = def.PoolLow
	}
	if rs.PoolMax <= 0 {
		rs.PoolMax = def.PoolMax
	}
	if rs.HTTPIdlePerTunnel <= 0 {
		rs.HTTPIdlePerTunnel = def.HTTPIdlePerTunnel
	}
	if rs.HeartbeatSec <= 0 {
		rs.HeartbeatSec = def.HeartbeatSec
	}
	return rs
}

func (s *Server) effectiveSettings() (store.RuntimeSettings, error) {
	return s.store.EffectiveSettings(s.settingsDefaults())
}

func (s *Server) handleGetSettings(w http.ResponseWriter, _ *http.Request) {
	rs, err := s.effectiveSettings()
	if err != nil {
		s.log.Error("load settings failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to load settings")
		return
	}
	writeJSON(w, http.StatusOK, struct {
		Settings SettingsDTO `json:"settings"`
	}{Settings: settingsDTO(rs)})
}

func (s *Server) handlePutSettings(w http.ResponseWriter, r *http.Request) {
	var patch settingsPatch
	if err := decodeJSON(r, &patch); err != nil {
		writeError(w, http.StatusBadRequest, "invalid_request", "invalid JSON body")
		return
	}
	cur, err := s.effectiveSettings()
	if err != nil {
		s.log.Error("load settings failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to load settings")
		return
	}

	updates := make(map[string]string)
	if patch.GatewayListen != nil {
		cur.GatewayListen = strings.TrimSpace(*patch.GatewayListen)
		updates[store.SettingGatewayListen] = cur.GatewayListen
	}
	if patch.TunnelListen != nil {
		cur.TunnelListen = strings.TrimSpace(*patch.TunnelListen)
		updates[store.SettingTunnelListen] = cur.TunnelListen
	}
	if patch.IngressEnabled != nil {
		cur.IngressEnabled = *patch.IngressEnabled
		if cur.IngressEnabled {
			updates[store.SettingIngressEnabled] = "1"
		} else {
			updates[store.SettingIngressEnabled] = "0"
		}
	}
	if patch.IngressHTTPListen != nil {
		cur.IngressHTTPListen = strings.TrimSpace(*patch.IngressHTTPListen)
		updates[store.SettingIngressHTTPListen] = cur.IngressHTTPListen
	}
	if patch.IngressHTTPSListen != nil {
		cur.IngressHTTPSListen = strings.TrimSpace(*patch.IngressHTTPSListen)
		updates[store.SettingIngressHTTPSListen] = cur.IngressHTTPSListen
	}
	if patch.PoolTarget != nil {
		cur.PoolTarget = *patch.PoolTarget
		updates[store.SettingPoolTarget] = strconv.Itoa(cur.PoolTarget)
	}
	if patch.PoolLow != nil {
		cur.PoolLow = *patch.PoolLow
		updates[store.SettingPoolLow] = strconv.Itoa(cur.PoolLow)
	}
	if patch.PoolMax != nil {
		cur.PoolMax = *patch.PoolMax
		updates[store.SettingPoolMax] = strconv.Itoa(cur.PoolMax)
	}
	if patch.HTTPIdlePerTunnel != nil {
		cur.HTTPIdlePerTunnel = *patch.HTTPIdlePerTunnel
		updates[store.SettingHTTPIdlePerTunnel] = strconv.Itoa(cur.HTTPIdlePerTunnel)
	}
	if patch.PortRange != nil {
		cur.PortRange = strings.TrimSpace(*patch.PortRange)
		updates[store.SettingPortRange] = cur.PortRange
	}
	if patch.HeartbeatSec != nil {
		cur.HeartbeatSec = *patch.HeartbeatSec
		updates[store.SettingHeartbeatSec] = strconv.Itoa(cur.HeartbeatSec)
	}

	if err := validateRuntimeSettings(cur); err != nil {
		writeError(w, http.StatusBadRequest, "invalid_request", err.Error())
		return
	}
	if err := s.store.SaveSettings(updates); err != nil {
		s.log.Error("save settings failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to save settings")
		return
	}
	// Hot-apply the new settings to the rust data plane immediately.
	s.applyConfig()

	writeJSON(w, http.StatusOK, struct {
		Settings SettingsDTO `json:"settings"`
	}{Settings: settingsDTO(cur)})
}

func validateRuntimeSettings(rs store.RuntimeSettings) error {
	if err := validateListenAddr("gateway_listen", rs.GatewayListen); err != nil {
		return err
	}
	if err := validateListenAddr("tunnel_listen", rs.TunnelListen); err != nil {
		return err
	}
	if rs.IngressEnabled {
		if err := validateOptionalListenAddr("ingress_http_listen", rs.IngressHTTPListen); err != nil {
			return err
		}
		if err := validateOptionalListenAddr("ingress_https_listen", rs.IngressHTTPSListen); err != nil {
			return err
		}
	}
	if rs.PoolTarget <= 0 {
		return fmt.Errorf("pool_target must be > 0")
	}
	if rs.PoolLow <= 0 {
		return fmt.Errorf("pool_low must be > 0")
	}
	if rs.PoolMax <= 0 {
		return fmt.Errorf("pool_max must be > 0")
	}
	if rs.PoolMax < rs.PoolTarget {
		return fmt.Errorf("pool_max must be >= pool_target")
	}
	if rs.HTTPIdlePerTunnel <= 0 {
		return fmt.Errorf("http_idle_per_tunnel must be > 0")
	}
	if rs.HeartbeatSec <= 0 {
		return fmt.Errorf("heartbeat_sec must be > 0")
	}
	if strings.TrimSpace(rs.PortRange) != "" {
		if _, err := config.ParsePortRanges(rs.PortRange); err != nil {
			return fmt.Errorf("port_range: %w", err)
		}
	}
	return nil
}

// validateOptionalListenAddr accepts an empty address (listener disabled).
func validateOptionalListenAddr(field, addr string) error {
	if strings.TrimSpace(addr) == "" {
		return nil
	}
	return validateListenAddr(field, addr)
}

func validateListenAddr(field, addr string) error {
	addr = strings.TrimSpace(addr)
	if addr == "" {
		return fmt.Errorf("%s must not be empty", field)
	}
	host, portStr, err := net.SplitHostPort(addr)
	if err != nil {
		return fmt.Errorf("%s must be in host:port format", field)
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
