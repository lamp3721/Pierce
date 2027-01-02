package store

import (
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
)

// Tunnel kinds (docs/spec-v3.md §2).
const (
	TunnelKindSite = "site"
	TunnelKindPort = "port"
)

// HTTPS backends (docs/spec-v3.md §2.1).
const (
	HTTPSBackendTLS   = "tls"   // SNI passthrough, certificate stays in the intranet
	HTTPSBackendPlain = "plain" // terminate TLS at the edge with the managed cert
)

// TunnelHTTPSSuffix is appended to a site name for the TLS side line entry
// (spec-v3 §8.1). It is a wire/stat detail, never shown in the console.
const TunnelHTTPSSuffix = "#https"

// SitePath is one L7 path route of a site's plaintext (http) block.
type SitePath struct {
	Prefix   string `json:"prefix"`
	Upstream string `json:"upstream"`
}

// SiteHTTP is the plaintext entry of a site. Sites apply on every public entry
// port; the v3.2 per-entry `ports` restriction was removed and is cleared on
// startup by Store.ClearLegacySitePorts.
type SiteHTTP struct {
	Upstream string     `json:"upstream"`
	Paths    []SitePath `json:"paths,omitempty"`
	// Backend selects the outbound protocol to the intranet: "" / "plain"
	// (default) forwards plaintext, "tls" re-encrypts at the edge.
	Backend string `json:"backend,omitempty"`
	// TLSVerify scores the intranet certificate for backend=tls; nil means the
	// default (verify).
	TLSVerify *bool  `json:"tls_verify,omitempty"`
	TLSSNI    string `json:"tls_sni,omitempty"`
}

// EffectiveBackend reports the http block's outbound protocol ("plain" when
// unset, for old rows and older clients).
func (h *SiteHTTP) EffectiveBackend() string {
	if h == nil || strings.TrimSpace(h.Backend) == "" {
		return HTTPSBackendPlain
	}
	return strings.ToLower(strings.TrimSpace(h.Backend))
}

// VerifyOutboundTLS reports whether the edge validates the intranet cert.
func (h *SiteHTTP) VerifyOutboundTLS() bool {
	return h == nil || h.TLSVerify == nil || *h.TLSVerify
}

// EffectiveBackend reports the https block's behaviour ("plain" when unset).
func (h *SiteHTTPS) EffectiveBackend() string {
	if h == nil || strings.TrimSpace(h.Backend) == "" {
		return HTTPSBackendPlain
	}
	return strings.ToLower(strings.TrimSpace(h.Backend))
}

// SiteHTTPS is the TLS entry of a site. Like SiteHTTP it applies on every
// public entry port; the legacy `ports` restriction is no longer stored.
type SiteHTTPS struct {
	Upstream string     `json:"upstream"`
	Backend  string     `json:"backend"`
	Paths    []SitePath `json:"paths,omitempty"`
}

// Tunnel is a routing rule persisted in SQLite. v3 models one exposed unit:
// kind=site (domains + http/https entry blocks) or kind=port (exclusive port).
//
// Mode/Local/PathPrefix are the v2 layout and only exist so the one-off v2→v3
// migration (store.MigrateTunnelsToV3) can read old rows; v3 rows keep them
// empty.
type Tunnel struct {
	ID        string
	Name      string
	ClientID  string
	Kind      string
	Domains   []string
	HTTP      *SiteHTTP
	HTTPS     *SiteHTTPS
	BindPort  *int
	BindAddr  string
	Proto     string
	Upstream  string
	Enabled   bool
	CreatedAt int64
	UpdatedAt int64

	// v2 legacy columns (migration source only).
	Mode       string
	Local      string
	PathPrefix string
}

// IsPort reports whether the tunnel is a port mapping.
func (t Tunnel) IsPort() bool { return t.Kind == TunnelKindPort }

// IsSite reports whether the tunnel is a domain site.
func (t Tunnel) IsSite() bool { return t.Kind == TunnelKindSite }

