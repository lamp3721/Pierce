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
	out := make([]ClientDTO, 0, len(clients))
	for _, c := range clients {
		out = append(out, clientDTO(c, state.Stats.Clients))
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
	s.applyConfig()
	state := s.supervisorState()
	writeJSON(w, http.StatusCreated, struct {
		Client ClientDTO `json:"client"`
		Token  string    `json:"token"`
	}{Client: clientDTO(rec, state.Stats.Clients), Token: token})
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
	s.applyConfig()
	writeNoContent(w)
}
