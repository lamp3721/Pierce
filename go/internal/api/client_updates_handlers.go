package api

import (
	"errors"
	"fmt"
	"io"
	"net/http"
	"strings"

	"pierce/pierced/internal/store"
	"pierce/pierced/internal/supervisor"
	"pierce/pierced/internal/updater"
)

// clientUpdateSkipped explains why a client was not given an update directive.
type clientUpdateSkipped struct {
	ID      string `json:"id"`
	Reason  string `json:"reason"`
	Message string `json:"message"`
}

// Reasons a client is not given an update directive.
const (
	skipReasonOffline        = "offline"
	skipReasonContainer      = "container"
	skipReasonTargetMismatch = "target_mismatch"

	containerUpdateMessage = "容器部署：请更新镜像并重建容器，不能通过上传客户端包替换容器内二进制"
	offlineUpdateMessage   = "客户端离线"
)

// updateSkipFor checks whether a client may receive this client package.
// An older client that reports neither deploy nor target is allowed: there is
// no known mismatch.
func updateSkipFor(cs supervisor.ClientStats, packageTarget string) (reason, message string, skip bool) {
	if strings.EqualFold(strings.TrimSpace(cs.Deploy), "container") {
		return skipReasonContainer, containerUpdateMessage, true
	}
	clientTarget := strings.TrimSpace(cs.Target)
	packageTarget = strings.TrimSpace(packageTarget)
	if clientTarget != "" && packageTarget != "" && clientTarget != packageTarget {
		return skipReasonTargetMismatch, fmt.Sprintf(
			"target 不匹配：客户端是 %s，上传包是 %s", clientTarget, packageTarget), true
	}
	return "", "", false
}

// onlineClientStats returns the latest stats for a client when it is online.
func (s *Server) onlineClientStats(state supervisor.State, id string) (supervisor.ClientStats, bool) {
	cs, ok := state.Stats.Clients[id]
	return cs, ok && cs.Online
}

// observeClientUpdates advances client update directive lifecycle using the
// latest data-plane snapshot (version match / failed report / timeout).
func (s *Server) observeClientUpdates(snap supervisor.StatsSnapshot) {
	if s.clientUpdates != nil {
		s.clientUpdates.ObserveStats(snap)
	}
}

func (s *Server) clientUpdateStatus(id string) *supervisor.ClientUpdateStatus {
	if s.clientUpdates == nil {
		return nil
	}
	st, ok := s.clientUpdates.Status(id)
	if !ok {
		return nil
	}
	return &st
}

// clientUpdateDirective builds the directive payload for this platform's
// locally uploaded client package. No package in update_dir ->
// updater.ErrUpdateDisabled.
func (s *Server) clientUpdateDirective(r *http.Request) (string, string, supervisor.ClientUpdateDirective, error) {
	if s.updater == nil {
		return "", "", supervisor.ClientUpdateDirective{}, updater.ErrUpdateDisabled
	}
	version, target, asset, err := s.updater.ClientAsset(s.updateBaseURL(r))
	if err != nil {
		return "", "", supervisor.ClientUpdateDirective{}, err
	}
	targetID := ""
	if target != nil {
		targetID = target.ID
	}
	return version, targetID, supervisor.ClientUpdateDirective{
		Version:    version,
		URL:        asset.URL,
		SHA256:     asset.SHA256,
		Size:       asset.Size,
		TimeoutSec: updater.ClientDirectiveTimeout(asset.Size),
	}, nil
}

func (s *Server) writeClientUpdateError(w http.ResponseWriter, err error) {
	if errors.Is(err, updater.ErrUpdateDisabled) {
		writeError(w, http.StatusConflict, "update_disabled", err.Error())
		return
	}
	if errors.Is(err, updater.ErrUpdateBaseUnreachable) {
		writeError(w, http.StatusConflict, "update_base_unreachable", err.Error())
		return
	}
	writeError(w, http.StatusBadGateway, "client_package_failed", err.Error())
}

func (s *Server) requireClient(w http.ResponseWriter, id string) bool {
	if _, err := s.store.GetClient(id); err != nil {
		if errors.Is(err, store.ErrNotFound) {
			writeError(w, http.StatusNotFound, "not_found", "client not found")
			return false
		}
		s.log.Error("load client failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to load client")
		return false
	}
	return true
}

// skippedOnly lists clients that the package could not be pushed to even when
// the push cannot start at all (e.g. unreachable update_base_url): offline,
// container deployments and target mismatches all get an explicit reason.
func (s *Server) skippedOnly(targetID string) []clientUpdateSkipped {
	out := make([]clientUpdateSkipped, 0)
	clients, err := s.store.ListClients()
	if err != nil {
		return out
	}
	state := s.supervisorState()
	for _, c := range clients {
		cs, ok := state.Stats.Clients[c.ID]
		if !ok || !cs.Online {
			out = append(out, clientUpdateSkipped{ID: c.ID, Reason: skipReasonOffline, Message: offlineUpdateMessage})
			continue
		}
		if reason, message, skip := updateSkipFor(cs, targetID); skip {
			out = append(out, clientUpdateSkipped{ID: c.ID, Reason: reason, Message: message})
		}
	}
	return out
}

