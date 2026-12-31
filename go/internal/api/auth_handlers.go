package api

import (
	"errors"
	"net/http"
	"strings"

	"pierce/pierced/internal/auth"
)

func (s *Server) handleLogin(w http.ResponseWriter, r *http.Request) {
	var req struct {
		Username string `json:"username"`
		Password string `json:"password"`
	}
	if err := decodeJSON(r, &req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid_request", "invalid JSON body")
		return
	}
	username := strings.TrimSpace(req.Username)
	if username == "" || req.Password == "" {
		writeError(w, http.StatusBadRequest, "invalid_request", "username and password are required")
		return
	}
	token, err := s.auth.Authenticate(username, req.Password)
	if err != nil {
		if errors.Is(err, auth.ErrInvalidCredentials) {
			writeError(w, http.StatusUnauthorized, "invalid_credentials", "invalid username or password")
			return
		}
		s.log.Error("login failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "authentication failed")
		return
	}
	writeJSON(w, http.StatusOK, struct {
		Token string  `json:"token"`
		User  UserDTO `json:"user"`
	}{Token: token, User: UserDTO{Username: username}})
}

func (s *Server) handleMe(w http.ResponseWriter, r *http.Request) {
	username, ok := auth.UsernameFromContext(r.Context())
	if !ok {
		writeError(w, http.StatusUnauthorized, "unauthorized", "not authenticated")
		return
	}
	writeJSON(w, http.StatusOK, struct {
		User UserDTO `json:"user"`
	}{User: UserDTO{Username: username}})
}

func (s *Server) handleChangePassword(w http.ResponseWriter, r *http.Request) {
	username, ok := auth.UsernameFromContext(r.Context())
	if !ok {
		writeError(w, http.StatusUnauthorized, "unauthorized", "not authenticated")
		return
	}
	var req struct {
		OldPassword string `json:"old_password"`
		NewPassword string `json:"new_password"`
	}
	if err := decodeJSON(r, &req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid_request", "invalid JSON body")
		return
	}
	if req.OldPassword == "" {
		writeError(w, http.StatusBadRequest, "invalid_request", "old_password is required")
		return
	}
	if len(req.NewPassword) < 8 {
		writeError(w, http.StatusBadRequest, "invalid_request", "new_password must be at least 8 characters")
		return
	}
	if err := s.auth.ChangePassword(username, req.OldPassword, req.NewPassword); err != nil {
		switch {
		case errors.Is(err, auth.ErrWeakPassword):
			writeError(w, http.StatusBadRequest, "invalid_request", "new_password must be at least 8 characters")
		case errors.Is(err, auth.ErrInvalidCredentials):
			writeError(w, http.StatusUnauthorized, "invalid_credentials", "old password is incorrect")
		default:
			s.log.Error("change password failed", "err", err)
			writeError(w, http.StatusInternalServerError, "internal_error", "failed to change password")
		}
		return
	}
	writeNoContent(w)
}
