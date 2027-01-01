package api

import (
	"net/http"
	"os"
	"path"
	"path/filepath"
	"strings"
)

// handleStatic serves web/dist with a conservative SPA fallback and cache
// headers that avoid stale index.html being served for removed hashed assets.
// Everything under /api is handled by the API mux; unknown /api paths get a
// JSON 404.
func (s *Server) handleStatic(w http.ResponseWriter, r *http.Request) {
	if strings.HasPrefix(r.URL.Path, "/api") {
		writeError(w, http.StatusNotFound, "not_found", "endpoint not found")
		return
	}
	if r.Method != http.MethodGet && r.Method != http.MethodHead {
		w.Header().Set("Allow", "GET, HEAD")
		writeError(w, http.StatusMethodNotAllowed, "method_not_allowed", "method not allowed")
		return
	}
	if s.webDir == "" {
		writeError(w, http.StatusNotFound, "not_found", "web assets not configured")
		return
	}

	clean := path.Clean("/" + r.URL.Path)
	rel := strings.TrimPrefix(clean, "/")
	isAssets := strings.HasPrefix(clean, "/assets/")
	// SPA fallback is navigation-only: no extension and not an assets path.
	canFallback := !isAssets && path.Ext(clean) == ""

	if rel != "" {
		target := filepath.Join(s.webDir, filepath.FromSlash(rel))
		if fi, err := os.Stat(target); err == nil && !fi.IsDir() {
			if isAssets {
				w.Header().Set("Cache-Control", "public, max-age=31536000, immutable")
			} else {
				w.Header().Set("Cache-Control", "no-cache")
			}
			http.ServeFile(w, r, target)
			return
		}
	}

	index := filepath.Join(s.webDir, "index.html")
	if canFallback {
		if fi, err := os.Stat(index); err == nil && !fi.IsDir() {
			w.Header().Set("Cache-Control", "no-cache")
			http.ServeFile(w, r, index)
			return
		}
	}
	writeError(w, http.StatusNotFound, "not_found", "not found")
}
