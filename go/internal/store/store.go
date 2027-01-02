// Package store is the SQLite persistence layer for pierced.
// It uses modernc.org/sqlite (pure Go, no cgo).
package store

import (
	"crypto/rand"
	"database/sql"
	"encoding/hex"
	"errors"
	"fmt"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"time"

	"golang.org/x/crypto/bcrypt"
	_ "modernc.org/sqlite"
)

// Sentinel errors used by the API layer.
var (
	ErrNotFound = errors.New("not found")
	ErrConflict = errors.New("conflict")
)

// Store wraps the SQLite database.
type Store struct {
	db      *sql.DB
	dataDir string
}

const schema = `
CREATE TABLE IF NOT EXISTS users (
	id            INTEGER PRIMARY KEY AUTOINCREMENT,
	username      TEXT NOT NULL UNIQUE,
	password_hash TEXT NOT NULL,
	created_at    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS clients (
	id          TEXT PRIMARY KEY,
	name        TEXT NOT NULL,
	token       TEXT NOT NULL,
	created_at  INTEGER NOT NULL,
	pool_target INTEGER,
	pool_max    INTEGER,
	direct      INTEGER
);

CREATE TABLE IF NOT EXISTS tunnels (
	id          TEXT PRIMARY KEY,
	name        TEXT NOT NULL UNIQUE,
	client_id   TEXT NOT NULL,
	kind        TEXT NOT NULL DEFAULT '',
	domains     TEXT NOT NULL DEFAULT '[]',
	http_cfg    TEXT NOT NULL DEFAULT '',
	https_cfg   TEXT NOT NULL DEFAULT '',
	bind_port   INTEGER,
	bind_addr   TEXT,
	proto       TEXT NOT NULL DEFAULT '',
	upstream    TEXT NOT NULL DEFAULT '',
	enabled     INTEGER NOT NULL DEFAULT 1,
	created_at  INTEGER NOT NULL,
	updated_at  INTEGER NOT NULL,
	-- v2 layout, read only by the one-off v2 -> v3 migration.
	mode        TEXT NOT NULL DEFAULT '',
	path_prefix TEXT NOT NULL DEFAULT '',
	local       TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_tunnels_client ON tunnels(client_id);

CREATE TABLE IF NOT EXISTS certs (
	id         TEXT PRIMARY KEY,
	domain     TEXT NOT NULL UNIQUE,
	cert_pem   TEXT NOT NULL,
	key_pem    TEXT NOT NULL,
	not_after  INTEGER,
	created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS settings (
	key   TEXT PRIMARY KEY,
	value TEXT NOT NULL
);
`

