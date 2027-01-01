package store

import (
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
)

// Tunnel is a routing rule persisted in SQLite.
type Tunnel struct {
	ID         string
	Name       string
	ClientID   string
	Mode       string
	Proto      string
	BindPort   *int
	BindAddr   string
	Domains    []string
	PathPrefix string
	Local      string
	Enabled    bool
	CreatedAt  int64
	UpdatedAt  int64
}

const tunnelColumns = `id, name, client_id, mode, proto, bind_port, bind_addr, domains, path_prefix, local, enabled, created_at, updated_at`

// CreateTunnel inserts a tunnel.
func (s *Store) CreateTunnel(t Tunnel) error {
	if t.CreatedAt == 0 {
		t.CreatedAt = nowUnix()
	}
	if t.UpdatedAt == 0 {
		t.UpdatedAt = t.CreatedAt
	}
	domains, err := json.Marshal(t.Domains)
	if err != nil {
		return fmt.Errorf("encode domains: %w", err)
	}
	_, err = s.db.Exec(
		`INSERT INTO tunnels (id, name, client_id, mode, proto, bind_port, bind_addr, domains, path_prefix, local, enabled, created_at, updated_at)
		 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
		t.ID, t.Name, t.ClientID, t.Mode, t.Proto, nullablePort(t.BindPort), nullableText(t.BindAddr),
		string(domains), t.PathPrefix, t.Local, boolInt(t.Enabled), t.CreatedAt, t.UpdatedAt,
	)
	if isUniqueErr(err) {
		return ErrConflict
	}
	if err != nil {
		return fmt.Errorf("insert tunnel: %w", err)
	}
	return nil
}

// UpdateTunnel replaces mutable fields of a tunnel.
func (s *Store) UpdateTunnel(t Tunnel) error {
	domains, err := json.Marshal(t.Domains)
	if err != nil {
		return fmt.Errorf("encode domains: %w", err)
	}
	res, err := s.db.Exec(
		`UPDATE tunnels SET name = ?, client_id = ?, mode = ?, proto = ?, bind_port = ?, bind_addr = ?, domains = ?,
		 path_prefix = ?, local = ?, enabled = ?, updated_at = ? WHERE id = ?`,
		t.Name, t.ClientID, t.Mode, t.Proto, nullablePort(t.BindPort), nullableText(t.BindAddr),
		string(domains), t.PathPrefix, t.Local, boolInt(t.Enabled), t.UpdatedAt, t.ID,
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
		domains  string
		enabled  int
	)
	if err := sc.Scan(
		&t.ID, &t.Name, &t.ClientID, &t.Mode, &t.Proto, &bindPort, &bindAddr, &domains,
		&t.PathPrefix, &t.Local, &enabled, &t.CreatedAt, &t.UpdatedAt,
	); err != nil {
		return t, err
	}
	t.Enabled = enabled != 0
	if bindPort.Valid {
		v := int(bindPort.Int64)
		t.BindPort = &v
	}
	t.BindAddr = bindAddr.String
	if domains != "" {
		if err := json.Unmarshal([]byte(domains), &t.Domains); err != nil {
			return t, fmt.Errorf("decode domains: %w", err)
		}
	}
	if t.Domains == nil {
		t.Domains = []string{}
	}
	return t, nil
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
