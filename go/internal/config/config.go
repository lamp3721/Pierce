// Package config loads pierced configuration from TOML and PIERCE_* environment
// variables. Contract: docs/contracts.md §5.
package config

import (
	"bytes"
	"fmt"
	"log/slog"
	"net"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
	"strings"

	"github.com/BurntSushi/toml"
)

// DefaultUpdateURL is the stable latest-release manifest endpoint.
const DefaultUpdateURL = "https://github.com/lamp3721/Pierce/releases/latest/download/manifest.json"

// Entry roles reported in the stats snapshot (`server.entry[].role`).
const (
	RoleTunnel = "tunnel"
	RolePublic = "public"
)

// Default entry lists. tunnel_listen only accepts Pierce clients (default one
// entry, port 5000); public_listen is the browser/public entry group (default
// 80 + 443). Every public entry accepts both HTTP and HTTPS by sniffing the
// first byte, so there is no plaintext/TLS split.
var (
	DefaultTunnelListen = []string{"0.0.0.0:5000"}
	DefaultPublicListen = []string{"0.0.0.0:80", "0.0.0.0:443"}
)

// Pre-2.1 entry addresses. They are only used to migrate old configs into the
// two lists and are no longer read from the TOML file otherwise.
const (
	LegacyDefaultGatewayListen = "0.0.0.0:8443"
	LegacyDefaultTunnelListen  = "0.0.0.0:7000"
	LegacyDefaultIngressHTTP   = "0.0.0.0:80"
	LegacyDefaultIngressHTTPS  = "0.0.0.0:443"
)

// Removed pre-2.1 TOML keys that are migrated into the two entry lists.
var legacyEntryKeys = []string{
	"gateway_listen",
	"ingress_enabled",
	"ingress_http_listen",
	"ingress_https_listen",
}

// Config is the pierced control-plane configuration (go/pierced.toml).
type Config struct {
	Listen                string   `toml:"listen"`
	DataDir               string   `toml:"data_dir"`
	RustBin               string   `toml:"rust_bin"`
	TunnelListen          []string `toml:"tunnel_listen"`
	PublicListen          []string `toml:"public_listen"`
	AdminUser             string   `toml:"admin_user"`
	AdminPassword         string   `toml:"admin_password"`
	PoolTarget            int      `toml:"pool_target"`
	PoolLow               int      `toml:"pool_low"`
	PoolMax               int      `toml:"pool_max"`
	HTTPIdlePerTunnel     int      `toml:"http_idle_per_tunnel"`
	PortRange             string   `toml:"port_range"`
	HeartbeatSec          int      `toml:"heartbeat_sec"`
	WebDir                string   `toml:"web_dir"`
	UpdateURL             string   `toml:"update_url"`
	UpdateIntervalSec     int      `toml:"update_interval_sec"`
	UpdateTimeoutSec      int      `toml:"update_timeout_sec"`
	UpdateStallTimeoutSec int      `toml:"update_stall_timeout_sec"`
	UpdateKeepBackups     int      `toml:"update_keep_backups"`
	UpdateCheckInsecure   bool     `toml:"update_check_insecure"`
	// AllowPlainToken lets the data plane keep accepting the v1 HELLO shape
	// with the token sent in clear (old clients). Default true; set false once
	// every client supports the HMAC challenge handshake.
	AllowPlainToken bool `toml:"allow_plain_token"`
	// UpdateDir holds release archives served by pierced itself (self-hosted
	// updates); empty disables self-hosting. Relative paths are anchored to the
	// config file's directory.
	UpdateDir string `toml:"update_dir"`
	// UpdateBaseURL is the public root pierced is reachable at (e.g.
	// https://pierce.example.com). Empty derives it from the request Host.
	UpdateBaseURL string `toml:"update_base_url"`
	// ConfigDir is the directory of the config file that was loaded. It anchors
	// relative paths entered at runtime (e.g. update_dir); it is never read from
	// TOML.
	ConfigDir string `toml:"-"`
}

