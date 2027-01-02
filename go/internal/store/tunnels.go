package store

import (
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
)

// Tunnel kinds (docs/model.md §2).
const (
	TunnelKindDomain = "domain"
	TunnelKindPort   = "port"
)

// SitePath is one L7 path route of a domain's plaintext upstream.
type SitePath struct {
	Prefix   string `json:"prefix"`
	Upstream string `json:"upstream"`
}

// Domain is the domain-routing payload of a kind=domain tunnel. Domains are the
// host names routed to Upstream (plaintext HTTP, with optional path routes) and
// TLSUpstream (TLS passthrough by SNI, never decrypted). TLSUpstream empty means
// the domain does not accept TLS.
type Domain struct {
	Domains     []string   `json:"domains,omitempty"`
	Upstream    string     `json:"upstream"`
	TLSUpstream string     `json:"tls_upstream,omitempty"`
	Paths       []SitePath `json:"paths,omitempty"`
}

// legacySiteHTTP is the v3 site `http` block, read only by the one-off
// site -> domain migration. Ports were already dropped before this model.
type legacySiteHTTP struct {
	Upstream string     `json:"upstream"`
	Paths    []SitePath `json:"paths,omitempty"`
	Backend  string     `json:"backend,omitempty"`
}

// legacySiteHTTPS is the v3 site `https` block (migration source only).
type legacySiteHTTPS struct {
	Upstream string     `json:"upstream"`
	Backend  string     `json:"backend,omitempty"`
	Paths    []SitePath `json:"paths,omitempty"`
}

// Tunnel is a routing rule persisted in SQLite. There are two primitives:
// kind=domain (domain routing) and kind=port (exclusive port passthrough).
//
// Mode/Local/PathPrefix are the v2 layout and only exist so the one-off
// migration (store.MigrateTunnels) can read old rows; new rows keep them empty.
// legacyHTTP/legacyHTTPS are populated for the old kind=site rows during that
// same migration and are never written back.
type Tunnel struct {
	ID        string
	Name      string
	ClientID  string
	Kind      string
	Domain    *Domain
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

	// v3 site blocks (migration source only).
	legacyHTTP  *legacySiteHTTP
	legacyHTTPS *legacySiteHTTPS
}

// IsPort reports whether the tunnel is a port mapping.
func (t Tunnel) IsPort() bool { return t.Kind == TunnelKindPort }

// IsDomain reports whether the tunnel is a domain route.
func (t Tunnel) IsDomain() bool { return t.Kind == TunnelKindDomain }

// IsLegacySite reports whether the row still uses the removed kind=site model.
func (t Tunnel) IsLegacySite() bool { return t.Kind == "site" }

// DomainList returns the routed host names (nil for port rows).
func (t Tunnel) DomainList() []string {
	if t.Domain == nil {
		return nil
	}
	return t.Domain.Domains
}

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
	domains, httpCfg, httpsCfg, upstream, err := encodeTunnelConfig(t)
	if err != nil {
		return err
	}
	_, err = s.db.Exec(
		`INSERT INTO tunnels (`+tunnelColumns+`)
		 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
		t.ID, t.Name, t.ClientID, t.Kind, domains, httpCfg, httpsCfg,
		nullablePort(t.BindPort), nullableText(t.BindAddr), t.Proto, upstream,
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

// UpdateTunnel replaces the mutable fields of a tunnel. Legacy v2 columns are
// always cleared: an updated row is current-model by definition.
func (s *Store) UpdateTunnel(t Tunnel) error {
	domains, httpCfg, httpsCfg, upstream, err := encodeTunnelConfig(t)
	if err != nil {
		return err
	}
	res, err := s.db.Exec(
		`UPDATE tunnels SET name = ?, client_id = ?, kind = ?, domains = ?, http_cfg = ?, https_cfg = ?,
		 bind_port = ?, bind_addr = ?, proto = ?, upstream = ?, enabled = ?, updated_at = ?,
		 mode = '', path_prefix = '', local = ''
		 WHERE id = ?`,
		t.Name, t.ClientID, t.Kind, domains, httpCfg, httpsCfg,
		nullablePort(t.BindPort), nullableText(t.BindAddr), t.Proto, upstream,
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

// encodeTunnelConfig renders the persisted columns. Domain rows keep their
// payload (including domains) in http_cfg, mirror the host list into the
// domains column for inspection, and leave https_cfg empty.
func encodeTunnelConfig(t Tunnel) (domains, httpCfg, httpsCfg, upstream string, err error) {
	if t.IsPort() {
		upstream = t.Upstream
	}
	if t.Domain == nil {
		domains = "[]"
		return domains, "", "", upstream, nil
	}
	domains = string(mustJSON(nonNilStrings(t.Domain.Domains)))
	data, err := json.Marshal(t.Domain)
	if err != nil {
		return "", "", "", "", fmt.Errorf("encode tunnel domain: %w", err)
	}
	upstream = t.Domain.Upstream
	return domains, string(data), "", upstream, nil
}

func mustJSON(v any) []byte {
	b, err := json.Marshal(v)
	if err != nil {
		// v is always a []string here; a failure is impossible.
		return []byte("[]")
	}
	return b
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

	hosts := decodeDomains(domains)
	switch {
	case t.IsDomain():
		if httpCfg != "" {
			var d Domain
			if err := json.Unmarshal([]byte(httpCfg), &d); err != nil {
				return t, fmt.Errorf("decode tunnel domain: %w", err)
			}
			if len(d.Domains) == 0 {
				d.Domains = hosts
			}
			t.Domain = &d
		} else {
			t.Domain = &Domain{Domains: hosts}
		}
	case t.IsLegacySite() || strings.TrimSpace(t.Mode) != "":
		if httpCfg != "" {
			var h legacySiteHTTP
			if err := json.Unmarshal([]byte(httpCfg), &h); err != nil {
				return t, fmt.Errorf("decode tunnel http block: %w", err)
			}
			t.legacyHTTP = &h
		}
		if httpsCfg != "" {
			var h legacySiteHTTPS
			if err := json.Unmarshal([]byte(httpsCfg), &h); err != nil {
				return t, fmt.Errorf("decode tunnel https block: %w", err)
			}
			t.legacyHTTPS = &h
		}
		// Keep the legacy host list so the migration can build Domain.Domains.
		t.Domain = &Domain{Domains: hosts}
	}
	return t, nil
}

func decodeDomains(raw string) []string {
	out := []string{}
	if raw == "" || raw == "null" {
		return out
	}
	if err := json.Unmarshal([]byte(raw), &out); err != nil {
		return []string{}
	}
	if out == nil {
		return []string{}
	}
	return out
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
