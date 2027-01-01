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

func (s *Server) handleVersionCheck(w http.ResponseWriter, _ *http.Request) {
	if s.updater == nil {
		writeError(w, http.StatusConflict, "update_disabled", "auto-update is not enabled")
		return
	}
	st := s.updater.Status()
	if st.CheckURL == "" {
		writeError(w, http.StatusConflict, "update_disabled", "auto-update is not enabled (update_url is empty)")
		return
	}
	accepted := s.updater.TriggerCheck()
	writeJSON(w, http.StatusAccepted, struct {
		Version  updater.Status `json:"version"`
		Accepted bool           `json:"accepted"`
	}{Version: s.updater.Status(), Accepted: accepted})
}
