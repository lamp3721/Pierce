package api

import (
	"bytes"
	"crypto"
	"crypto/x509"
	"encoding/pem"
	"errors"
	"fmt"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"time"

	"pierce/pierced/internal/store"
)

func (s *Server) handleListCerts(w http.ResponseWriter, _ *http.Request) {
	certs, err := s.store.ListCerts()
	if err != nil {
		s.log.Error("list certs failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to list certs")
		return
	}
	out := make([]CertDTO, 0, len(certs))
	for _, c := range certs {
		out = append(out, certDTO(c))
	}
	writeJSON(w, http.StatusOK, struct {
		Certs []CertDTO `json:"certs"`
	}{Certs: out})
}

func (s *Server) handleCreateCert(w http.ResponseWriter, r *http.Request) {
	var in struct {
		Domain  string `json:"domain"`
		CertPEM string `json:"cert_pem"`
		KeyPEM  string `json:"key_pem"`
	}
	if err := decodeJSON(r, &in); err != nil {
		writeError(w, http.StatusBadRequest, "invalid_request", "invalid JSON body")
		return
	}
	domain := strings.TrimSpace(in.Domain)
	if domain == "" {
		writeError(w, http.StatusBadRequest, "invalid_request", "domain is required")
		return
	}
	if strings.TrimSpace(in.CertPEM) == "" || strings.TrimSpace(in.KeyPEM) == "" {
		writeError(w, http.StatusBadRequest, "invalid_request", "cert_pem and key_pem are required")
		return
	}
	notAfter, err := validateCertKey(in.CertPEM, in.KeyPEM)
	if err != nil {
		writeError(w, http.StatusBadRequest, "invalid_certificate", err.Error())
		return
	}
	taken, err := s.store.CertDomainTaken(domain)
	if err != nil {
		s.log.Error("check cert domain failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to validate domain")
		return
	}
	if taken {
		writeError(w, http.StatusConflict, "conflict", "a certificate for this domain already exists")
		return
	}
	id, err := store.NewID()
	if err != nil {
		s.log.Error("generate cert id failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to generate id")
		return
	}
	if err := writeCertFiles(s.store.DataDir(), id, in.CertPEM, in.KeyPEM); err != nil {
		s.log.Error("write cert files failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to store certificate files")
		return
	}
	na := notAfter
	rec := store.Cert{
		ID:        id,
		Domain:    domain,
		CertPEM:   in.CertPEM,
		KeyPEM:    in.KeyPEM,
		NotAfter:  &na,
		CreatedAt: time.Now().Unix(),
	}
	if err := s.store.CreateCert(rec); err != nil {
		removeCertFiles(s.store.DataDir(), id)
		if errors.Is(err, store.ErrConflict) {
			writeError(w, http.StatusConflict, "conflict", "a certificate for this domain already exists")
			return
		}
		s.log.Error("create cert failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to save certificate")
		return
	}
	if !s.applyOrFail(w) {
		return
	}
	writeJSON(w, http.StatusCreated, certDTO(rec))
}

func (s *Server) handleDeleteCert(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if _, err := s.store.GetCert(id); err != nil {
		if errors.Is(err, store.ErrNotFound) {
			writeError(w, http.StatusNotFound, "not_found", "certificate not found")
			return
		}
		s.log.Error("get cert failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to load certificate")
		return
	}
	if err := s.store.DeleteCert(id); err != nil {
		if errors.Is(err, store.ErrNotFound) {
			writeError(w, http.StatusNotFound, "not_found", "certificate not found")
			return
		}
		s.log.Error("delete cert failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to delete certificate")
		return
	}
	removeCertFiles(s.store.DataDir(), id)
	if !s.applyOrFail(w) {
		return
	}
	writeNoContent(w)
}

// validateCertKey parses the certificate chain and private key with crypto/x509,
// verifies they match, and returns the leaf certificate's not_after (unix).
func validateCertKey(certPEM, keyPEM string) (int64, error) {
	var leaf *x509.Certificate
	rest := []byte(certPEM)
	for {
		block, next := pem.Decode(rest)
		if block == nil {
			break
		}
		rest = next
		if block.Type != "CERTIFICATE" {
			continue
		}
		cert, err := x509.ParseCertificate(block.Bytes)
		if err != nil {
			return 0, fmt.Errorf("parse certificate: %w", err)
		}
		if leaf == nil {
			leaf = cert
		}
	}
	if leaf == nil {
		return 0, errors.New("cert_pem contains no CERTIFICATE block")
	}

	keyBlock, _ := pem.Decode([]byte(keyPEM))
	if keyBlock == nil {
		return 0, errors.New("key_pem contains no PEM block")
	}
	var (
		key any
		err error
	)
	if key, err = x509.ParsePKCS8PrivateKey(keyBlock.Bytes); err != nil {
		if key, err = x509.ParsePKCS1PrivateKey(keyBlock.Bytes); err != nil {
			if key, err = x509.ParseECPrivateKey(keyBlock.Bytes); err != nil {
				return 0, errors.New("invalid or unsupported private key PEM")
			}
		}
	}
	signer, ok := key.(crypto.Signer)
	if !ok {
		return 0, errors.New("private key does not support signing")
	}
	pubDER, err := x509.MarshalPKIXPublicKey(signer.Public())
	if err != nil {
		return 0, fmt.Errorf("encode private key public part: %w", err)
	}
	certPubDER, err := x509.MarshalPKIXPublicKey(leaf.PublicKey)
	if err != nil {
		return 0, fmt.Errorf("encode certificate public key: %w", err)
	}
	if !bytes.Equal(pubDER, certPubDER) {
		return 0, errors.New("certificate and private key do not match")
	}
	return leaf.NotAfter.Unix(), nil
}

func writeCertFiles(dataDir, id, certPEM, keyPEM string) error {
	dir := filepath.Join(dataDir, "certs")
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return err
	}
	if err := os.Chmod(dir, 0o700); err != nil {
		return err
	}
	certFile := filepath.Join(dir, id+".crt")
	keyFile := filepath.Join(dir, id+".key")
	if err := os.WriteFile(certFile, []byte(certPEM), 0o644); err != nil {
		return err
	}
	if err := os.WriteFile(keyFile, []byte(keyPEM), 0o600); err != nil {
		_ = os.Remove(certFile)
		return err
	}
	// Do not let the umask decide the private key mode.
	if err := os.Chmod(keyFile, 0o600); err != nil {
		_ = os.Remove(certFile)
		_ = os.Remove(keyFile)
		return err
	}
	return nil
}

func removeCertFiles(dataDir, id string) {
	dir := filepath.Join(dataDir, "certs")
	_ = os.Remove(filepath.Join(dir, id+".crt"))
	_ = os.Remove(filepath.Join(dir, id+".key"))
}
