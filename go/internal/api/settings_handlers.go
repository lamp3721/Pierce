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

	"pierce/pierced/internal/config"
	"pierce/pierced/internal/store"
	"pierce/pierced/internal/updater"
)

// SettingsDTO matches the contract Settings type. TunnelListen only accepts
// Pierce clients; PublicListen only accepts browser/public traffic and each
// address accepts both HTTP and HTTPS. The three update_* fields are the
// self-hosted update sources.
type SettingsDTO struct {
	TunnelListen      []string `json:"tunnel_listen"`
	PublicListen      []string `json:"public_listen"`
	PoolTarget        int      `json:"pool_target"`
	PoolMax           int      `json:"pool_max"`
	ReuseMax          int      `json:"reuse_max"`
	PortRange         string   `json:"port_range"`
	HeartbeatSec      int      `json:"heartbeat_sec"`
	UpdateDir         string   `json:"update_dir"`
	UpdateBaseURL     string   `json:"update_base_url"`
	UpdateKeepBackups int      `json:"update_keep_backups"`
}

type settingsPatch struct {
	TunnelListen *[]string `json:"tunnel_listen"`
	PublicListen *[]string `json:"public_listen"`
	PoolTarget   *int      `json:"pool_target"`
	PoolMax      *int      `json:"pool_max"`
	ReuseMax     *int      `json:"reuse_max"`
	// HTTPIdlePerTunnel is the deprecated name for reuse_max; accepted on write
	// with a warning and never stored or returned.
	HTTPIdlePerTunnel *int    `json:"http_idle_per_tunnel"`
	PortRange         *string `json:"port_range"`
	HeartbeatSec      *int    `json:"heartbeat_sec"`
	UpdateDir         *string `json:"update_dir"`
	UpdateBaseURL     *string `json:"update_base_url"`
	UpdateKeepBackups *int    `json:"update_keep_backups"`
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
		PoolMax:           rs.PoolMax,
		ReuseMax:          rs.ReuseMax,
		PortRange:         rs.PortRange,
		HeartbeatSec:      rs.HeartbeatSec,
		UpdateDir:         rs.UpdateDir,
		UpdateBaseURL:     rs.UpdateBaseURL,
		UpdateKeepBackups: rs.UpdateKeepBackups,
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
		PoolMax:           cfg.PoolMax,
		ReuseMax:          cfg.ReuseMax,
		PortRange:         cfg.PortRange,
		HeartbeatSec:      cfg.HeartbeatSec,
		UpdateDir:         strings.TrimSpace(cfg.UpdateDir),
		UpdateBaseURL:     strings.TrimSpace(cfg.UpdateBaseURL),
		UpdateKeepBackups: cfg.UpdateKeepBackups,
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
	if rs.PoolMax <= 0 {
		rs.PoolMax = def.PoolMax
	}
	if rs.ReuseMax <= 0 {
		rs.ReuseMax = def.ReuseMax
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
	if patch.PoolMax != nil {
		cur.PoolMax = *patch.PoolMax
		updates[store.SettingPoolMax] = strconv.Itoa(cur.PoolMax)
	}
	// reuse_max was renamed from http_idle_per_tunnel. Accept the old JSON field
	// with one warning; reuse_max wins when both are sent; always store the new
	// key.
	switch {
	case patch.ReuseMax != nil:
		cur.ReuseMax = *patch.ReuseMax
		updates[store.SettingReuseMax] = strconv.Itoa(cur.ReuseMax)
		if patch.HTTPIdlePerTunnel != nil {
			s.log.Warn("http_idle_per_tunnel is deprecated and ignored because reuse_max is set")
		}
	case patch.HTTPIdlePerTunnel != nil:
		cur.ReuseMax = *patch.HTTPIdlePerTunnel
		updates[store.SettingReuseMax] = strconv.Itoa(cur.ReuseMax)
		s.log.Warn("http_idle_per_tunnel is deprecated; use reuse_max")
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
	if patch.UpdateKeepBackups != nil {
		cur.UpdateKeepBackups = *patch.UpdateKeepBackups
		updates[store.SettingUpdateKeepBackups] = strconv.Itoa(cur.UpdateKeepBackups)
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
	if rs.PoolMax <= 0 {
		return fmt.Errorf("pool_max must be > 0")
	}
	if rs.PoolMax < rs.PoolTarget {
		return fmt.Errorf("pool_max must be >= pool_target")
	}
	if rs.ReuseMax <= 0 {
		return fmt.Errorf("reuse_max must be > 0")
	}
	if rs.HeartbeatSec <= 0 {
		return fmt.Errorf("heartbeat_sec must be > 0")
	}
	if strings.TrimSpace(rs.PortRange) != "" {
		if _, err := config.ParsePortRanges(rs.PortRange); err != nil {
			return fmt.Errorf("port_range: %w", err)
		}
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
		// Empty disables self-hosted updates: no package can be uploaded or
		// served until an update_dir is configured.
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
		Dir:         rs.UpdateDir,
		KeepBackups: rs.UpdateKeepBackups,
	})
}
