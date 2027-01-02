package store

import (
	"encoding/json"
	"fmt"
	"strings"
)

// ClearLegacySitePorts removes the v3.2 per-site `ports` restriction from the
// stored http/https blocks. The console no longer exposes port selection and a
// site now applies on every public entry port, so a leftover list is not just
// meaningless but actively harmful: an old site pinned to a since-renumbered
// entry port stops matching and 404s with no way to fix it in the UI.
//
// It rewrites only rows whose JSON still carries a `ports` key and returns how
// many rows changed. Running on a clean database is a no-op (returns 0), so it
// is safe on every start.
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
		httpCfg, hChanged, err := clearBlockPorts(r.httpCfg, func(raw string) (string, error) {
			var h SiteHTTP
			if err := json.Unmarshal([]byte(raw), &h); err != nil {
				return "", fmt.Errorf("decode tunnel %s http block: %w", r.id, err)
			}
			return encodeSiteHTTP(&h)
		})
		if err != nil {
			return changed, err
		}
		httpsCfg, sChanged, err := clearBlockPorts(r.httpsCfg, func(raw string) (string, error) {
			var h SiteHTTPS
			if err := json.Unmarshal([]byte(raw), &h); err != nil {
				return "", fmt.Errorf("decode tunnel %s https block: %w", r.id, err)
			}
			return encodeSiteHTTPS(&h)
		})
		if err != nil {
			return changed, err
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

// clearBlockPorts re-encodes one block without its legacy `ports` key.
func clearBlockPorts(raw string, reencode func(string) (string, error)) (string, bool, error) {
	if raw == "" || !strings.Contains(raw, `"ports"`) {
		return raw, false, nil
	}
	enc, err := reencode(raw)
	if err != nil {
		return raw, false, err
	}
	return enc, true, nil
}