// Open creates the data directory, opens SQLite and applies the schema.
func Open(dataDir string) (*Store, error) {
	abs, err := filepath.Abs(dataDir)
	if err != nil {
		return nil, fmt.Errorf("resolve data_dir: %w", err)
	}
	// data_dir holds the database, JWT secret and the control socket: keep it
	// owner-only. chmod after MkdirAll so a permissive umask can never widen it
	// (and an existing directory is tightened too).
	if err := os.MkdirAll(abs, 0o700); err != nil {
		return nil, fmt.Errorf("create data_dir: %w", err)
	}
	if err := os.Chmod(abs, 0o700); err != nil {
		return nil, fmt.Errorf("secure data_dir: %w", err)
	}
	certDir := filepath.Join(abs, "certs")
	if err := os.MkdirAll(certDir, 0o700); err != nil {
		return nil, fmt.Errorf("create certs dir: %w", err)
	}
	if err := os.Chmod(certDir, 0o700); err != nil {
		return nil, fmt.Errorf("secure certs dir: %w", err)
	}

	dbPath := filepath.Join(abs, "pierced.db")
	u := &url.URL{Scheme: "file", Path: dbPath}
	q := url.Values{}
	q.Add("_pragma", "busy_timeout(5000)")
	q.Add("_pragma", "foreign_keys(1)")
	q.Add("_pragma", "journal_mode(WAL)")
	u.RawQuery = q.Encode()

	db, err := sql.Open("sqlite", u.String())
	if err != nil {
		return nil, fmt.Errorf("open sqlite: %w", err)
	}
	// A single connection keeps writes serialized and avoids SQLITE_BUSY.
	db.SetMaxOpenConns(1)
	db.SetMaxIdleConns(1)

	if err := db.Ping(); err != nil {
		_ = db.Close()
		return nil, fmt.Errorf("ping sqlite: %w", err)
	}
	if _, err := db.Exec(schema); err != nil {
		_ = db.Close()
		return nil, fmt.Errorf("apply schema: %w", err)
	}
	// SQLite creates the database and its WAL side files with the process
	// umask. Tighten them explicitly: the main DB holds client tokens and the
	// API credentials. The -wal/-shm files exist after the first WAL write and
	// are recreated with the umask on the next start, where this runs again.
	for _, path := range []string{dbPath, dbPath + "-wal", dbPath + "-shm"} {
		if err := os.Chmod(path, 0o600); err != nil && !os.IsNotExist(err) {
			_ = db.Close()
			return nil, fmt.Errorf("secure sqlite file %s: %w", path, err)
		}
	}

	s := &Store{db: db, dataDir: abs}
	// Lightweight migrations for databases created by earlier versions.
	if err := s.ensureColumn("tunnels", "bind_port", "INTEGER"); err != nil {
		_ = db.Close()
		return nil, err
	}
	if err := s.ensureColumn("tunnels", "proto", "TEXT"); err != nil {
		_ = db.Close()
		return nil, err
	}
	if err := s.ensureColumn("tunnels", "bind_addr", "TEXT"); err != nil {
		_ = db.Close()
		return nil, err
	}
	if err := s.ensureColumn("tunnels", "kind", "TEXT NOT NULL DEFAULT ''"); err != nil {
		_ = db.Close()
		return nil, err
	}
	if err := s.ensureColumn("tunnels", "http_cfg", "TEXT NOT NULL DEFAULT ''"); err != nil {
		_ = db.Close()
		return nil, err
	}
	if err := s.ensureColumn("tunnels", "https_cfg", "TEXT NOT NULL DEFAULT ''"); err != nil {
		_ = db.Close()
		return nil, err
	}
	if err := s.ensureColumn("tunnels", "upstream", "TEXT NOT NULL DEFAULT ''"); err != nil {
		_ = db.Close()
		return nil, err
	}
	if err := s.ensureColumn("clients", "pool_target", "INTEGER"); err != nil {
		_ = db.Close()
		return nil, err
	}
	if err := s.ensureColumn("clients", "pool_max", "INTEGER"); err != nil {
		_ = db.Close()
		return nil, err
	}
	if err := s.ensureColumn("clients", "direct", "INTEGER"); err != nil {
		_ = db.Close()
		return nil, err
	}
	// schema_version is owned by the tunnel model migration
	// (store.MigrateTunnelsToV3): it records the v3 tunnel model so the v2
	// conversion runs exactly once. Do not bump it here.
	return s, nil
}

func (s *Store) ensureColumn(table, column, decl string) error {
	rows, err := s.db.Query("PRAGMA table_info(" + table + ")")
	if err != nil {
		return fmt.Errorf("inspect %s schema: %w", table, err)
	}
	found := false
	for rows.Next() {
		var (
			cid       int
			name      string
			ctype     string
			notNull   int
			dfltValue sql.NullString
			pk        int
		)
		if err := rows.Scan(&cid, &name, &ctype, &notNull, &dfltValue, &pk); err != nil {
			_ = rows.Close()
			return fmt.Errorf("scan %s schema: %w", table, err)
		}
		if name == column {
			found = true
		}
	}
	if err := rows.Err(); err != nil {
		_ = rows.Close()
		return fmt.Errorf("inspect %s schema: %w", table, err)
	}
	_ = rows.Close()
	if found {
		return nil
	}
	if _, err := s.db.Exec("ALTER TABLE " + table + " ADD COLUMN " + column + " " + decl); err != nil {
		return fmt.Errorf("add column %s.%s: %w", table, column, err)
	}
	return nil
}

