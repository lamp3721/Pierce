package api

import (
	"fmt"
	"net/http"
	"os"
	"path"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"encoding/json"

	"pierce/pierced/internal/logstore"
	"pierce/pierced/internal/updater"
)

// mustJSON renders v for an SSE data line.
func mustJSON(v any) string {
	data, err := json.Marshal(v)
	if err != nil {
		return "{}"
	}
	return string(data)
}

// scanUpdateDir indexes the self-hosted release archives in dir.
func scanUpdateDir(dir string) (*updater.LocalIndex, error) {
	return updater.ScanLocal(dir)
}

// defaultLogLimit / maxLogLimit bound GET /api/logs.
const (
	defaultLogLimit = 200
	maxLogLimit     = 2000
)

// SetLogs attaches the shared log ring (the same instance the main logger
// writes into, so control-plane and data-plane lines both show up).
func (s *Server) SetLogs(ring *logstore.Ring) {
	s.logs = ring
}

// handleLogs serves GET /api/logs?limit=&level=&since=.
func (s *Server) handleLogs(w http.ResponseWriter, r *http.Request) {
	limit := defaultLogLimit
	if raw := strings.TrimSpace(r.URL.Query().Get("limit")); raw != "" {
		n, err := strconv.Atoi(raw)
		if err != nil || n < 1 {
			writeError(w, http.StatusBadRequest, "invalid_request", "limit must be a positive integer")
			return
		}
		if n > maxLogLimit {
			n = maxLogLimit
		}
		limit = n
	}
	level := strings.TrimSpace(r.URL.Query().Get("level"))
	if _, ok := logstore.ParseLevel(level); level != "" && !ok {
		writeError(w, http.StatusBadRequest, "invalid_request", "level must be one of debug|info|warn|error")
		return
	}
	var since int64
	if raw := strings.TrimSpace(r.URL.Query().Get("since")); raw != "" {
		n, err := strconv.ParseInt(raw, 10, 64)
		if err != nil || n < 0 {
			writeError(w, http.StatusBadRequest, "invalid_request", "since must be a unix timestamp")
			return
		}
		since = n
	}

	lines := s.logs.Query(limit, level, since)
	writeJSON(w, http.StatusOK, struct {
		Lines []logstore.Line `json:"lines"`
	}{Lines: lines})
}

// handleLogsFollow streams new log lines as SSE (`event: log`). It sends the
// matching backlog first so a freshly opened console is not blank.
func (s *Server) handleLogsFollow(w http.ResponseWriter, r *http.Request) {
	flusher, ok := w.(http.Flusher)
	if !ok {
		writeError(w, http.StatusInternalServerError, "internal_error", "streaming unsupported")
		return
	}
	level := strings.TrimSpace(r.URL.Query().Get("level"))
	if _, ok := logstore.ParseLevel(level); level != "" && !ok {
		writeError(w, http.StatusBadRequest, "invalid_request", "level must be one of debug|info|warn|error")
		return
	}
	minRank, filter := logstore.ParseLevel(level)

	h := w.Header()
	h.Set("Content-Type", "text/event-stream")
	h.Set("Cache-Control", "no-cache")
	h.Set("Connection", "keep-alive")
	h.Set("X-Accel-Buffering", "no")
	w.WriteHeader(http.StatusOK)
	// Flush the headers immediately: a client that waits for the response must
	// not block until the first line or the first ping arrives.
	flusher.Flush()

	writeLine := func(l logstore.Line) bool {
		if filter && logstore.LevelRank(l.Level) < minRank {
			return true
		}
		if _, err := fmt.Fprintf(w, "event: log\ndata: %s\n\n", mustJSON(l)); err != nil {
			return false
		}
		flusher.Flush()
		return true
	}

	// Subscribe before replaying the backlog so no line can slip between the
	// snapshot and the live stream.
	ch, unsubscribe := s.logs.Subscribe()
	defer unsubscribe()

	for _, l := range s.logs.Query(defaultLogLimit, level, 0) {
		if !writeLine(l) {
			return
		}
	}

	ping := time.NewTicker(20 * time.Second)
	defer ping.Stop()
	for {
		select {
		case <-r.Context().Done():
			return
		case l := <-ch:
			if !writeLine(l) {
				return
			}
		case <-ping.C:
			if _, err := fmt.Fprint(w, ": ping\n\n"); err != nil {
				return
			}
			flusher.Flush()
		}
	}
}