const tunnelColumns = `id, name, client_id, kind, domains, http_cfg, https_cfg, bind_port, bind_addr,
	proto, upstream, enabled, created_at, updated_at, mode, path_prefix, local`

// CreateTunnel inserts a tunnel.
func (s *Store) CreateTunnel(t Tunnel) error {
	if t.CreatedAt == 0 {
		t.CreatedAt = nowUnix()
	}
	if t.UpdatedAt == 0 {
		t.UpdatedAt = t.CreatedAt
	}
	domains, err := json.Marshal(nonNilStrings(t.Domains))
	if err != nil {
		return fmt.Errorf("encode domains: %w", err)
	}
	httpCfg, err := encodeSiteHTTP(t.HTTP)
	if err != nil {
		return err
	}
	httpsCfg, err := encodeSiteHTTPS(t.HTTPS)
	if err != nil {
		return err
	}
	_, err = s.db.Exec(
		`INSERT INTO tunnels (`+tunnelColumns+`)
		 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
		t.ID, t.Name, t.ClientID, t.Kind, string(domains), httpCfg, httpsCfg,
		nullablePort(t.BindPort), nullableText(t.BindAddr), t.Proto, t.Upstream,
		boolInt(t.Enabled), t.CreatedAt, t.UpdatedAt, "", "", "",
	)
	if isUniqueErr(err) {
		return ErrConflict
	}
	if err != nil {
		return fmt.Errorf("insert tunnel: %w", err)
	}
	return nil
}

// UpdateTunnel replaces mutable fields of a tunnel. Legacy v2 columns are
// always cleared: an updated row is v3 by definition.
func (s *Store) UpdateTunnel(t Tunnel) error {
	domains, err := json.Marshal(nonNilStrings(t.Domains))
	if err != nil {
		return fmt.Errorf("encode domains: %w", err)
	}
	httpCfg, err := encodeSiteHTTP(t.HTTP)
	if err != nil {
		return err
	}
	httpsCfg, err := encodeSiteHTTPS(t.HTTPS)
	if err != nil {
		return err
	}
	res, err := s.db.Exec(
		`UPDATE tunnels SET name = ?, client_id = ?, kind = ?, domains = ?, http_cfg = ?, https_cfg = ?,
		 bind_port = ?, bind_addr = ?, proto = ?, upstream = ?, enabled = ?, updated_at = ?,
		 mode = '', path_prefix = '', local = ''
		 WHERE id = ?`,
		t.Name, t.ClientID, t.Kind, string(domains), httpCfg, httpsCfg,
		nullablePort(t.BindPort), nullableText(t.BindAddr), t.Proto, t.Upstream,
		boolInt(t.Enabled), t.UpdatedAt, t.ID,
	)
	if isUniqueErr(err) {
		return ErrConflict
	}
	if err != nil {
		return fmt.Errorf("update tunnel: %w", err)
	}
	affected, err := res.RowsAffected()
	if err != nil {
		return fmt.Errorf("update tunnel rows: %w", err)
	}
	if affected == 0 {
		return ErrNotFound
	}
	return nil
}

// DeleteTunnel removes a tunnel.
func (s *Store) DeleteTunnel(id string) error {
	res, err := s.db.Exec(`DELETE FROM tunnels WHERE id = ?`, id)
	if err != nil {
		return fmt.Errorf("delete tunnel: %w", err)
	}
	affected, err := res.RowsAffected()
	if err != nil {
		return fmt.Errorf("delete tunnel rows: %w", err)
	}
	if affected == 0 {
		return ErrNotFound
	}
	return nil
}

// GetTunnel returns a tunnel by id.
func (s *Store) GetTunnel(id string) (Tunnel, error) {
	row := s.db.QueryRow(`SELECT `+tunnelColumns+` FROM tunnels WHERE id = ?`, id)
	t, err := scanTunnel(row)
	if errors.Is(err, sql.ErrNoRows) {
		return t, ErrNotFound
	}
	if err != nil {
		return t, fmt.Errorf("get tunnel: %w", err)
	}
	return t, nil
}

// ListTunnels returns all tunnels ordered by creation time.
func (s *Store) ListTunnels() ([]Tunnel, error) {
	rows, err := s.db.Query(`SELECT ` + tunnelColumns + ` FROM tunnels ORDER BY created_at, id`)
	if err != nil {
		return nil, fmt.Errorf("list tunnels: %w", err)
	}
	defer rows.Close()
	out := make([]Tunnel, 0)
	for rows.Next() {
		t, err := scanTunnel(rows)
		if err != nil {
			return nil, fmt.Errorf("scan tunnel: %w", err)
		}
		out = append(out, t)
	}
	return out, rows.Err()
}

// TunnelNameTaken reports whether another tunnel already uses name.
func (s *Store) TunnelNameTaken(name, excludeID string) (bool, error) {
	var id string
	err := s.db.QueryRow(`SELECT id FROM tunnels WHERE name = ?`, name).Scan(&id)
	if errors.Is(err, sql.ErrNoRows) {
		return false, nil
	}
	if err != nil {
		return false, fmt.Errorf("check tunnel name: %w", err)
	}
	return id != excludeID, nil
}

type scanner interface {
	Scan(dest ...any) error
}

func scanTunnel(sc scanner) (Tunnel, error) {
	var (
		t        Tunnel
		bindPort sql.NullInt64
		bindAddr sql.NullString
		proto    sql.NullString
		domains  string
		httpCfg  string
		httpsCfg string
		enabled  int
	)
	if err := sc.Scan(
		&t.ID, &t.Name, &t.ClientID, &t.Kind, &domains, &httpCfg, &httpsCfg,
		&bindPort, &bindAddr, &proto, &t.Upstream, &enabled, &t.CreatedAt, &t.UpdatedAt,
		&t.Mode, &t.PathPrefix, &t.Local,
	); err != nil {
		return t, err
	}
	t.Proto = proto.String
	t.Enabled = enabled != 0
	if bindPort.Valid {
		v := int(bindPort.Int64)
		t.BindPort = &v
	}
	t.BindAddr = bindAddr.String
	t.Domains = []string{}
	if domains != "" && domains != "null" {
		if err := json.Unmarshal([]byte(domains), &t.Domains); err != nil {
			return t, fmt.Errorf("decode domains: %w", err)
		}
	}
	if t.Domains == nil {
		t.Domains = []string{}
	}
	if httpCfg != "" {
		var h SiteHTTP
		if err := json.Unmarshal([]byte(httpCfg), &h); err != nil {
			return t, fmt.Errorf("decode tunnel http block: %w", err)
		}
		t.HTTP = &h
	}
	if httpsCfg != "" {
		var h SiteHTTPS
		if err := json.Unmarshal([]byte(httpsCfg), &h); err != nil {
			return t, fmt.Errorf("decode tunnel https block: %w", err)
		}
		t.HTTPS = &h
	}
	return t, nil
}

func encodeSiteHTTP(h *SiteHTTP) (string, error) {
	if h == nil {
		return "", nil
	}
	data, err := json.Marshal(h)
	if err != nil {
		return "", fmt.Errorf("encode tunnel http block: %w", err)
	}
	return string(data), nil
}

func encodeSiteHTTPS(h *SiteHTTPS) (string, error) {
	if h == nil {
		return "", nil
	}
	data, err := json.Marshal(h)
	if err != nil {
		return "", fmt.Errorf("encode tunnel https block: %w", err)
	}
	return string(data), nil
}

func nonNilStrings(in []string) []string {
	if in == nil {
		return []string{}
	}
	return in
}

func boolInt(b bool) int {
	if b {
		return 1
	}
	return 0
}

func nullablePort(p *int) any {
	if p == nil {
		return nil
	}
	return *p
}

func nullableText(s string) any {
	if s == "" {
		return nil
	}
	return s
}
