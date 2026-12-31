package api

import (
	"net/http"

	"pierce/pierced/internal/updater"
)

// SetUpdater attaches the auto-update status source for /api/version and SSE.
func (s *Server) SetUpdater(u *updater.Updater) {
	s.updater = u
}

func (s *Server) versionStatus() updater.Status {
	if s.updater != nil {
		return s.updater.Status()
	}
	checkURL := ""
	if s.cfg != nil {
		checkURL = s.cfg.UpdateURL
	}
	return updater.DefaultStatus("", checkURL)
}

func (s *Server) handleVersion(w http.ResponseWriter, _ *http.Request) {
	writeJSON(w, http.StatusOK, struct {
		Version updater.Status `json:"version"`
	}{Version: s.versionStatus()})
}