// handleRequestClientUpdate handles POST /api/clients/{id}/update. Offline
// clients also get the directive stored; it applies on their next connection.
func (s *Server) handleRequestClientUpdate(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if !s.requireClient(w, id) {
		return
	}
	version, targetID, directive, err := s.clientUpdateDirective(r)
	if err != nil {
		s.writeClientUpdateError(w, err)
		return
	}
	if cs, online := s.onlineClientStats(s.supervisorState(), id); online {
		if reason, message, skip := updateSkipFor(cs, targetID); skip {
			if reason == skipReasonContainer {
				writeError(w, http.StatusConflict, "container_deploy", message)
			} else {
				writeError(w, http.StatusBadRequest, "target_mismatch", message)
			}
			return
		}
	}
	s.clientUpdates.Request(id, directive)
	if !s.applyOrFail(w) {
		return
	}
	writeJSON(w, http.StatusAccepted, struct {
		Version   string                `json:"version"`
		Requested int                   `json:"requested"`
		Skipped   []clientUpdateSkipped `json:"skipped"`
	}{Version: version, Requested: 1, Skipped: []clientUpdateSkipped{}})
}

// queueClientUpdatesOnline queues directive for every online client and returns
// the queued count plus the skipped (offline) clients.
func (s *Server) queueClientUpdatesOnline(directive supervisor.ClientUpdateDirective, targetID string) (int, []clientUpdateSkipped, error) {
	clients, err := s.store.ListClients()
	if err != nil {
		return 0, nil, err
	}
	state := s.supervisorState()
	s.observeClientUpdates(state.Stats)
	skipped := make([]clientUpdateSkipped, 0)
	requested := 0
	for _, c := range clients {
		cs, ok := state.Stats.Clients[c.ID]
		if !ok || !cs.Online {
			skipped = append(skipped, clientUpdateSkipped{ID: c.ID, Reason: skipReasonOffline, Message: offlineUpdateMessage})
			continue
		}
		if reason, message, skip := updateSkipFor(cs, targetID); skip {
			skipped = append(skipped, clientUpdateSkipped{ID: c.ID, Reason: reason, Message: message})
			continue
		}
		s.clientUpdates.Request(c.ID, directive)
		requested++
	}
	return requested, skipped, nil
}

// handleRequestClientUpdates handles POST /api/clients/update. With no ids
// (default) it targets all online clients and skips offline ones; explicit ids
// are requested even when offline and unknown ids are skipped as not_found.
func (s *Server) handleRequestClientUpdates(w http.ResponseWriter, r *http.Request) {
	var in struct {
		IDs []string `json:"ids"`
	}
	if r.Body != nil {
		if err := decodeJSON(r, &in); err != nil && !errors.Is(err, io.EOF) {
			writeError(w, http.StatusBadRequest, "invalid_request", "invalid JSON body")
			return
		}
	}
	version, targetID, directive, err := s.clientUpdateDirective(r)
	if err != nil {
		s.writeClientUpdateError(w, err)
		return
	}
	skipped := make([]clientUpdateSkipped, 0)
	requested := 0
	if len(in.IDs) == 0 {
		var err error
		requested, skipped, err = s.queueClientUpdatesOnline(directive, targetID)
		if err != nil {
			s.log.Error("list clients failed", "err", err)
			writeError(w, http.StatusInternalServerError, "internal_error", "failed to list clients")
			return
		}
	} else {
		state := s.supervisorState()
		seen := make(map[string]bool, len(in.IDs))
		for _, raw := range in.IDs {
			id := strings.TrimSpace(raw)
			if id == "" || seen[id] {
				continue
			}
			seen[id] = true
			if _, err := s.store.GetClient(id); err != nil {
				if errors.Is(err, store.ErrNotFound) {
					skipped = append(skipped, clientUpdateSkipped{ID: id, Reason: "not_found", Message: "客户端不存在"})
					continue
				}
				s.log.Error("load client failed", "err", err)
				writeError(w, http.StatusInternalServerError, "internal_error", "failed to load client")
				return
			}
			// Online clients still must pass the deploy/target checks. Offline
			// explicit ids keep the existing behaviour (store for next connect).
			if cs, online := s.onlineClientStats(state, id); online {
				if reason, message, skip := updateSkipFor(cs, targetID); skip {
					skipped = append(skipped, clientUpdateSkipped{ID: id, Reason: reason, Message: message})
					continue
				}
			}
			s.clientUpdates.Request(id, directive)
			requested++
		}
	}
	if !s.applyOrFail(w) {
		return
	}
	writeJSON(w, http.StatusAccepted, struct {
		Version   string                `json:"version"`
		Requested int                   `json:"requested"`
		Skipped   []clientUpdateSkipped `json:"skipped"`
	}{Version: version, Requested: requested, Skipped: skipped})
}

// handleCancelClientUpdate handles DELETE /api/clients/{id}/update. It cancels
// a not-yet-started directive (204); once the client reported state=updating it
// cannot be revoked (409 update_in_progress).
func (s *Server) handleCancelClientUpdate(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if !s.requireClient(w, id) {
		return
	}
	if s.clientUpdates.Cancel(id) {
		writeError(w, http.StatusConflict, "update_in_progress", "client update is already in progress")
		return
	}
	if !s.applyOrFail(w) {
		return
	}
	writeNoContent(w)
}