// ResolveRustBin turns the configured rust_bin into the absolute path of the
// pierce-server data-plane binary.
//
// The anchor is the directory of the pierced executable itself (resolved
// through symlinks) — never the current working directory, which is not
// reliable: a release tarball may be unpacked anywhere.
//   - relative path          -> resolved against the pierced directory
//   - absolute path that exists  -> used as-is
//   - absolute path that is missing -> fall back to the same basename inside
//     the pierced directory (fellBack=true); no other directory is probed
//   - nothing found          -> error naming both the configured value and the
//     attempted path in the pierced directory
func ResolveRustBin(rustBin string) (resolved string, fellBack bool, err error) {
	exeDir, err := ExecutableDir()
	if err != nil {
		return "", false, err
	}
	return resolveRustBin(rustBin, exeDir)
}

// ExecutableDir returns the absolute directory of the running pierced binary,
// with symlinks resolved. It is the anchor for every default path, so a
// release tarball unpacked anywhere keeps all of its files inside that
// directory regardless of the current working directory.
func ExecutableDir() (string, error) {
	exe, err := os.Executable()
	if err != nil {
		return "", fmt.Errorf("resolve pierced executable: %w", err)
	}
	if real, err := filepath.EvalSymlinks(exe); err == nil {
		exe = real
	}
	return filepath.Dir(exe), nil
}

// ResolveConfigPath anchors a relative --config path (or the PIERCE_CONFIG
// value) to exeDir. Absolute paths are returned unchanged.
func ResolveConfigPath(path, exeDir string) string {
	path = strings.TrimSpace(path)
	if path == "" {
		path = "pierced.toml"
	}
	if filepath.IsAbs(path) {
		return filepath.Clean(path)
	}
	return filepath.Join(exeDir, path)
}

// resolveAgainstDir resolves a possibly-relative path against base. Empty and
// absolute paths are returned unchanged (absolute paths are trimmed of ".").
func resolveAgainstDir(base, path string) string {
	path = strings.TrimSpace(path)
	if path == "" {
		return path
	}
	if filepath.IsAbs(path) {
		return filepath.Clean(path)
	}
	return filepath.Clean(filepath.Join(base, path))
}

func resolveRustBin(rustBin, exeDir string) (resolved string, fellBack bool, err error) {
	bin := strings.TrimSpace(rustBin)
	if bin == "" {
		bin = Default().RustBin
	}
	if !filepath.IsAbs(bin) {
		// Relative: always anchor to the pierced directory.
		return filepath.Join(exeDir, bin), false, nil
	}
	if isRegularFile(bin) {
		return bin, false, nil
	}
	attempt := filepath.Join(exeDir, filepath.Base(bin))
	if isRegularFile(attempt) {
		return attempt, true, nil
	}
	return "", false, fmt.Errorf("找不到数据面 pierce-server：配置值 %q 不存在，同目录尝试 %q 也不存在", bin, attempt)
}

func isRegularFile(path string) bool {
	fi, err := os.Stat(path)
	return err == nil && fi.Mode().IsRegular()
}

// Default returns the contract defaults.
func Default() *Config {
	return &Config{
		Listen:                "0.0.0.0:8080",
		DataDir:               "./data",
		RustBin:               "./pierce-server",
		TunnelListen:          append([]string(nil), DefaultTunnelListen...),
		PublicListen:          append([]string(nil), DefaultPublicListen...),
		AdminUser:             "admin",
		AdminPassword:         "admin123",
		PoolTarget:            32,
		PoolLow:               8,
		PoolMax:               128,
		HTTPIdlePerTunnel:     32,
		PortRange:             "",
		HeartbeatSec:          15,
		AllowPlainToken:       true,
		WebDir:                "./web",
		UpdateURL:             DefaultUpdateURL,
		UpdateIntervalSec:     3600,
		UpdateTimeoutSec:      300,
		UpdateStallTimeoutSec: 60,
		UpdateKeepBackups:     1,
		UpdateCheckInsecure:   false,
		UpdateDir:             "./update",
		UpdateBaseURL:         "",
	}
}

