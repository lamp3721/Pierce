package api

import (
	"fmt"
	"net/http"
	"strconv"
	"strings"

	"pierce/pierced/internal/config"
	"pierce/pierced/internal/store"
)

// SettingsDTO matches the contract Settings type. TunnelListen only accepts
// Pierce clients; PublicListen only accepts browser/public traffic.
type SettingsDTO struct {
	TunnelListen      []string `json:"tunnel_listen"`
	PublicListen      []string `json:"public_listen"`
	PoolTarget        int      `json:"pool_target"`
	PoolLow           int      `json:"pool_low"`
	PoolMax           int      `json:"pool_max"`
	HTTPIdlePerTunnel int      `json:"http_idle_per_tunnel"`
	PortRange         string   `json:"port_range"`
	HeartbeatSec      int      `json:"heartbeat_sec"`
}

type settingsPatch struct {
	TunnelListen      *[]string `json:"tunnel_listen"`
	PublicListen      *[]string `json:"public_listen"`
	PoolTarget        *int      `json:"pool_target"`
	PoolLow           *int      `json:"pool_low"`
	PoolMax           *int      `json:"pool_max"`
	HTTPIdlePerTunnel *int      `json:"http_idle_per_tunnel"`
	PortRange         *string   `json:"port_range"`
	HeartbeatSec      *int      `json:"heartbeat_sec"`
}

func entryListOrEmpty(list []string) []string {
	entries := config.NormalizeEntryList(list)
	if entries == nil {
		return []string{}
	}
	return entries
}

func settingsDTO(rs store.RuntimeSettings) SettingsDTO {
	return SettingsDTO{
		TunnelListen:      entryListOrEmpty(rs.TunnelListen),
		PublicListen:      entryListOrEmpty(rs.PublicListen),
		PoolTarget:        rs.PoolTarget,
		PoolLow:           rs.PoolLow,
		PoolMax:           rs.PoolMax,
		HTTPIdlePerTunnel: rs.HTTPIdlePerTunnel,
		PortRange:         rs.PortRange,
		HeartbeatSec:      rs.HeartbeatSec,
	}
}

func (s *Server) settingsDefaults() store.RuntimeSettings {
	def := config.Default()
	cfg := def
	if s.cfg != nil {
		cfg = s.cfg
	}
	rs := store.RuntimeSettings{
		TunnelListen:      config.NormalizeEntryList(cfg.TunnelListen),
		PublicListen:      config.NormalizeEntryList(cfg.PublicListen),
		PoolTarget:        cfg.PoolTarget,
		PoolLow:           cfg.PoolLow,
		PoolMax:           cfg.PoolMax,
		HTTPIdlePerTunnel: cfg.HTTPIdlePerTunnel,
		PortRange:         cfg.PortRange,
		HeartbeatSec:      cfg.HeartbeatSec,
	}
	if len(rs.TunnelListen) == 0 {
		rs.TunnelListen = append([]string(nil), config.DefaultTunnelListen...)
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

// configuredEntries returns the effective entry addresses with their roles,
// used when the data plane cannot report its own snapshot.
func (s *Server) configuredEntries() []EntryDTO {
	tunnel := config.NormalizeEntryList(s.settingsTunnelListen())
	public := config.NormalizeEntryList(s.settingsPublicListen())
	out := make([]EntryDTO, 0, len(tunnel)+len(public))
	for _, addr := range tunnel {
		out = append(out, EntryDTO{Addr: addr, Role: config.RoleTunnel, Listening: false})
	}
	for _, addr := range public {
		out = append(out, EntryDTO{Addr: addr, Role: config.RolePublic, Listening: false})
	}
	return out
}

func (s *Server) settingsTunnelListen() []string {
	if rs, err := s.effectiveSettings(); err == nil {
		if entries := config.NormalizeEntryList(rs.TunnelListen); len(entries) > 0 {
			return entries
		}
	}
	if s.cfg != nil {
		if entries := config.NormalizeEntryList(s.cfg.TunnelListen); len(entries) > 0 {
			return entries
		}
	}
	return append([]string(nil), config.DefaultTunnelListen...)
}

func (s *Server) settingsPublicListen() []string {
	if rs, err := s.effectiveSettings(); err == nil {
		return config.NormalizeEntryList(rs.PublicListen)
	}
	if s.cfg != nil {
		return config.NormalizeEntryList(s.cfg.PublicListen)
	}
	return append([]string(nil), config.DefaultPublicListen...)
}

// consoleListen returns the control-plane console/API address, whose port is
// reserved alongside every entry address.
func (s *Server) consoleListen() string {
	if s.cfg != nil {
		return s.cfg.Listen
	}
	return config.Default().Listen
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
	if patch.TunnelListen != nil {
		entries := config.NormalizeEntryList(*patch.TunnelListen)
		cur.TunnelListen = entries
		updates[store.SettingTunnelListen] = store.JoinEntryList(entries)
	}
	if patch.PublicListen != nil {
		entries := config.NormalizeEntryList(*patch.PublicListen)
		cur.PublicListen = entries
		updates[store.SettingPublicListen] = store.JoinEntryList(entries)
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

	if err := validateRuntimeSettings(cur, s.consoleListen()); err != nil {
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

func validateRuntimeSettings(rs store.RuntimeSettings, consoleListen string) error {
	if err := config.ValidateEntryLists(
		config.NormalizeEntryList(rs.TunnelListen),
		config.NormalizeEntryList(rs.PublicListen),
		consoleListen,
	); err != nil {
		return err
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
