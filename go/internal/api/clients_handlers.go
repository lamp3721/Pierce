package api

import (
	"errors"
	"net/http"
	"strings"
	"time"

	"pierce/pierced/internal/store"
)

func (s *Server) handleListClients(w http.ResponseWriter, _ *http.Request) {
	clients, err := s.store.ListClients()
	if err != nil {
		s.log.Error("list clients failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to list clients")
		return
	}
	state := s.supervisorState()
	s.observeClientUpdates(state.Stats)
	out := make([]ClientDTO, 0, len(clients))
	for _, c := range clients {
		out = append(out, clientDTO(c, state.Stats.Clients, s.clientUpdateStatus(c.ID)))
	}
	writeJSON(w, http.StatusOK, struct {
		Clients []ClientDTO `json:"clients"`
	}{Clients: out})
}

func (s *Server) handleCreateClient(w http.ResponseWriter, r *http.Request) {
	var in struct {
		Name string `json:"name"`
	}
	if err := decodeJSON(r, &in); err != nil {
		writeError(w, http.StatusBadRequest, "invalid_request", "invalid JSON body")
		return
	}
	name := strings.TrimSpace(in.Name)
	if name == "" {
		writeError(w, http.StatusBadRequest, "invalid_request", "name is required")
		return
	}
	id, err := store.NewID()
	if err != nil {
		s.log.Error("generate client id failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to generate id")
		return
	}
	token, err := store.NewToken()
	if err != nil {
		s.log.Error("generate client token failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to generate token")
		return
	}
	rec := store.Client{ID: id, Name: name, Token: token, CreatedAt: time.Now().Unix()}
	if err := s.store.CreateClient(rec); err != nil {
		if errors.Is(err, store.ErrConflict) {
			writeError(w, http.StatusConflict, "conflict", "client already exists")
			return
		}
		s.log.Error("create client failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to create client")
		return
	}
	if !s.applyOrFail(w) {
		return
	}
	state := s.supervisorState()
	writeJSON(w, http.StatusCreated, struct {
		Client ClientDTO `json:"client"`
		Token  string    `json:"token"`
	}{Client: clientDTO(rec, state.Stats.Clients, nil), Token: token})
}

func (s *Server) handleDeleteClient(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if err := s.store.DeleteClient(id); err != nil {
		switch {
		case errors.Is(err, store.ErrNotFound):
			writeError(w, http.StatusNotFound, "not_found", "client not found")
		case errors.Is(err, store.ErrConflict):
			writeError(w, http.StatusConflict, "conflict", "client still has tunnels")
		default:
			s.log.Error("delete client failed", "err", err)
			writeError(w, http.StatusInternalServerError, "internal_error", "failed to delete client")
		}
		return
	}
	if s.clientUpdates != nil {
		s.clientUpdates.Delete(id)
	}
	if !s.applyOrFail(w) {
		return
	}
	writeNoContent(w)
}

// handleUpdateClient replaces the per-client config overrides that the server
// pushes to the client over CONFIG (pool sizes and forced bound-direct).
// Omitted/null fields mean "inherit the global setting" / "auto".
func (s *Server) handleUpdateClient(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	var in struct {
		PoolTarget *int  `json:"pool_target"`
		PoolMax    *int  `json:"pool_max"`
		Direct     *bool `json:"direct"`
	}
	if err := decodeJSON(r, &in); err != nil {
		writeError(w, http.StatusBadRequest, "invalid_request", "invalid JSON body")
		return
	}
	if in.PoolTarget != nil && (*in.PoolTarget < 1 || *in.PoolTarget > 1024) {
		writeError(w, http.StatusBadRequest, "invalid_request", "pool_target must be between 1 and 1024")
		return
	}
	if in.PoolMax != nil && (*in.PoolMax < 1 || *in.PoolMax > 4096) {
		writeError(w, http.StatusBadRequest, "invalid_request", "pool_max must be between 1 and 4096")
		return
	}
	rs, err := s.effectiveSettings()
	if err != nil {
		s.log.Error("load settings failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to load settings")
		return
	}
	target, max := rs.PoolTarget, rs.PoolMax
	if in.PoolTarget != nil {
		target = *in.PoolTarget
	}
	if in.PoolMax != nil {
		max = *in.PoolMax
	}
	if max < target {
		writeError(w, http.StatusBadRequest, "invalid_request", "pool_max must be >= pool_target")
		return
	}
	if err := s.store.UpdateClientConfig(id, in.PoolTarget, in.PoolMax, in.Direct); err != nil {
		if errors.Is(err, store.ErrNotFound) {
			writeError(w, http.StatusNotFound, "not_found", "client not found")
			return
		}
		s.log.Error("update client config failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to update client config")
		return
	}
	if !s.applyOrFail(w) {
		return
	}
	rec, err := s.store.GetClient(id)
	if err != nil {
		s.log.Error("load client failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to load client")
		return
	}
	state := s.supervisorState()
	s.observeClientUpdates(state.Stats)
	writeJSON(w, http.StatusOK, struct {
		Client ClientDTO `json:"client"`
	}{Client: clientDTO(rec, state.Stats.Clients, s.clientUpdateStatus(id))})
}
