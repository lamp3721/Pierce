package api

import (
	"encoding/json"
	"fmt"
	"net/http"
	"time"

	"pierce/pierced/internal/updater"
)

// handleEvents streams the Overview as SSE `event: stats` every 2 seconds and
// auto-update status changes as `event: version`.
func (s *Server) handleEvents(w http.ResponseWriter, r *http.Request) {
	flusher, ok := w.(http.Flusher)
	if !ok {
		writeError(w, http.StatusInternalServerError, "internal_error", "streaming unsupported")
		return
	}
	h := w.Header()
	h.Set("Content-Type", "text/event-stream")
	h.Set("Cache-Control", "no-cache")
	h.Set("Connection", "keep-alive")
	h.Set("X-Accel-Buffering", "no")
	w.WriteHeader(http.StatusOK)

	sendStats := func() bool {
		ov, err := s.buildOverview()
		if err != nil {
			s.log.Error("build overview for SSE failed", "err", err)
			return true
		}
		data, err := json.Marshal(ov)
		if err != nil {
			s.log.Error("encode overview for SSE failed", "err", err)
			return true
		}
		if _, err := fmt.Fprintf(w, "event: stats\ndata: %s\n\n", data); err != nil {
			return false
		}
		flusher.Flush()
		return true
	}
	sendVersion := func(st updater.Status) bool {
		data, err := json.Marshal(struct {
			Version updater.Status `json:"version"`
		}{Version: st})
		if err != nil {
			s.log.Error("encode version for SSE failed", "err", err)
			return true
		}
		if _, err := fmt.Fprintf(w, "event: version\ndata: %s\n\n", data); err != nil {
			return false
		}
		flusher.Flush()
		return true
	}

	var versionCh <-chan updater.Status
	if s.updater != nil {
		ch, unsubscribe := s.updater.Subscribe()
		defer unsubscribe()
		versionCh = ch
	}

	if !sendStats() {
		return
	}
	if versionCh == nil && !sendVersion(s.versionStatus()) {
		return
	}

	ticker := time.NewTicker(2 * time.Second)
	defer ticker.Stop()
	for {
		select {
		case <-r.Context().Done():
			return
		case <-ticker.C:
			if !sendStats() {
				return
			}
		case st := <-versionCh:
			if !sendVersion(st) {
				return
			}
		}
	}
}
