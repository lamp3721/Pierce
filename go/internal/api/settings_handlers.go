package api

import (
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"pierce/pierced/internal/config"
	"pierce/pierced/internal/store"
	"pierce/pierced/internal/updater"
)

// SettingsDTO matches the contract Settings type. TunnelListen only accepts
// Pierce clients; PublicListen only accepts browser/public traffic. The three
// update_* fields are the self-hosted update sources.
type SettingsDTO struct {
	TunnelListen      []string `json:"tunnel_listen"`
	PublicHTTPListen  []string `json:"public_http_listen"`
	PublicHTTPSListen []string `json:"public_https_listen"`
	PoolTarget        int      `json:"pool_target"`
	PoolLow           int      `json:"pool_low"`
	PoolMax           int      `json:"pool_max"`
	HTTPIdlePerTunnel int      `json:"http_idle_per_tunnel"`
	PortRange         string   `json:"port_range"`
	HeartbeatSec      int      `json:"heartbeat_sec"`
	UpdateDir         string   `json:"update_dir"`
	UpdateBaseURL     string   `json:"update_base_url"`
	UpdateURL         string   `json:"update_url"`
	// Runtime update policy (console-editable; store overrides TOML).
	UpdateIntervalSec     int  `json:"update_interval_sec"`
	UpdateTimeoutSec      int  `json:"update_timeout_sec"`
	UpdateStallTimeoutSec int  `json:"update_stall_timeout_sec"`
	UpdateKeepBackups     int  `json:"update_keep_backups"`
	UpdateCheckInsecure   bool `json:"update_check_insecure"`
}

type settingsPatch struct {
	TunnelListen          *[]string `json:"tunnel_listen"`
	PublicHTTPListen      *[]string `json:"public_http_listen"`
	PublicHTTPSListen     *[]string `json:"public_https_listen"`
	PoolTarget            *int      `json:"pool_target"`
	PoolLow               *int      `json:"pool_low"`
	PoolMax               *int      `json:"pool_max"`
	HTTPIdlePerTunnel     *int      `json:"http_idle_per_tunnel"`
	PortRange             *string   `json:"port_range"`
	HeartbeatSec          *int      `json:"heartbeat_sec"`
	UpdateDir             *string   `json:"update_dir"`
	UpdateBaseURL         *string   `json:"update_base_url"`
	UpdateURL             *string   `json:"update_url"`
	UpdateIntervalSec     *int      `json:"update_interval_sec"`
	UpdateTimeoutSec      *int      `json:"update_timeout_sec"`
	UpdateStallTimeoutSec *int      `json:"update_stall_timeout_sec"`
	UpdateKeepBackups     *int      `json:"update_keep_backups"`
	UpdateCheckInsecure   *bool     `json:"update_check_insecure"`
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
		TunnelListen:          entryListOrEmpty(rs.TunnelListen),
		PublicHTTPListen:      entryListOrEmpty(rs.PublicHTTPListen),
		PublicHTTPSListen:     entryListOrEmpty(rs.PublicHTTPSListen),
		PoolTarget:            rs.PoolTarget,
		PoolLow:               rs.PoolLow,
		PoolMax:               rs.PoolMax,
		HTTPIdlePerTunnel:     rs.HTTPIdlePerTunnel,
		PortRange:             rs.PortRange,
		HeartbeatSec:          rs.HeartbeatSec,
		UpdateDir:             rs.UpdateDir,
		UpdateBaseURL:         rs.UpdateBaseURL,
		UpdateURL:             rs.UpdateURL,
		UpdateIntervalSec:     rs.UpdateIntervalSec,
		UpdateTimeoutSec:      rs.UpdateTimeoutSec,
		UpdateStallTimeoutSec: rs.UpdateStallTimeoutSec,
		UpdateKeepBackups:     rs.UpdateKeepBackups,
		UpdateCheckInsecure:   rs.UpdateCheckInsecure,
	}
}

