package store

import (
	"encoding/json"
	"fmt"
	"strings"
)

// ClearLegacySitePorts removes the long-removed per-site `ports` restriction
// from any stored http/https block. It is retained as part of the tunnel model
// migration: an old site pinned to a since-renumbered entry port would
// otherwise keep a meaningless filter. Rows without a `ports` key are left
// byte-for-byte unchanged, so running it on a current database is a no-op.
func (s *Store) ClearLegacySitePorts() (int, error) {
	rows, err := s.db.Query(`SELECT id, http_cfg, https_cfg FROM tunnels`)
	if err != nil {
		return 0, fmt.Errorf("scan site ports: %w", err)
	}
	defer rows.Close()
	type rec struct{ id, httpCfg, httpsCfg string }
	recs := make([]rec, 0)
	for rows.Next() {
		var r rec
		if err := rows.Scan(&r.id, &r.httpCfg, &r.httpsCfg); err != nil {
			return 0, fmt.Errorf("scan site ports row: %w", err)
		}
		recs = append(recs, r)
	}
	if err := rows.Err(); err != nil {
		return 0, fmt.Errorf("iterate site ports: %w", err)
	}

	changed := 0
	for _, r := range recs {
		httpCfg, hChanged, err := stripJSONKey(r.httpCfg, "ports")
		if err != nil {
			return changed, fmt.Errorf("strip ports from tunnel %s http block: %w", r.id, err)
		}
		httpsCfg, sChanged, err := stripJSONKey(r.httpsCfg, "ports")
		if err != nil {
			return changed, fmt.Errorf("strip ports from tunnel %s https block: %w", r.id, err)
		}
		if !hChanged && !sChanged {
			continue
		}
		if _, err := s.db.Exec(`UPDATE tunnels SET http_cfg = ?, https_cfg = ? WHERE id = ?`,
			httpCfg, httpsCfg, r.id); err != nil {
			return changed, fmt.Errorf("clear tunnel %s ports: %w", r.id, err)
		}
		changed++
	}
	return changed, nil
}

// ClearLegacyDomainPaths removes the removed path-splitting `paths` array from
// stored domain blocks (and old site blocks). It returns how many rows changed
// and is idempotent: rows without `paths` are untouched.
func (s *Store) ClearLegacyDomainPaths() (int, error) {
	rows, err := s.db.Query(`SELECT id, http_cfg FROM tunnels WHERE http_cfg LIKE '%"paths"%'`)
	if err != nil {
		return 0, fmt.Errorf("scan legacy paths: %w", err)
	}
	defer rows.Close()
	type rec struct{ id, httpCfg string }
	recs := make([]rec, 0)
	for rows.Next() {
		var r rec
		if err := rows.Scan(&r.id, &r.httpCfg); err != nil {
			return 0, fmt.Errorf("scan legacy paths row: %w", err)
		}
		recs = append(recs, r)
	}
	if err := rows.Err(); err != nil {
		return 0, fmt.Errorf("iterate legacy paths: %w", err)
	}
	changed := 0
	for _, r := range recs {
		cfg, ok, err := stripJSONKey(r.httpCfg, "paths")
		if err != nil {
			return changed, fmt.Errorf("strip paths from tunnel %s: %w", r.id, err)
		}
		if !ok {
			continue
		}
		if _, err := s.db.Exec(`UPDATE tunnels SET http_cfg = ? WHERE id = ?`, cfg, r.id); err != nil {
			return changed, fmt.Errorf("clear tunnel %s paths: %w", r.id, err)
		}
		changed++
	}
	return changed, nil
}

func stripJSONKey(raw, key string) (string, bool, error) {
	if raw == "" || !strings.Contains(raw, `"`+key+`"`) {
		return raw, false, nil
	}
	var m map[string]any
	if err := json.Unmarshal([]byte(raw), &m); err != nil {
		return raw, false, err
	}
	if _, ok := m[key]; !ok {
		return raw, false, nil
	}
	delete(m, key)
	out, err := json.Marshal(m)
	if err != nil {
		return raw, false, err
	}
	return string(out), true, nil
}
