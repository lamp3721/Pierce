// Package auth implements JWT (HS256) authentication for the pierced REST API.
package auth

import (
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/golang-jwt/jwt/v5"
	"golang.org/x/crypto/bcrypt"
)

// Errors returned by the auth manager.
var (
	ErrInvalidCredentials = errors.New("invalid credentials")
	ErrInvalidToken       = errors.New("invalid token")
	ErrWeakPassword       = errors.New("password too short")
)

// A bcrypt hash used to keep timing similar for unknown usernames.
const dummyHash = "$2a$10$N9qo8uLOickgx2ZMRZoMyeIjZAgcfl7p92ldGxad68LJZdL17lhWy"

// UserStore is the subset of the store needed for login and password changes.
type UserStore interface {
	GetUser(username string) (hash string, ok bool, err error)
	UpdatePassword(username, passwordHash string) error
}

// Manager issues and verifies HS256 JWTs.
type Manager struct {
	secret []byte
	users  UserStore
	ttl    time.Duration
}

// NewManager creates a Manager with the given signing secret.
func NewManager(secret []byte, users UserStore) *Manager {
	return &Manager{secret: secret, users: users, ttl: 24 * time.Hour}
}

// LoadOrCreateSecret loads data_dir/jwt_secret, generating and persisting a
// random 32-byte secret on first start.
func LoadOrCreateSecret(dataDir string) ([]byte, error) {
	if err := os.MkdirAll(dataDir, 0o700); err != nil {
		return nil, fmt.Errorf("create data_dir: %w", err)
	}
	if err := os.Chmod(dataDir, 0o700); err != nil {
		return nil, fmt.Errorf("secure data_dir: %w", err)
	}
	path := filepath.Join(dataDir, "jwt_secret")
	if raw, err := os.ReadFile(path); err == nil {
		// Tighten an existing secret too (old builds / permissive umask).
		_ = os.Chmod(path, 0o600)
		s := strings.TrimSpace(string(raw))
		if dec, err := hex.DecodeString(s); err == nil && len(dec) >= 32 {
			return dec, nil
		}
		if len(raw) >= 32 {
			return raw, nil
		}
	} else if !os.IsNotExist(err) {
		return nil, fmt.Errorf("read jwt secret: %w", err)
	}

	secret := make([]byte, 32)
	if _, err := rand.Read(secret); err != nil {
		return nil, fmt.Errorf("generate jwt secret: %w", err)
	}
	tmp := path + ".tmp"
	if err := os.WriteFile(tmp, []byte(hex.EncodeToString(secret)+"\n"), 0o600); err != nil {
		return nil, fmt.Errorf("write jwt secret: %w", err)
	}
	// 0600 is already the narrowest mode, but chmod explicitly so the result
	// does not depend on the process umask.
	if err := os.Chmod(tmp, 0o600); err != nil {
		_ = os.Remove(tmp)
		return nil, fmt.Errorf("secure jwt secret: %w", err)
	}
	if err := os.Rename(tmp, path); err != nil {
		_ = os.Remove(tmp)
		return nil, fmt.Errorf("persist jwt secret: %w", err)
	}
	return secret, nil
}

// Authenticate verifies username/password and returns a signed JWT.
func (m *Manager) Authenticate(username, password string) (string, error) {
	hash, ok, err := m.users.GetUser(username)
	if err != nil {
		return "", fmt.Errorf("lookup user: %w", err)
	}
	if !ok {
		// Constant-ish time: still run a bcrypt comparison.
		_ = bcrypt.CompareHashAndPassword([]byte(dummyHash), []byte(password))
		return "", ErrInvalidCredentials
	}
	if err := bcrypt.CompareHashAndPassword([]byte(hash), []byte(password)); err != nil {
		return "", ErrInvalidCredentials
	}
	return m.IssueToken(username)
}

// IssueToken signs a token for username.
func (m *Manager) IssueToken(username string) (string, error) {
	now := time.Now()
	claims := jwt.RegisteredClaims{
		Subject:   username,
		Issuer:    "pierced",
		IssuedAt:  jwt.NewNumericDate(now),
		NotBefore: jwt.NewNumericDate(now),
		ExpiresAt: jwt.NewNumericDate(now.Add(m.ttl)),
	}
	tok := jwt.NewWithClaims(jwt.SigningMethodHS256, claims)
	signed, err := tok.SignedString(m.secret)
	if err != nil {
		return "", fmt.Errorf("sign token: %w", err)
	}
	return signed, nil
}

// ChangePassword verifies the old password and stores a bcrypt hash of the
// new one. The new password must be at least 8 characters.
func (m *Manager) ChangePassword(username, oldPassword, newPassword string) error {
	if len(newPassword) < 8 {
		return ErrWeakPassword
	}
	hash, ok, err := m.users.GetUser(username)
	if err != nil {
		return fmt.Errorf("lookup user: %w", err)
	}
	if !ok {
		_ = bcrypt.CompareHashAndPassword([]byte(dummyHash), []byte(oldPassword))
		return ErrInvalidCredentials
	}
	if err := bcrypt.CompareHashAndPassword([]byte(hash), []byte(oldPassword)); err != nil {
		return ErrInvalidCredentials
	}
	newHash, err := bcrypt.GenerateFromPassword([]byte(newPassword), bcrypt.DefaultCost)
	if err != nil {
		return fmt.Errorf("hash new password: %w", err)
	}
	if err := m.users.UpdatePassword(username, string(newHash)); err != nil {
		return fmt.Errorf("update password: %w", err)
	}
	return nil
}

// ParseToken validates a token and returns its subject (username).
func (m *Manager) ParseToken(raw string) (string, error) {
	claims := &jwt.RegisteredClaims{}
	tok, err := jwt.ParseWithClaims(raw, claims, func(t *jwt.Token) (any, error) {
		if t.Method != jwt.SigningMethodHS256 {
			return nil, fmt.Errorf("unexpected signing method %q", t.Method.Alg())
		}
		return m.secret, nil
	}, jwt.WithValidMethods([]string{"HS256"}))
	if err != nil || !tok.Valid || claims.Subject == "" {
		return "", ErrInvalidToken
	}
	return claims.Subject, nil
}