func (s *Server) settingsDefaults() store.RuntimeSettings {
	def := config.Default()
	cfg := def
	if s.cfg != nil {
		cfg = s.cfg
	}
	rs := store.RuntimeSettings{
		TunnelListen:          config.NormalizeEntryList(cfg.TunnelListen),
		PublicHTTPListen:      config.NormalizeEntryList(cfg.PublicHTTPListen),
		PublicHTTPSListen:     config.NormalizeEntryList(cfg.PublicHTTPSListen),
		PoolTarget:            cfg.PoolTarget,
		PoolLow:               cfg.PoolLow,
		PoolMax:               cfg.PoolMax,
		HTTPIdlePerTunnel:     cfg.HTTPIdlePerTunnel,
		PortRange:             cfg.PortRange,
		HeartbeatSec:          cfg.HeartbeatSec,
		UpdateDir:             strings.TrimSpace(cfg.UpdateDir),
		UpdateBaseURL:         strings.TrimSpace(cfg.UpdateBaseURL),
		UpdateURL:             strings.TrimSpace(cfg.UpdateURL),
		UpdateIntervalSec:     cfg.UpdateIntervalSec,
		UpdateTimeoutSec:      cfg.UpdateTimeoutSec,
		UpdateStallTimeoutSec: cfg.UpdateStallTimeoutSec,
		UpdateKeepBackups:     cfg.UpdateKeepBackups,
		UpdateCheckInsecure:   cfg.UpdateCheckInsecure,
	}
	if rs.UpdateIntervalSec <= 0 {
		rs.UpdateIntervalSec = def.UpdateIntervalSec
	}
	if rs.UpdateTimeoutSec <= 0 {
		rs.UpdateTimeoutSec = def.UpdateTimeoutSec
	}
	if rs.UpdateStallTimeoutSec <= 0 {
		rs.UpdateStallTimeoutSec = def.UpdateStallTimeoutSec
	}
	if rs.UpdateKeepBackups < 0 {
		rs.UpdateKeepBackups = def.UpdateKeepBackups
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
	publicHTTP := config.NormalizeEntryList(s.settingsPublicHTTPListen())
	publicHTTPS := config.NormalizeEntryList(s.settingsPublicHTTPSListen())
	out := make([]EntryDTO, 0, len(tunnel)+len(publicHTTP)+len(publicHTTPS))
	for _, addr := range tunnel {
		out = append(out, EntryDTO{Addr: addr, Role: config.RoleTunnel, Listening: false})
	}
	for _, addr := range publicHTTP {
		out = append(out, EntryDTO{Addr: addr, Role: config.RolePublicHTTP, Listening: false})
	}
	for _, addr := range publicHTTPS {
		out = append(out, EntryDTO{Addr: addr, Role: config.RolePublicHTTPS, Listening: false})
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

func (s *Server) settingsPublicHTTPListen() []string {
	if rs, err := s.effectiveSettings(); err == nil {
		return config.NormalizeEntryList(rs.PublicHTTPListen)
	}
	if s.cfg != nil {
		return config.NormalizeEntryList(s.cfg.PublicHTTPListen)
	}
	return append([]string(nil), config.DefaultPublicHTTPListen...)
}

func (s *Server) settingsPublicHTTPSListen() []string {
	if rs, err := s.effectiveSettings(); err == nil {
		return config.NormalizeEntryList(rs.PublicHTTPSListen)
	}
	if s.cfg != nil {
		return config.NormalizeEntryList(s.cfg.PublicHTTPSListen)
	}
	return append([]string(nil), config.DefaultPublicHTTPSListen...)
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
	if patch.PublicHTTPListen != nil {
		entries := config.NormalizeEntryList(*patch.PublicHTTPListen)
		cur.PublicHTTPListen = entries
		updates[store.SettingPublicHTTPListen] = store.JoinEntryList(entries)
	}
	if patch.PublicHTTPSListen != nil {
		entries := config.NormalizeEntryList(*patch.PublicHTTPSListen)
		cur.PublicHTTPSListen = entries
		updates[store.SettingPublicHTTPSListen] = store.JoinEntryList(entries)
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
	if patch.UpdateDir != nil {
		dir, err := s.resolveUpdateDir(*patch.UpdateDir)
		if err != nil {
			writeError(w, http.StatusBadRequest, "invalid_request", err.Error())
			return
		}
		cur.UpdateDir = dir
		updates[store.SettingUpdateDir] = dir
		// Create it so operators can drop archives in right away; a failure to
		// create is not fatal (the manifest endpoint just reports no packages).
		// An empty dir means self-hosted updates are disabled: nothing to create.
		if dir != "" {
			if err := os.MkdirAll(dir, 0o755); err != nil {
				s.log.Warn("create update_dir failed", "dir", dir, "err", err)
			}
		}
	}
	if patch.UpdateBaseURL != nil {
		v := strings.TrimRight(strings.TrimSpace(*patch.UpdateBaseURL), "/")
		if err := validateUpdateBaseURL(v); err != nil {
			writeError(w, http.StatusBadRequest, "invalid_request", err.Error())
			return
		}
		cur.UpdateBaseURL = v
		updates[store.SettingUpdateBaseURL] = v
	}
	if patch.UpdateURL != nil {
		v := strings.TrimSpace(*patch.UpdateURL)
		if err := validateUpdateURL(v); err != nil {
			writeError(w, http.StatusBadRequest, "invalid_request", err.Error())
			return
		}
		cur.UpdateURL = v
		updates[store.SettingUpdateURL] = v
	}
	if patch.UpdateIntervalSec != nil {
		cur.UpdateIntervalSec = *patch.UpdateIntervalSec
		updates[store.SettingUpdateIntervalSec] = strconv.Itoa(cur.UpdateIntervalSec)
	}
	if patch.UpdateTimeoutSec != nil {
		cur.UpdateTimeoutSec = *patch.UpdateTimeoutSec
		updates[store.SettingUpdateTimeoutSec] = strconv.Itoa(cur.UpdateTimeoutSec)
	}
	if patch.UpdateStallTimeoutSec != nil {
		cur.UpdateStallTimeoutSec = *patch.UpdateStallTimeoutSec
		updates[store.SettingUpdateStallTimeoutSec] = strconv.Itoa(cur.UpdateStallTimeoutSec)
	}
	if patch.UpdateKeepBackups != nil {
		cur.UpdateKeepBackups = *patch.UpdateKeepBackups
		updates[store.SettingUpdateKeepBackups] = strconv.Itoa(cur.UpdateKeepBackups)
	}
	if patch.UpdateCheckInsecure != nil {
		cur.UpdateCheckInsecure = *patch.UpdateCheckInsecure
		updates[store.SettingUpdateCheckInsecure] = strconv.FormatBool(cur.UpdateCheckInsecure)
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
	// Push the complete update policy into the updater: sources, interval,
	// timeouts, backups and TLS verification take effect immediately.
	s.syncUpdateSettings()
	// Hot-apply the new settings to the rust data plane immediately.
	if !s.applyOrFail(w) {
		return
	}

	writeJSON(w, http.StatusOK, struct {
		Settings SettingsDTO `json:"settings"`
	}{Settings: settingsDTO(cur)})
}

func validateRuntimeSettings(rs store.RuntimeSettings, consoleListen string) error {
	if err := config.ValidateEntryGroups(
		config.NormalizeEntryList(rs.TunnelListen),
		config.NormalizeEntryList(rs.PublicHTTPListen),
		config.NormalizeEntryList(rs.PublicHTTPSListen),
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
	if rs.UpdateIntervalSec < 60 || rs.UpdateIntervalSec > 86400 {
		return fmt.Errorf("update_interval_sec must be between 60 and 86400 (seconds)")
	}
	if rs.UpdateTimeoutSec < 1 || rs.UpdateTimeoutSec > 3600 {
		return fmt.Errorf("update_timeout_sec must be between 1 and 3600 (seconds)")
	}
	if rs.UpdateStallTimeoutSec < 1 || rs.UpdateStallTimeoutSec > 600 {
		return fmt.Errorf("update_stall_timeout_sec must be between 1 and 600 (seconds)")
	}
	if rs.UpdateKeepBackups < 0 || rs.UpdateKeepBackups > 10 {
		return fmt.Errorf("update_keep_backups must be between 0 and 10")
	}
	return nil
}

// configDir is the anchor for relative paths entered at runtime: the directory
// of the config file pierced was started with.
func (s *Server) configDir() string {
	if s.cfg == nil {
		return ""
	}
	return strings.TrimSpace(s.cfg.ConfigDir)
}

// resolveUpdateDir makes update_dir absolute so the stored value has exactly one
// meaning. A relative path is anchored to the config file's directory (falling
// back to the working directory when there is no config file).
func (s *Server) resolveUpdateDir(raw string) (string, error) {
	dir := strings.TrimSpace(raw)
	if dir == "" {
		// Empty disables self-hosted updates (matches the console hint and the
		// RuntimeSettings comment): client updates then fall back to update_url.
		return "", nil
	}
	if filepath.IsAbs(dir) {
		return filepath.Clean(dir), nil
	}
	base := s.configDir()
	if base == "" {
		wd, err := os.Getwd()
		if err != nil {
			return "", fmt.Errorf("update_dir: %w", err)
		}
		base = wd
	}
	return filepath.Clean(filepath.Join(base, dir)), nil
}

// validateUpdateBaseURL accepts an empty value (derive per request) or an
// absolute http(s) URL.
func validateUpdateBaseURL(raw string) error {
	v := strings.TrimSpace(raw)
	if v == "" {
		return nil
	}
	u, err := url.Parse(v)
	if err != nil || u.Host == "" || (u.Scheme != "http" && u.Scheme != "https") {
		return errors.New("update_base_url must be a valid http(s) URL (or empty to derive it per request)")
	}
	return nil
}

// validateUpdateURL accepts an empty value (disabled) or an absolute https URL,
// matching config.Config.Validate.
func validateUpdateURL(raw string) error {
	v := strings.TrimSpace(raw)
	if v == "" {
		return nil
	}
	u, err := url.Parse(v)
	if err != nil || u.Scheme != "https" || u.Host == "" {
		return errors.New("update_url must be a valid https URL (or empty to disable)")
	}
	return nil
}

// SyncUpdateSettings pushes the persisted update policy into the updater. It is
// called at startup (so stored console settings override TOML/env) and after
// every settings write.
func (s *Server) SyncUpdateSettings() { s.syncUpdateSettings() }

// syncUpdateSettings pushes the effective update settings into the updater so
// sources, interval, timeouts, backups and TLS verification follow the console
// without a restart.
func (s *Server) syncUpdateSettings() {
	if s.updater == nil {
		return
	}
	rs, err := s.effectiveSettings()
	if err != nil {
		s.log.Warn("load settings for updater failed", "err", err)
		return
	}
	s.updater.Configure(updater.UpdateSettings{
		URL:          rs.UpdateURL,
		Dir:          rs.UpdateDir,
		Interval:     time.Duration(rs.UpdateIntervalSec) * time.Second,
		Timeout:      time.Duration(rs.UpdateTimeoutSec) * time.Second,
		StallTimeout: time.Duration(rs.UpdateStallTimeoutSec) * time.Second,
		KeepBackups:  rs.UpdateKeepBackups,
		Insecure:     rs.UpdateCheckInsecure,
	})
}
