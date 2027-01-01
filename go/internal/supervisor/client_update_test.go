package supervisor

import (
	"bufio"
	"encoding/json"
	"io"
	"log/slog"
	"net"
	"testing"
	"time"
)

func testDirective() ClientUpdateDirective {
	return ClientUpdateDirective{
		Version:    "v1.5.0",
		URL:        "https://example.com/download/v1.5.0/pierce-client-v1.5.0-linux-x86_64.tar.gz",
		SHA256:     "abcdef0123456789",
		Size:       3208702,
		TimeoutSec: 300,
	}
}

func TestClientUpdateRequestedToUpdatedClearsDirective(t *testing.T) {
	store := NewClientUpdateStore()
	base := time.Unix(1000, 0)
	store.now = func() time.Time { return base }
	d := testDirective()

	st := store.Request("home", d)
	if st.State != ClientUpdateRequested || st.TargetVersion != "v1.5.0" || st.RequestedAt != base.Unix() {
		t.Fatalf("request status = %+v", st)
	}

	cfg := ServerConfig{Clients: []ClientCred{{ID: "home", Token: "tok"}, {ID: "other", Token: "tok2"}}}
	store.Merge(&cfg)
	if cfg.Clients[0].Update == nil || *cfg.Clients[0].Update != d {
		t.Fatalf("merged directive = %+v", cfg.Clients[0].Update)
	}
	if cfg.Clients[1].Update != nil {
		t.Fatalf("unrelated client got directive: %+v", cfg.Clients[1].Update)
	}

	// Older client version keeps the directive requested.
	store.ObserveStats(StatsSnapshot{Clients: map[string]ClientStats{
		"home": {Online: true, Version: "v1.4.0"},
	}})
	if st, _ := store.Status("home"); st.State != ClientUpdateRequested {
		t.Fatalf("after non-matching version status = %+v", st)
	}
	cfg = ServerConfig{Clients: []ClientCred{{ID: "home"}}}
	store.Merge(&cfg)
	if cfg.Clients[0].Update == nil {
		t.Fatalf("directive should still be merged before version match")
	}

	// Client version equals target -> updated, directive cleared, updated_at set.
	base = base.Add(30 * time.Second)
	store.ObserveStats(StatsSnapshot{Clients: map[string]ClientStats{
		"home": {Online: true, Version: "v1.5.0"},
	}})
	st, ok := store.Status("home")
	if !ok || st.State != ClientUpdateUpdated || st.UpdatedAt != base.Unix() || st.Error != "" {
		t.Fatalf("after version match status = %+v ok=%v", st, ok)
	}
	cfg = ServerConfig{Clients: []ClientCred{{ID: "home"}}}
	store.Merge(&cfg)
	if cfg.Clients[0].Update != nil {
		t.Fatalf("updated directive must be cleared from apply: %+v", cfg.Clients[0].Update)
	}
}

func TestClientUpdateFailedRetainedNoRetry(t *testing.T) {
	store := NewClientUpdateStore()
	base := time.Unix(2000, 0)
	store.now = func() time.Time { return base }
	store.Request("home", testDirective())

	// Stale report for a different target version is ignored.
	store.ObserveStats(StatsSnapshot{Clients: map[string]ClientStats{
		"home": {Update: &ClientUpdateReport{State: ClientUpdateFailed, TargetVersion: "v1.4.0", Error: "old"}},
	}})
	if st, _ := store.Status("home"); st.State != ClientUpdateRequested || st.Error != "" {
		t.Fatalf("stale report applied: %+v", st)
	}

	store.ObserveStats(StatsSnapshot{Clients: map[string]ClientStats{
		"home": {Update: &ClientUpdateReport{State: ClientUpdateFailed, TargetVersion: "v1.5.0", Error: "sha256 mismatch"}},
	}})
	st, ok := store.Status("home")
	if !ok || st.State != ClientUpdateFailed || st.Error != "sha256 mismatch" {
		t.Fatalf("failed status = %+v ok=%v", st, ok)
	}
	cfg := ServerConfig{Clients: []ClientCred{{ID: "home"}}}
	store.Merge(&cfg)
	if cfg.Clients[0].Update != nil {
		t.Fatalf("failed directive must not be pushed again: %+v", cfg.Clients[0].Update)
	}

	// Later stats/reports do not auto-retry; error stays.
	store.ObserveStats(StatsSnapshot{Clients: map[string]ClientStats{
		"home": {Online: true, Version: "v1.4.0", Update: &ClientUpdateReport{State: "idle"}},
	}})
	if st, _ := store.Status("home"); st.State != ClientUpdateFailed || st.Error != "sha256 mismatch" {
		t.Fatalf("failed status changed without new request: %+v", st)
	}

	// Manual re-request resets error and becomes active again.
	store.Request("home", testDirective())
	if st, _ := store.Status("home"); st.State != ClientUpdateRequested || st.Error != "" || st.RequestedAt != base.Unix() {
		t.Fatalf("re-request status = %+v", st)
	}
	cfg = ServerConfig{Clients: []ClientCred{{ID: "home"}}}
	store.Merge(&cfg)
	if cfg.Clients[0].Update == nil {
		t.Fatalf("re-requested directive should be merged")
	}
}