// MergeLegacyEntry turns the removed pre-2.1 entry fields into the two lists.
//
//	old tunnel_listen  -> dropped (it was a plaintext client port); the new
//	                     default 0.0.0.0:5000 takes over
//	gateway_listen     -> public_listen (it served browser/public traffic)
//	ingress_enabled ? ingress_http_listen / ingress_https_listen : (none) -> public list
//
// Callers warn about the abandoned tunnel port and the gateway re-home.
func MergeLegacyEntry(oldTunnel, gateway, ingressHTTP, ingressHTTPS string, ingressEnabled bool) (tunnel, public []string) {
	tunnel = append([]string(nil), DefaultTunnelListen...)
	add := func(dst *[]string, addr string) {
		addr = strings.TrimSpace(addr)
		if addr == "" {
			return
		}
		for _, existing := range *dst {
			if existing == addr {
				return
			}
		}
		*dst = append(*dst, addr)
	}
	add(&public, firstNonEmpty(gateway, LegacyDefaultGatewayListen))
	if ingressEnabled {
		add(&public, firstNonEmpty(ingressHTTP, LegacyDefaultIngressHTTP))
		add(&public, firstNonEmpty(ingressHTTPS, LegacyDefaultIngressHTTPS))
	}
	return tunnel, public
}

func firstNonEmpty(v, fallback string) string {
	if strings.TrimSpace(v) != "" {
		return v
	}
	return fallback
}

// SplitEntryList parses a comma-separated address list (env var / stored
// form), trimming blanks and duplicates.
func SplitEntryList(raw string) []string {
	out := make([]string, 0, 4)
	add := func(addr string) {
		addr = strings.TrimSpace(addr)
		if addr == "" {
			return
		}
		for _, existing := range out {
			if existing == addr {
				return
			}
		}
		out = append(out, addr)
	}
	for _, part := range strings.Split(raw, ",") {
		add(part)
	}
	return out
}

// NormalizeEntryList trims blanks. Duplicates are intentionally kept so
// validation can reject them with a clear error.
func NormalizeEntryList(list []string) []string {
	out := make([]string, 0, len(list))
	for _, addr := range list {
		addr = strings.TrimSpace(addr)
		if addr == "" {
			continue
		}
		out = append(out, addr)
	}
	return out
}

// Load reads TOML from path (missing file keeps defaults), migrates the removed
// pre-2.1 entry keys into tunnel_listen/public_listen, then applies PIERCE_*
// environment overrides.
func Load(path string) (*Config, error) {
	cfg := Default()
	if path != "" {
		if _, err := os.Stat(path); err == nil {
			raw := map[string]any{}
			if _, err := toml.DecodeFile(path, &raw); err != nil {
				return nil, fmt.Errorf("parse config %s: %w", path, err)
			}
			if migrated, oldTunnel, gatewayMerged := sanitizeLegacyEntryKeys(raw); migrated {
				slog.Default().Warn("migrated removed entry keys into tunnel_listen/public_listen; please update the config", "path", path)
				if oldTunnel != "" {
					slog.Default().Warn("旧 tunnel_listen 已废弃，新默认 0.0.0.0:5000，请把客户端 server 改成 <host>:5000",
						"old_tunnel_listen", oldTunnel, "path", path)
				}
				if gatewayMerged {
					slog.Default().Warn("gateway_listen 已并入 public_listen；若仍有客户端用 tls=true 连该端口，请把它加入 tunnel_listen 或把客户端改到 5000",
						"path", path)
				}
			}
			if err := expandUpdateTable(raw, path); err != nil {
				return nil, fmt.Errorf("parse config %s: %w", path, err)
			}
			if err := expandPublicTable(raw, path); err != nil {
				return nil, fmt.Errorf("parse config %s: %w", path, err)
			}
			if err := mergeLegacyTypedPublic(raw, path); err != nil {
				return nil, fmt.Errorf("parse config %s: %w", path, err)
			}
			if err := decodeMap(raw, cfg); err != nil {
				return nil, fmt.Errorf("parse config %s: %w", path, err)
			}
		} else if !os.IsNotExist(err) {
			return nil, fmt.Errorf("stat config %s: %w", path, err)
		}
	}
	if err := applyEnv(cfg); err != nil {
		return nil, err
	}
	if path != "" {
		// Relative data_dir / web_dir / rust_bin are anchored to the config
		// file's directory: the release layout keeps everything next to
		// pierced, and the working directory must never leak into the paths.
		base := filepath.Dir(path)
		cfg.ConfigDir = base
		cfg.DataDir = resolveAgainstDir(base, cfg.DataDir)
		cfg.WebDir = resolveAgainstDir(base, cfg.WebDir)
		cfg.RustBin = resolveAgainstDir(base, cfg.RustBin)
		cfg.UpdateDir = resolveAgainstDir(base, cfg.UpdateDir)
	}
	cfg.UpdateBaseURL = strings.TrimRight(strings.TrimSpace(cfg.UpdateBaseURL), "/")
	cfg.TunnelListen = NormalizeEntryList(cfg.TunnelListen)
	cfg.PublicListen = NormalizeEntryList(cfg.PublicListen)
	cfg.UpdateURL = strings.TrimSpace(cfg.UpdateURL)
	if err := cfg.Validate(); err != nil {
		return nil, err
	}
	return cfg, nil
}

