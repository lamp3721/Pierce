package supervisor

import (
	"strings"
	"sync"
	"time"
)

// Client update directive states exposed in GET /api/clients as Client.update.
const (
	ClientUpdateIdle      = "idle"
	ClientUpdateRequested = "requested"
	ClientUpdateUpdating  = "updating"
	ClientUpdateUpdated   = "updated"
	ClientUpdateFailed    = "failed"
)

// ClientUpdateTimeout is how long a directive may stay unfinished before the
// control plane marks it failed with error "timeout".
const ClientUpdateTimeout = 15 * time.Minute

type clientUpdateEntry struct {
	directive ClientUpdateDirective
	status    ClientUpdateStatus
	// active is true while the directive must still be pushed to the client
	// (state requested/updating). updated/failed keep the status for display
	// but are no longer included in apply.
	active bool
}

// ClientUpdateStore keeps per-client update directives and their lifecycle
// state in memory (lock-protected); no SQLite schema change. Pending directives
// are merged into ServerConfig.clients[].update when building an apply.
type ClientUpdateStore struct {
	mu      sync.Mutex
	entries map[string]*clientUpdateEntry
	now     func() time.Time
}

// NewClientUpdateStore creates an empty update directive store.
func NewClientUpdateStore() *ClientUpdateStore {
	return &ClientUpdateStore{
		entries: make(map[string]*clientUpdateEntry),
		now:     time.Now,
	}
}

// Request stores (or replaces) a client update directive as requested.
func (s *ClientUpdateStore) Request(clientID string, d ClientUpdateDirective) ClientUpdateStatus {
	if s == nil {
		return ClientUpdateStatus{}
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	now := s.now()
	st := ClientUpdateStatus{
		State:         ClientUpdateRequested,
		TargetVersion: d.Version,
		RequestedAt:   now.Unix(),
	}
	s.entries[clientID] = &clientUpdateEntry{
		directive: d,
		status:    st,
		active:    true,
	}
	return st
}

// Cancel removes a directive that has not started yet. It returns true when
// the client already reported state=updating (or the directive is otherwise in
// progress) and therefore cannot be cancelled.
func (s *ClientUpdateStore) Cancel(clientID string) (inProgress bool) {
	if s == nil {
		return false
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	e, ok := s.entries[clientID]
	if !ok {
		return false
	}
	now := s.now()
	s.expireEntryLocked(e, now)
	if e.active && e.status.State == ClientUpdateUpdating {
		return true
	}
	delete(s.entries, clientID)
	return false
}

// Delete drops the directive/status record for a client (e.g. deleted client).
func (s *ClientUpdateStore) Delete(clientID string) {
	if s == nil {
		return
	}
	s.mu.Lock()
	delete(s.entries, clientID)
	s.mu.Unlock()
}

// Status returns the current update status for one client (including expired
// directives marked failed). ok is false when there is no record.
func (s *ClientUpdateStore) Status(clientID string) (ClientUpdateStatus, bool) {
	if s == nil {
		return ClientUpdateStatus{}, false
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	now := s.now()
	s.expireLocked(now)
	e, ok := s.entries[clientID]
	if !ok {
		return ClientUpdateStatus{}, false
	}
	return e.status, true
}

// Statuses returns a copy of all client update statuses.
func (s *ClientUpdateStore) Statuses() map[string]ClientUpdateStatus {
	if s == nil {
		return nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	s.expireLocked(s.now())
	out := make(map[string]ClientUpdateStatus, len(s.entries))
	for id, e := range s.entries {
		out[id] = e.status
	}
	return out
}

// Merge copies still-active directives into cfg.Clients[].Update.
func (s *ClientUpdateStore) Merge(cfg *ServerConfig) {
	if s == nil || cfg == nil {
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	s.expireLocked(s.now())
	for i := range cfg.Clients {
		e, ok := s.entries[cfg.Clients[i].ID]
		if !ok || !e.active {
			continue
		}
		d := e.directive
		cfg.Clients[i].Update = &d
	}
}

// ObserveStats advances directive lifecycle from a data-plane stats snapshot:
//   - client version equals the target version -> updated, directive cleared
//   - client reported update.state=failed -> failed, error retained, no retry
//   - client reported update.state=updating -> updating
//   - directive older than ClientUpdateTimeout -> failed("timeout")
func (s *ClientUpdateStore) ObserveStats(snap StatsSnapshot) {
	if s == nil {
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	now := s.now()
	s.expireLocked(now)
	for id, cs := range snap.Clients {
		e, ok := s.entries[id]
		if !ok {
			continue
		}
		target := e.status.TargetVersion
		if e.active && cs.Version != "" && cs.Version == target {
			e.markUpdated(now)
			continue
		}
		rep := cs.Update
		if rep == nil {
			continue
		}
		if rep.TargetVersion != "" && rep.TargetVersion != target {
			continue
		}
		switch rep.State {
		case ClientUpdateFailed:
			if e.active {
				e.status.State = ClientUpdateFailed
				e.status.Error = strings.TrimSpace(rep.Error)
				if e.status.Error == "" {
					e.status.Error = "client update failed"
				}
				e.active = false
			}
		case ClientUpdateUpdating:
			if e.active {
				e.status.State = ClientUpdateUpdating
			}
		case ClientUpdateUpdated:
			if e.active {
				e.markUpdated(now)
			}
		}
	}
}

func (e *clientUpdateEntry) markUpdated(now time.Time) {
	e.status.State = ClientUpdateUpdated
	e.status.Error = ""
	e.status.UpdatedAt = now.Unix()
	e.active = false
}

func (s *ClientUpdateStore) expireLocked(now time.Time) {
	for _, e := range s.entries {
		s.expireEntryLocked(e, now)
	}
}

func (s *ClientUpdateStore) expireEntryLocked(e *clientUpdateEntry, now time.Time) {
	if e == nil || !e.active || e.status.RequestedAt <= 0 {
		return
	}
	if now.Sub(time.Unix(e.status.RequestedAt, 0)) > ClientUpdateTimeout {
		e.status.State = ClientUpdateFailed
		e.status.Error = "timeout"
		e.active = false
	}
}
