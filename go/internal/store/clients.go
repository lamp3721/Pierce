package store

import (
	"database/sql"
	"errors"
	"fmt"
)

// Client is a tunnel client credential record. Token is secret and never
// exposed by the REST API. PoolTarget/PoolMax/Direct are per-client overrides
// pushed to the client over CONFIG (nil = inherit the global setting / auto).
type Client struct {
	ID         string
	Name       string
	Token      string
	CreatedAt  int64
	PoolTarget *int
	PoolMax    *int
	Direct     *bool
}

// CreateClient inserts a client.
func (s *Store) CreateClient(c Client) error {
	if c.CreatedAt == 0 {
		c.CreatedAt = nowUnix()
	}
	_, err := s.db.Exec(
		`INSERT INTO clients (id, name, token, created_at) VALUES (?, ?, ?, ?)`,
		c.ID, c.Name, c.Token, c.CreatedAt,
	)
	if isUniqueErr(err) {
		return ErrConflict
	}
	if err != nil {
		return fmt.Errorf("insert client: %w", err)
	}
	return nil
}

const clientColumns = `id, name, token, created_at, pool_target, pool_max, direct`

func scanClient(scan func(dest ...any) error) (Client, error) {
	var (
		c          Client
		poolTarget sql.NullInt64
		poolMax    sql.NullInt64
		direct     sql.NullBool
	)
	if err := scan(&c.ID, &c.Name, &c.Token, &c.CreatedAt, &poolTarget, &poolMax, &direct); err != nil {
		return c, err
	}
	if poolTarget.Valid {
		v := int(poolTarget.Int64)
		c.PoolTarget = &v
	}
	if poolMax.Valid {
		v := int(poolMax.Int64)
		c.PoolMax = &v
	}
	if direct.Valid {
		v := direct.Bool
		c.Direct = &v
	}
	return c, nil
}

// ListClients returns all clients ordered by creation time.
func (s *Store) ListClients() ([]Client, error) {
	rows, err := s.db.Query(`SELECT ` + clientColumns + ` FROM clients ORDER BY created_at, id`)
	if err != nil {
		return nil, fmt.Errorf("list clients: %w", err)
	}
	defer rows.Close()
	out := make([]Client, 0)
	for rows.Next() {
		c, err := scanClient(rows.Scan)
		if err != nil {
			return nil, fmt.Errorf("scan client: %w", err)
		}
		out = append(out, c)
	}
	return out, rows.Err()
}

// GetClient returns a client by id.
func (s *Store) GetClient(id string) (Client, error) {
	c, err := scanClient(s.db.QueryRow(`SELECT `+clientColumns+` FROM clients WHERE id = ?`, id).Scan)
	if errors.Is(err, sql.ErrNoRows) {
		return c, ErrNotFound
	}
	if err != nil {
		return c, fmt.Errorf("get client: %w", err)
	}
	return c, nil
}

// UpdateClientConfig replaces the per-client overrides (nil = inherit/auto).
func (s *Store) UpdateClientConfig(id string, poolTarget, poolMax *int, direct *bool) error {
	res, err := s.db.Exec(
		`UPDATE clients SET pool_target = ?, pool_max = ?, direct = ? WHERE id = ?`,
		poolTarget, poolMax, direct, id,
	)
	if err != nil {
		return fmt.Errorf("update client config: %w", err)
	}
	affected, err := res.RowsAffected()
	if err != nil {
		return fmt.Errorf("update client rows: %w", err)
	}
	if affected == 0 {
		return ErrNotFound
	}
	return nil
}

// DeleteClient removes a client and its tunnels.
func (s *Store) DeleteClient(id string) error {
	tx, err := s.db.Begin()
	if err != nil {
		return fmt.Errorf("begin delete client: %w", err)
	}
	defer func() { _ = tx.Rollback() }()

	if _, err := tx.Exec(`DELETE FROM tunnels WHERE client_id = ?`, id); err != nil {
		return fmt.Errorf("delete client tunnels: %w", err)
	}
	res, err := tx.Exec(`DELETE FROM clients WHERE id = ?`, id)
	if err != nil {
		return fmt.Errorf("delete client: %w", err)
	}
	affected, err := res.RowsAffected()
	if err != nil {
		return fmt.Errorf("delete client rows: %w", err)
	}
	if affected == 0 {
		return ErrNotFound
	}
	if err := tx.Commit(); err != nil {
		return fmt.Errorf("commit delete client: %w", err)
	}
	return nil
}