// updateTableKeys maps the keys of the dedicated [update] table to their
// backward-compatible flat names. The table wins when both are present.
var updateTableKeys = []struct{ table, flat string }{
	{"url", "update_url"},
	{"dir", "update_dir"},
	{"base_url", "update_base_url"},
	{"interval_sec", "update_interval_sec"},
	{"timeout_sec", "update_timeout_sec"},
	{"stall_timeout_sec", "update_stall_timeout_sec"},
	{"keep_backups", "update_keep_backups"},
	{"insecure", "update_check_insecure"},
}

// expandUpdateTable flattens raw["update"] into the legacy flat keys so the
// rest of Load sees one shape. The [update] table wins over a flat key and a
// warning points at the migration; unknown table keys are rejected instead of
// being silently ignored.
func expandUpdateTable(raw map[string]any, path string) error {
	v, ok := raw["update"]
	if !ok {
		return nil
	}
	table, ok := v.(map[string]any)
	if !ok {
		return fmt.Errorf("[update] must be a table")
	}
	valid := make([]string, 0, len(updateTableKeys))
	for _, k := range updateTableKeys {
		valid = append(valid, k.table)
	}
	for key := range table {
		found := false
		for _, k := range updateTableKeys {
			if key == k.table {
				found = true
				break
			}
		}
		if !found {
			return fmt.Errorf("[update] unknown key %q (valid: %s)",
				key, strings.Join(valid, ", "))
		}
	}
	for _, k := range updateTableKeys {
		val, present := table[k.table]
		if !present {
			continue
		}
		if _, both := raw[k.flat]; both {
			slog.Default().Warn("both [update] and flat update key are set; [update] wins, please migrate to the table",
				"table_key", "update."+k.table, "flat_key", k.flat, "path", path)
		}
		raw[k.flat] = val
	}
	delete(raw, "update")
	return nil
}

// publicTableKeys are the accepted keys of the dedicated [public] table. The
// table is only an alias for the single public_listen list: `listen` is the
// current name; v3.2's typed `http` / `https` groups are folded back in.
var publicTableKeys = []string{"listen", "http", "https"}

