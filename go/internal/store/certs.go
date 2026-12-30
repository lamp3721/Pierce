package store

import (
	"database/sql"
	"errors"
	"fmt"
)

// Cert is a stored TLS certificate/key pair (PEM).
type Cert struct {
	ID        string
	Domain    string
	CertPEM   string
	KeyPEM    string
	NotAfter  *int64
	CreatedAt int64
}

// CreateCert inserts a certificate record.
func (s *Store) CreateCert(c Cert) error {
	if c.CreatedAt == 0 {
		c.CreatedAt = nowUnix()
	}
	_, err := s.db.Exec(
		`INSERT INTO certs (id, domain, cert_pem, key_pem, not_after, created_at) VALUES (?, ?, ?, ?, ?, ?)`,
		c.ID, c.Domain, c.CertPEM, c.KeyPEM, nullableInt(c.NotAfter), c.CreatedAt,
	)
	if isUniqueErr(err) {
		return ErrConflict
	}
	if err != nil {
		return fmt.Errorf("insert cert: %w", err)
	}
	return nil
}

// ListCerts returns all certificates ordered by creation time.
func (s *Store) ListCerts() ([]Cert, error) {
	rows, err := s.db.Query(`SELECT id, domain, cert_pem, key_pem, not_after, created_at FROM certs ORDER BY created_at, id`)
	if err != nil {
		return nil, fmt.Errorf("list certs: %w", err)
	}
	defer rows.Close()
	out := make([]Cert, 0)
	for rows.Next() {
		c, err := scanCert(rows)
		if err != nil {
			return nil, fmt.Errorf("scan cert: %w", err)
		}
		out = append(out, c)
	}
	return out, rows.Err()
}

// GetCert returns a certificate by id.
func (s *Store) GetCert(id string) (Cert, error) {
	row := s.db.QueryRow(`SELECT id, domain, cert_pem, key_pem, not_after, created_at FROM certs WHERE id = ?`, id)
	c, err := scanCert(row)
	if errors.Is(err, sql.ErrNoRows) {
		return c, ErrNotFound
	}
	if err != nil {
		return c, fmt.Errorf("get cert: %w", err)
	}
	return c, nil
}

// DeleteCert removes a certificate.
func (s *Store) DeleteCert(id string) error {
	res, err := s.db.Exec(`DELETE FROM certs WHERE id = ?`, id)
	if err != nil {
		return fmt.Errorf("delete cert: %w", err)
	}
	affected, err := res.RowsAffected()
	if err != nil {
		return fmt.Errorf("delete cert rows: %w", err)
	}
	if affected == 0 {
		return ErrNotFound
	}
	return nil
}

// CertDomainTaken reports whether a certificate already exists for domain
// (compared case-insensitively).
func (s *Store) CertDomainTaken(domain string) (bool, error) {
	var id string
	err := s.db.QueryRow(`SELECT id FROM certs WHERE LOWER(domain) = LOWER(?)`, domain).Scan(&id)
	if errors.Is(err, sql.ErrNoRows) {
		return false, nil
	}
	if err != nil {
		return false, fmt.Errorf("check cert domain: %w", err)
	}
	return true, nil
}

func scanCert(sc scanner) (Cert, error) {
	var (
		c        Cert
		notAfter sql.NullInt64
	)
	if err := sc.Scan(&c.ID, &c.Domain, &c.CertPEM, &c.KeyPEM, &notAfter, &c.CreatedAt); err != nil {
		return c, err
	}
	if notAfter.Valid {
		v := notAfter.Int64
		c.NotAfter = &v
	}
	return c, nil
}

func nullableInt(v *int64) any {
	if v == nil {
		return nil
	}
	return *v
}