// Close closes the database.
func (s *Store) Close() error { return s.db.Close() }

// DataDir returns the absolute data directory.
func (s *Store) DataDir() string { return s.dataDir }

// DB exposes the underlying handle for tests/diagnostics.
func (s *Store) DB() *sql.DB { return s.db }

// EnsureAdmin seeds the initial admin account when the users table is empty.
// It returns true when the account was created.
func (s *Store) EnsureAdmin(username, password string) (bool, error) {
	var count int
	if err := s.db.QueryRow(`SELECT COUNT(*) FROM users`).Scan(&count); err != nil {
		return false, fmt.Errorf("count users: %w", err)
	}
	if count > 0 {
		return false, nil
	}
	hash, err := bcrypt.GenerateFromPassword([]byte(password), bcrypt.DefaultCost)
	if err != nil {
		return false, fmt.Errorf("hash admin password: %w", err)
	}
	_, err = s.db.Exec(
		`INSERT INTO users (username, password_hash, created_at) VALUES (?, ?, ?)`,
		username, string(hash), nowUnix(),
	)
	if err != nil {
		return false, fmt.Errorf("insert admin: %w", err)
	}
	return true, nil
}

// GetUser returns the bcrypt hash for username.
func (s *Store) GetUser(username string) (string, bool, error) {
	var hash string
	err := s.db.QueryRow(`SELECT password_hash FROM users WHERE username = ?`, username).Scan(&hash)
	if errors.Is(err, sql.ErrNoRows) {
		return "", false, nil
	}
	if err != nil {
		return "", false, fmt.Errorf("get user: %w", err)
	}
	return hash, true, nil
}

// UpdatePassword replaces the bcrypt hash for username.
func (s *Store) UpdatePassword(username, passwordHash string) error {
	res, err := s.db.Exec(`UPDATE users SET password_hash = ? WHERE username = ?`, passwordHash, username)
	if err != nil {
		return fmt.Errorf("update password: %w", err)
	}
	affected, err := res.RowsAffected()
	if err != nil {
		return fmt.Errorf("update password rows: %w", err)
	}
	if affected == 0 {
		return ErrNotFound
	}
	return nil
}

// GetSetting reads a settings value.
func (s *Store) GetSetting(key string) (string, bool, error) {
	var v string
	err := s.db.QueryRow(`SELECT value FROM settings WHERE key = ?`, key).Scan(&v)
	if errors.Is(err, sql.ErrNoRows) {
		return "", false, nil
	}
	if err != nil {
		return "", false, fmt.Errorf("get setting %q: %w", key, err)
	}
	return v, true, nil
}

// SetSetting upserts a settings value.
func (s *Store) SetSetting(key, value string) error {
	_, err := s.db.Exec(
		`INSERT INTO settings (key, value) VALUES (?, ?)
		 ON CONFLICT(key) DO UPDATE SET value = excluded.value`,
		key, value,
	)
	if err != nil {
		return fmt.Errorf("set setting %q: %w", key, err)
	}
	return nil
}

// RandomHex returns n random bytes encoded as hex (2n characters).
func RandomHex(n int) (string, error) {
	b := make([]byte, n)
	if _, err := rand.Read(b); err != nil {
		return "", fmt.Errorf("read random: %w", err)
	}
	return hex.EncodeToString(b), nil
}

// NewID returns a short random identifier (8 bytes hex).
func NewID() (string, error) { return RandomHex(8) }

// NewToken returns a client credential (32 bytes hex, 64 chars).
func NewToken() (string, error) { return RandomHex(32) }

func nowUnix() int64 { return time.Now().Unix() }

func isUniqueErr(err error) bool {
	if err == nil {
		return false
	}
	return strings.Contains(strings.ToLower(err.Error()), "unique constraint")
}