// expandPublicTable folds raw["public"] into the single flat public_listen
// list. `listen` is equivalent to public_listen; v3.2's typed `http` / `https`
// groups are merged into the same list (union, de-duplicated, order preserved)
// with a warning. Unknown keys are rejected so a typo never silently drops
// listeners.
func expandPublicTable(raw map[string]any, path string) error {
	v, ok := raw["public"]
	if !ok {
		return nil
	}
	table, ok := v.(map[string]any)
	if !ok {
		return fmt.Errorf("[public] must be a table")
	}
	for key := range table {
		found := false
		for _, k := range publicTableKeys {
			if key == k {
				found = true
				break
			}
		}
		if !found {
			return fmt.Errorf("[public] unknown key %q (valid: %s)", key, strings.Join(publicTableKeys, ", "))
		}
	}

	var merged []string
	if existing, ok := raw["public_listen"]; ok {
		list, err := toStringList(existing)
		if err != nil {
			return fmt.Errorf("public_listen must be an array of strings")
		}
		merged = appendUnique(merged, list)
	}
	for _, key := range publicTableKeys {
		val, ok := table[key]
		if !ok {
			continue
		}
		list, err := toStringList(val)
		if err != nil {
			return fmt.Errorf("[public] %s must be an array of strings", key)
		}
		merged = appendUnique(merged, list)
	}
	delete(raw, "public")
	raw["public_listen"] = toAnyList(merged)

	if _, hasTyped := firstPresent(table, "http", "https"); hasTyped {
		slog.Default().Warn("[public] http/https 已并入 public_listen（入口不再按协议分组），请改用 public_listen",
			"path", path, "public_listen", merged)
	}
	return nil
}

// firstPresent reports whether any of keys is present in table.
func firstPresent(table map[string]any, keys ...string) (string, bool) {
	for _, k := range keys {
		if _, ok := table[k]; ok {
			return k, true
		}
	}
	return "", false
}

// mergeLegacyTypedPublic folds the v3.2 flat public_http_listen /
// public_https_listen keys into public_listen (union, order preserved) and
// deletes them. It warns because those keys no longer exist.
func mergeLegacyTypedPublic(raw map[string]any, path string) error {
	var extra []string
	found := false
	for _, key := range []string{"public_http_listen", "public_https_listen"} {
		val, ok := raw[key]
		if !ok {
			continue
		}
		list, err := toStringList(val)
		if err != nil {
			return fmt.Errorf("%s must be an array of strings", key)
		}
		extra = appendUnique(extra, list)
		delete(raw, key)
		found = true
	}
	if !found {
		return nil
	}
	var merged []string
	if existing, ok := raw["public_listen"]; ok {
		list, err := toStringList(existing)
		if err != nil {
			return fmt.Errorf("public_listen must be an array of strings")
		}
		merged = appendUnique(merged, list)
	}
	merged = appendUnique(merged, extra)
	raw["public_listen"] = toAnyList(merged)
	slog.Default().Warn("public_http_listen / public_https_listen 已合并为 public_listen（入口不再分组）",
		"path", path, "public_listen", merged)
	return nil
}

// toStringList accepts the two shapes a decoded TOML array takes.
func toStringList(v any) ([]string, error) {
	switch list := v.(type) {
	case []any:
		out := make([]string, 0, len(list))
		for _, item := range list {
			str, ok := item.(string)
			if !ok {
				return nil, fmt.Errorf("must be an array of strings")
			}
			out = append(out, str)
		}
		return out, nil
	case []string:
		return append([]string(nil), list...), nil
	default:
		return nil, fmt.Errorf("must be an array of strings")
	}
}

// appendUnique appends items, skipping blanks and values already present, so a
// merged entry list is de-duplicated while preserving first-seen order.
func appendUnique(dst []string, items []string) []string {
	for _, item := range items {
		item = strings.TrimSpace(item)
		if item == "" {
			continue
		}
		dup := false
		for _, existing := range dst {
			if existing == item {
				dup = true
				break
			}
		}
		if !dup {
			dst = append(dst, item)
		}
	}
	return dst
}

func toAnyList(list []string) []any {
	out := make([]any, len(list))
	for i, v := range list {
		out[i] = v
	}
	return out
}

