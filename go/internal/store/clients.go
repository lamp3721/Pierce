package store

import (
	"database/sql"
	"errors"
	"fmt"
)

// Client is a tunnel client credential record. Token is secret and never
// exposed by the REST API.
type Client struct {
	ID        string
	Name      string
	Token     string
	CreatedAt int64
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

// ListClients returns all clients ordered by creation time.
func (s *Store) ListClients() ([]Client, error) {
	rows, err := s.db.Query(`SELECT id, name, token, created_at FROM clients ORDER BY created_at, id`)
	if err != nil {
		return nil, fmt.Errorf("list clients: %w", err)
	}
	defer rows.Close()
	out := make([]Client, 0)
	for rows.Next() {
		var c Client
		if err := rows.Scan(&c.ID, &c.Name, &c.Token, &c.CreatedAt); err != nil {
			return nil, fmt.Errorf("scan client: %w", err)
		}
		out = append(out, c)
	}
	return out, rows.Err()
}

// GetClient returns a client by id.
func (s *Store) GetClient(id string) (Client, error) {
	var c Client
	err := s.db.QueryRow(`SELECT id, name, token, created_at FROM clients WHERE id = ?`, id).
		Scan(&c.ID, &c.Name, &c.Token, &c.CreatedAt)
	if errors.Is(err, sql.ErrNoRows) {
		return c, ErrNotFound
	}
	if err != nil {
		return c, fmt.Errorf("get client: %w", err)
	}
	return c, nil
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