// updateDir returns the effective self-hosted update directory (console
// settings override the TOML default).
func (s *Server) updateDir() string {
	if rs, err := s.effectiveSettings(); err == nil {
		return strings.TrimSpace(rs.UpdateDir)
	}
	if s.cfg == nil {
		return ""
	}
	return strings.TrimSpace(s.cfg.UpdateDir)
}

// updateBaseURL resolves the public root for download URLs: the effective
// update_base_url wins, otherwise it is derived from the current request.
func (s *Server) updateBaseURL(r *http.Request) string {
	base := ""
	if rs, err := s.effectiveSettings(); err == nil {
		base = strings.TrimSpace(rs.UpdateBaseURL)
	} else if s.cfg != nil {
		base = strings.TrimSpace(s.cfg.UpdateBaseURL)
	}
	if base != "" {
		return strings.TrimRight(base, "/")
	}
	scheme := "http"
	if r.TLS != nil {
		scheme = "https"
	}
	if proto := strings.TrimSpace(r.Header.Get("X-Forwarded-Proto")); proto != "" {
		scheme = proto
	}
	host := r.Host
	if host == "" {
		return ""
	}
	return scheme + "://" + host
}

// allowedUpdateSuffix reports whether a file may be served from update_dir.
func allowedUpdateSuffix(name string) bool {
	lower := strings.ToLower(name)
	return strings.HasSuffix(lower, ".tar.gz") ||
		strings.HasSuffix(lower, ".json") ||
		strings.HasSuffix(lower, ".txt")
}

// handleUpdateManifest serves GET /update/manifest.json, generated on the fly
// from the archives in update_dir (never written to disk).
func (s *Server) handleUpdateManifest(w http.ResponseWriter, r *http.Request) {
	dir := s.updateDir()
	if dir == "" {
		writeError(w, http.StatusNotFound, "not_found", "self-hosted updates are disabled (update_dir is empty)")
		return
	}
	index, err := scanUpdateDir(dir)
	if err != nil {
		s.log.Error("scan update dir failed", "dir", dir, "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to scan update_dir")
		return
	}
	if index.Empty() {
		writeError(w, http.StatusNotFound, "not_found", "no release archives in update_dir")
		return
	}
	// The manifest's url_base is handed to clients, so a loopback base (e.g.
	// derived from a console opened at 127.0.0.1) is rejected instead of being
	// advertised as a download address no client can reach.
	base := s.updateBaseURL(r)
	if err := updater.CheckUpdateBaseReachable(base); err != nil {
		writeError(w, http.StatusConflict, "update_base_unreachable", err.Error())
		return
	}
	writeJSON(w, http.StatusOK, index.Manifest(base))
}

// handleUpdateFile serves GET /update/{path...} from update_dir with traversal
// protection and an extension allowlist.
func (s *Server) handleUpdateFile(w http.ResponseWriter, r *http.Request) {
	dir := s.updateDir()
	if dir == "" {
		writeError(w, http.StatusNotFound, "not_found", "self-hosted updates are disabled (update_dir is empty)")
		return
	}
	raw := r.PathValue("path")
	if raw == "" {
		writeError(w, http.StatusNotFound, "not_found", "file not found")
		return
	}
	// Reject traversal and absolute paths before touching the filesystem.
	if strings.Contains(raw, "..") || strings.HasPrefix(raw, "/") || filepath.IsAbs(raw) {
		writeError(w, http.StatusNotFound, "not_found", "file not found")
		return
	}
	clean := path.Clean("/" + raw)
	rel := strings.TrimPrefix(clean, "/")
	if rel == "" || !allowedUpdateSuffix(rel) {
		writeError(w, http.StatusNotFound, "not_found", "file not found")
		return
	}
	target := filepath.Join(dir, filepath.FromSlash(rel))
	// Defence in depth: the resolved path must stay inside update_dir.
	if !withinDir(dir, target) {
		writeError(w, http.StatusNotFound, "not_found", "file not found")
		return
	}
	fi, err := os.Stat(target)
	if err != nil || fi.IsDir() {
		writeError(w, http.StatusNotFound, "not_found", "file not found")
		return
	}
	w.Header().Set("Cache-Control", "public, max-age=300")
	http.ServeFile(w, r, target)
}

// withinDir reports whether target resolves inside base.
func withinDir(base, target string) bool {
	absBase, err := filepath.Abs(base)
	if err != nil {
		return false
	}
	absTarget, err := filepath.Abs(target)
	if err != nil {
		return false
	}
	rel, err := filepath.Rel(absBase, absTarget)
	if err != nil {
		return false
	}
	return rel != ".." && !strings.HasPrefix(rel, ".."+string(filepath.Separator))
}