// decodeMap re-encodes the sanitized TOML map and decodes it into cfg. The
// indirection exists because the removed `tunnel_listen` string and the new
// `tunnel_listen` array share a key name and cannot be decoded together.
func decodeMap(raw map[string]any, cfg *Config) error {
	if len(raw) == 0 {
		return nil
	}
	var buf bytes.Buffer
	if err := toml.NewEncoder(&buf).Encode(raw); err != nil {
		return err
	}
	if _, err := toml.Decode(buf.String(), cfg); err != nil {
		return err
	}
	return nil
}

// sanitizeLegacyEntryKeys migrates the removed keys in place. The old
// tunnel_listen is abandoned in favour of the new 0.0.0.0:5000 default;
// gateway_listen and (when ingress was enabled) the ingress pair become
// public_listen. New-style arrays always win; leftover legacy keys are dropped.
func sanitizeLegacyEntryKeys(raw map[string]any) (migrated bool, oldTunnel string, gatewayMerged bool) {
	gateway, _ := raw["gateway_listen"].(string)
	_, hasGatewayKey := raw["gateway_listen"]
	ingressEnabledRaw, hasIngressEnabled := raw["ingress_enabled"]
	ingressHTTP, hasIngressHTTP := raw["ingress_http_listen"].(string)
	ingressHTTPS, hasIngressHTTPS := raw["ingress_https_listen"].(string)
	oldTunnel, hasOldTunnel := raw["tunnel_listen"].(string)

	if !hasGatewayKey && !hasIngressEnabled && !hasIngressHTTP && !hasIngressHTTPS && !hasOldTunnel {
		return false, "", false
	}

	ingressEnabled := true
	if hasIngressEnabled {
		switch v := ingressEnabledRaw.(type) {
		case bool:
			ingressEnabled = v
		case string:
			lower := strings.ToLower(strings.TrimSpace(v))
			ingressEnabled = !(lower == "0" || lower == "false" || lower == "off" || lower == "no")
		}
	}
	tunnel, public := MergeLegacyEntry(oldTunnel, gateway, ingressHTTP, ingressHTTPS, ingressEnabled)

	_, tunnelIsList := raw["tunnel_listen"].([]any)
	_, publicIsList := raw["public_listen"].([]any)

	for _, key := range legacyEntryKeys {
		delete(raw, key)
	}
	// The old tunnel_listen is a plain string and must never survive; the new
	// list either comes from an explicit array or the new default.
	if hasOldTunnel {
		delete(raw, "tunnel_listen")
	}
	if !tunnelIsList {
		raw["tunnel_listen"] = tunnel
	}
	if !publicIsList {
		raw["public_listen"] = public
	}
	return true, oldTunnel, hasGatewayKey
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
	str("PIERCE_ADMIN_USER", &cfg.AdminUser)
	str("PIERCE_ADMIN_PASSWORD", &cfg.AdminPassword)
	str("PIERCE_PORT_RANGE", &cfg.PortRange)
	str("PIERCE_WEB_DIR", &cfg.WebDir)
	str("PIERCE_UPDATE_DIR", &cfg.UpdateDir)
	str("PIERCE_UPDATE_BASE_URL", &cfg.UpdateBaseURL)
	if v, ok := os.LookupEnv("PIERCE_UPDATE_URL"); ok {
		cfg.UpdateURL = strings.TrimSpace(v)
	}

	tunnelSet, publicSet := false, false
	if v, ok := os.LookupEnv("PIERCE_TUNNEL_LISTEN"); ok && strings.TrimSpace(v) != "" {
		cfg.TunnelListen = SplitEntryList(v)
		tunnelSet = true
	}
	if v, ok := os.LookupEnv("PIERCE_PUBLIC_LISTEN"); ok && strings.TrimSpace(v) != "" {
		cfg.PublicListen = SplitEntryList(v)
		publicSet = true
	}
	// v3.2 typed env vars: fold both into public_listen (union, order
	// preserved) unless the canonical PIERCE_PUBLIC_LISTEN is already set.
	if !publicSet {
		var legacy []string
		haveLegacy := false
		for _, key := range []string{"PIERCE_PUBLIC_HTTP_LISTEN", "PIERCE_PUBLIC_HTTPS_LISTEN"} {
			if v, ok := os.LookupEnv(key); ok && strings.TrimSpace(v) != "" {
				legacy = appendUnique(legacy, SplitEntryList(v))
				haveLegacy = true
			}
		}
		if haveLegacy {
			cfg.PublicListen = legacy
			publicSet = true
			slog.Default().Warn("PIERCE_PUBLIC_HTTP_LISTEN / PIERCE_PUBLIC_HTTPS_LISTEN 已合并为 PIERCE_PUBLIC_LISTEN（入口不再分组）",
				"public_listen", cfg.PublicListen)
		}
	}
	if err := migrateLegacyEntryEnv(cfg, tunnelSet, publicSet); err != nil {
		return err
	}

	if err := boolVal("PIERCE_UPDATE_CHECK_INSECURE", &cfg.UpdateCheckInsecure); err != nil {
		return err
	}
	if err := boolVal("PIERCE_ALLOW_PLAIN_TOKEN", &cfg.AllowPlainToken); err != nil {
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
	if err := intVal("PIERCE_UPDATE_STALL_TIMEOUT_SEC", &cfg.UpdateStallTimeoutSec); err != nil {
		return err
	}
	if err := intVal("PIERCE_UPDATE_KEEP_BACKUPS", &cfg.UpdateKeepBackups); err != nil {
		return err
	}
	return nil
}

// migrateLegacyEntryEnv folds the removed PIERCE_GATEWAY_LISTEN /
// PIERCE_INGRESS_* variables into public_listen. Explicit
// PIERCE_TUNNEL_LISTEN / PIERCE_PUBLIC_LISTEN always win.
func migrateLegacyEntryEnv(cfg *Config, tunnelSet, publicSet bool) error {
	gateway, hasGateway := os.LookupEnv("PIERCE_GATEWAY_LISTEN")
	ingressEnabledRaw, hasIngressEnabled := os.LookupEnv("PIERCE_INGRESS_ENABLED")
	ingressHTTP, hasIngressHTTP := os.LookupEnv("PIERCE_INGRESS_HTTP_LISTEN")
	ingressHTTPS, hasIngressHTTPS := os.LookupEnv("PIERCE_INGRESS_HTTPS_LISTEN")
	if !hasGateway && !hasIngressEnabled && !hasIngressHTTP && !hasIngressHTTPS {
		return nil
	}

	ingressEnabled := true
	if hasIngressEnabled {
		trimmed := strings.TrimSpace(ingressEnabledRaw)
		if trimmed != "" {
			enabled, err := strconv.ParseBool(trimmed)
			if err != nil {
				return fmt.Errorf("invalid PIERCE_INGRESS_ENABLED: %w", err)
			}
			ingressEnabled = enabled
		}
	}
	tunnel, public := MergeLegacyEntry("", gateway, ingressHTTP, ingressHTTPS, ingressEnabled)
	if !tunnelSet {
		cfg.TunnelListen = tunnel
	}
	if !publicSet {
		cfg.PublicListen = public
	}
	slog.Default().Warn("migrated removed PIERCE_GATEWAY_LISTEN/PIERCE_INGRESS_* into PIERCE_PUBLIC_LISTEN; please update the environment",
		"tunnel_listen", cfg.TunnelListen, "public_listen", cfg.PublicListen)
	if hasGateway {
		slog.Default().Warn("PIERCE_GATEWAY_LISTEN 已并入明文公网入口；若仍有客户端用 tls=true 连该端口，请把它加入 PIERCE_TUNNEL_LISTEN 或把客户端改到 5000")
	}
	return nil
}

// ListenPort returns the port of a host:port address, or 0 when unparsable.
func ListenPort(addr string) int {
	_, portStr, err := net.SplitHostPort(strings.TrimSpace(addr))
	if err != nil {
		return 0
	}
	port, err := strconv.Atoi(portStr)
	if err != nil || port < 1 || port > 65535 {
		return 0
	}
	return port
}

// ValidateListenAddr checks a single host:port entry address.
func ValidateListenAddr(field, addr string) error {
	addr = strings.TrimSpace(addr)
	if addr == "" {
		return fmt.Errorf("%s must not be empty", field)
	}
	host, portStr, err := net.SplitHostPort(addr)
	if err != nil {
		return fmt.Errorf("%s must be in host:port format (%q)", field, addr)
	}
	if strings.ContainsAny(host, " \t") {
		return fmt.Errorf("%s has an invalid host (%q)", field, addr)
	}
	port, err := strconv.Atoi(portStr)
	if err != nil || port < 1 || port > 65535 {
		return fmt.Errorf("%s must have a port between 1 and 65535 (%q)", field, addr)
	}
	return nil
}

// ValidateEntryLists checks both entry lists: tunnel_listen must not be empty,
// every item must be host:port, each list must be duplicate-free, no address
// may appear in both lists, and no port may clash with the console listener.
func ValidateEntryLists(tunnelListen, publicListen []string, consoleListen string) error {
	if len(tunnelListen) == 0 {
		return fmt.Errorf("tunnel_listen must not be empty")
	}
	seen := make(map[string]string, len(tunnelListen)+len(publicListen))
	check := func(field string, list []string) error {
		for i, addr := range list {
			if err := ValidateListenAddr(fmt.Sprintf("%s[%d]", field, i), addr); err != nil {
				return err
			}
			key := strings.TrimSpace(addr)
			if prev, dup := seen[key]; dup {
				if prev == field {
					return fmt.Errorf("%s contains duplicate address %q", field, key)
				}
				return fmt.Errorf("%s must not contain %q (already in %s)", field, key, prev)
			}
			seen[key] = field
		}
		return nil
	}
	if err := check("tunnel_listen", tunnelListen); err != nil {
		return err
	}
	if err := check("public_listen", publicListen); err != nil {
		return err
	}
	consolePort := ListenPort(consoleListen)
	if consolePort == 0 {
		return nil
	}
	for field, list := range map[string][]string{"tunnel_listen": tunnelListen, "public_listen": publicListen} {
		for _, addr := range list {
			if ListenPort(addr) == consolePort {
				return fmt.Errorf("%s %q clashes with the console listen port %d", field, addr, consolePort)
			}
		}
	}
	return nil
}

// Validate checks the invariants required by the data plane.
func (c *Config) Validate() error {
	if err := ValidateListenAddr("listen", c.Listen); err != nil {
		return err
	}
	if c.DataDir == "" {
		return fmt.Errorf("data_dir must not be empty")
	}
	if err := ValidateEntryLists(c.TunnelListen, c.PublicListen, c.Listen); err != nil {
		return err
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
	if c.UpdateIntervalSec < 60 || c.UpdateIntervalSec > 86400 {
		return fmt.Errorf("update_interval_sec must be between 60 and 86400")
	}
	if c.UpdateTimeoutSec < 1 || c.UpdateTimeoutSec > 3600 {
		return fmt.Errorf("update_timeout_sec must be between 1 and 3600")
	}
	if c.UpdateStallTimeoutSec < 1 || c.UpdateStallTimeoutSec > 600 {
		return fmt.Errorf("update_stall_timeout_sec must be between 1 and 600")
	}
	if c.UpdateKeepBackups < 0 || c.UpdateKeepBackups > 10 {
		return fmt.Errorf("update_keep_backups must be between 0 and 10")
	}
	if strings.TrimSpace(c.UpdateURL) != "" {
		u, err := url.Parse(strings.TrimSpace(c.UpdateURL))
		if err != nil || u.Scheme != "https" || u.Host == "" {
			return fmt.Errorf("update_url must be a valid https URL (or empty to disable)")
		}
	}
	return nil
}