func TestClientUpdateTimeoutMarksFailed(t *testing.T) {
	store := NewClientUpdateStore()
	base := time.Unix(3000, 0)
	store.now = func() time.Time { return base }
	store.Request("home", testDirective())

	// Still within the timeout window.
	store.now = func() time.Time { return base.Add(ClientUpdateTimeout) }
	if st, _ := store.Status("home"); st.State != ClientUpdateRequested || st.Error != "" {
		t.Fatalf("directive expired too early: %+v", st)
	}

	// Just past 15 minutes -> failed("timeout").
	store.now = func() time.Time { return base.Add(ClientUpdateTimeout + time.Second) }
	st, ok := store.Status("home")
	if !ok || st.State != ClientUpdateFailed || st.Error != "timeout" {
		t.Fatalf("timeout status = %+v ok=%v", st, ok)
	}
	cfg := ServerConfig{Clients: []ClientCred{{ID: "home"}}}
	store.Merge(&cfg)
	if cfg.Clients[0].Update != nil {
		t.Fatalf("timed-out directive must not be merged: %+v", cfg.Clients[0].Update)
	}
}

func TestClientUpdateCancelAndUpdating(t *testing.T) {
	store := NewClientUpdateStore()
	base := time.Unix(4000, 0)
	store.now = func() time.Time { return base }
	store.Request("home", testDirective())
	if store.Cancel("home") {
		t.Fatalf("Cancel pending should return inProgress=false")
	}
	if _, ok := store.Status("home"); ok {
		t.Fatalf("cancelled directive should be removed")
	}

	store.Request("home", testDirective())
	store.ObserveStats(StatsSnapshot{Clients: map[string]ClientStats{
		"home": {Update: &ClientUpdateReport{State: ClientUpdateUpdating, TargetVersion: "v1.5.0"}},
	}})
	if st, _ := store.Status("home"); st.State != ClientUpdateUpdating {
		t.Fatalf("updating state not reflected: %+v", st)
	}
	if !store.Cancel("home") {
		t.Fatalf("Cancel while updating should return inProgress=true")
	}
	if st, ok := store.Status("home"); !ok || st.State != ClientUpdateUpdating {
		t.Fatalf("in-progress directive must remain after cancel attempt: %+v ok=%v", st, ok)
	}
}

func TestSupervisorApplyMergesAndClearsClientUpdate(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	store := NewClientUpdateStore()
	store.Request("home", testDirective())
	provider := func() (ServerConfig, error) {
		return ServerConfig{
			GatewayListen: "0.0.0.0:8443", TunnelListen: "0.0.0.0:7000",
			Clients: []ClientCred{{ID: "home", Token: "tok"}},
			Tunnels: []TunnelCfg{},
		}, nil
	}
	s := New(Options{
		DataDir:       t.TempDir(),
		RustBin:       "unused",
		GatewayListen: "0.0.0.0:8443",
		TunnelListen:  "0.0.0.0:7000",
		Provider:      provider,
		ClientUpdates: store,
		Logger:        logger,
	})
	client, server := net.Pipe()
	defer client.Close()
	defer server.Close()

	lines := make(chan []byte, 16)
	go func() {
		r := bufio.NewReader(server)
		for {
			line, err := r.ReadBytes('\n')
			if len(line) > 0 {
				lines <- line
			}
			if err != nil {
				return
			}
		}
	}()
	next := func() map[string]any {
		t.Helper()
		select {
		case raw := <-lines:
			var m map[string]any
			if err := json.Unmarshal(raw, &m); err != nil {
				t.Fatalf("decode line %q: %v", raw, err)
			}
			return m
		case <-time.After(2 * time.Second):
			t.Fatalf("timed out waiting for control line")
			return nil
		}
	}

	s.attach(client)
	s.onConnected(client)
	if op := next(); op["op"] != "apply" {
		t.Fatalf("first op = %v, want apply", op["op"])
	}
	next() // stats op
	// Trigger a second apply to inspect its config.
	if err := s.Apply(); err != nil {
		t.Fatalf("Apply: %v", err)
	}
	apply := next()
	cfg := apply["config"].(map[string]any)
	clients := cfg["clients"].([]any)
	home := clients[0].(map[string]any)
	upd, ok := home["update"].(map[string]any)
	if !ok {
		t.Fatalf("apply config missing client update: %v", home)
	}
	if upd["version"] != "v1.5.0" || upd["url"] != testDirective().URL ||
		upd["sha256"] != testDirective().SHA256 || upd["size"] != float64(3208702) ||
		upd["timeout_sec"] != float64(300) {
		t.Fatalf("apply client update = %v", upd)
	}

	// Client connects with the target version: directive clears on stats.
	s.handleStats(StatsSnapshot{Ts: 1000, Clients: map[string]ClientStats{
		"home": {Online: true, Version: "v1.5.0"},
	}})
	if err := s.Apply(); err != nil {
		t.Fatalf("Apply after update: %v", err)
	}
	apply = next()
	clients = apply["config"].(map[string]any)["clients"].([]any)
	home = clients[0].(map[string]any)
	if _, still := home["update"]; still {
		t.Fatalf("update directive should be cleared after version match: %v", home)
	}
	s.detach(client)
}
