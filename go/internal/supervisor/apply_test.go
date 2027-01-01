package supervisor

import (
	"bufio"
	"context"
	"encoding/json"
	"io"
	"log/slog"
	"net"
	"strings"
	"testing"
	"time"
)

// testPeer is the data-plane end of a net.Pipe: it decodes the ops the
// supervisor writes and can send replies back.
type testPeer struct {
	conn  net.Conn
	lines chan map[string]any
}

func newTestPeer(t *testing.T, conn net.Conn) *testPeer {
	t.Helper()
	p := &testPeer{conn: conn, lines: make(chan map[string]any, 32)}
	go func() {
		r := bufio.NewReader(conn)
		for {
			line, err := r.ReadBytes('\n')
			if len(line) > 0 {
				var m map[string]any
				if json.Unmarshal(line, &m) == nil {
					p.lines <- m
				}
			}
			if err != nil {
				return
			}
		}
	}()
	return p
}

func (p *testPeer) next(t *testing.T) map[string]any {
	t.Helper()
	select {
	case m := <-p.lines:
		return m
	case <-time.After(2 * time.Second):
		t.Fatalf("timed out waiting for a control line")
		return nil
	}
}

func (p *testPeer) send(t *testing.T, v any) {
	t.Helper()
	data, err := json.Marshal(v)
	if err != nil {
		t.Fatalf("marshal reply: %v", err)
	}
	if _, err := p.conn.Write(append(data, '\n')); err != nil {
		t.Fatalf("write reply: %v", err)
	}
}

func newApplySupervisor(t *testing.T) *Supervisor {
	t.Helper()
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	provider := func() (ServerConfig, error) {
		return ServerConfig{
			TunnelListen: []string{"0.0.0.0:5000"},
			Clients:      []ClientCred{{ID: "home", Token: "tok"}},
			Tunnels:      []TunnelCfg{},
		}, nil
	}
	return New(Options{DataDir: t.TempDir(), RustBin: "unused", Provider: provider, Logger: logger})
}

// newConnectedSupervisor attaches a pipe-backed data plane (no initial apply)
// and runs the control reader so acks are processed.
func newConnectedSupervisor(t *testing.T) (*Supervisor, *testPeer) {
	t.Helper()
	s := newApplySupervisor(t)
	client, server := net.Pipe()
	peer := newTestPeer(t, server)
	ctx, cancel := context.WithCancel(context.Background())
	s.attach(client)
	go func() { _ = s.readLoop(ctx, client, nil) }()
	t.Cleanup(func() {
		cancel()
		_ = client.Close()
		_ = server.Close()
		s.detach(client)
	})
	return s, peer
}

// applyAsync starts Apply and returns its result channel.
func applyAsync(s *Supervisor) chan error {
	done := make(chan error, 1)
	go func() { done <- s.Apply() }()
	return done
}

func TestApplyOfflineMarksPendingAndReplaysOnConnect(t *testing.T) {
	s := newApplySupervisor(t)
	// Offline apply is not an error, but it must leave a dirty mark.
	if err := s.Apply(); err != nil {
		t.Fatalf("Apply while offline must not error: %v", err)
	}
	st := s.State().Apply
	if !st.Pending || st.Error != "" || !st.Ok {
		t.Fatalf("offline apply status = %+v, want pending without error", st)
	}

	client, server := net.Pipe()
	peer := newTestPeer(t, server)
	ctx, cancel := context.WithCancel(context.Background())
	go func() { _ = s.readLoop(ctx, client, nil) }()
	defer func() {
		cancel()
		_ = client.Close()
		_ = server.Close()
		s.detach(client)
	}()

	s.attach(client)
	s.onConnected(client)
	if op := peer.next(t); op["op"] != "apply" {
		t.Fatalf("first op after connect = %v, want apply", op["op"])
	}
	peer.next(t) // stats op

	// A new connection always replays the full config: the dirty mark clears.
	waitFor(t, func() bool { return !s.State().Apply.Pending })
	if got := s.State().Apply; got.Error != "" || !got.Ok {
		t.Fatalf("apply status after reconnect = %+v", got)
	}
}

func TestApplyTimeoutMarksPending(t *testing.T) {
	old := applyAckTimeout
	applyAckTimeout = 150 * time.Millisecond
	defer func() { applyAckTimeout = old }()

	s, peer := newConnectedSupervisor(t)
	done := applyAsync(s)
	if op := peer.next(t); op["op"] != "apply" {
		t.Fatalf("apply op = %v", op["op"])
	}
	select {
	case err := <-done:
		if err == nil || !strings.Contains(err.Error(), "did not acknowledge apply") {
			t.Fatalf("Apply err = %v, want ack timeout", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatalf("Apply did not time out")
	}
	if st := s.State().Apply; !st.Pending || st.Ok || !strings.Contains(st.Error, "acknowledge") {
		t.Fatalf("status after timeout = %+v", st)
	}

	// A following apply that is acknowledged clears the dirty flag again.
	done = applyAsync(s)
	if op := peer.next(t); op["op"] != "apply" {
		t.Fatalf("second apply op = %v", op["op"])
	}
	peer.send(t, map[string]any{"ok": true, "op": "apply"})
	if err := <-done; err != nil {
		t.Fatalf("acknowledged Apply err = %v", err)
	}
	if st := s.State().Apply; st.Pending || st.Error != "" || !st.Ok {
		t.Fatalf("status after ack = %+v", st)
	}
}

func TestApplyRejectedAckReturnsError(t *testing.T) {
	s, peer := newConnectedSupervisor(t)
	done := applyAsync(s)
	if op := peer.next(t); op["op"] != "apply" {
		t.Fatalf("apply op = %v", op["op"])
	}
	peer.send(t, map[string]any{
		"ok": false, "op": "apply",
		"error": map[string]string{"code": "bad_config", "message": "port_range invalid"},
	})
	select {
	case err := <-done:
		if err == nil || !strings.Contains(err.Error(), "bad_config") || !strings.Contains(err.Error(), "port_range invalid") {
			t.Fatalf("Apply err = %v, want the data plane rejection", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatalf("Apply did not return on a rejected ack")
	}
	if st := s.State().Apply; !st.Pending || st.Ok || !strings.Contains(st.Error, "bad_config") {
		t.Fatalf("status after rejection = %+v", st)
	}
}

func TestApplyPortErrorsReachState(t *testing.T) {
	s, peer := newConnectedSupervisor(t)
	done := applyAsync(s)
	if op := peer.next(t); op["op"] != "apply" {
		t.Fatalf("apply op = %v", op["op"])
	}
	peer.send(t, map[string]any{
		"ok": true, "op": "apply",
		"port_errors": map[string]string{"nas-ssh": "bind_failed: address in use"},
	})
	if err := <-done; err != nil {
		t.Fatalf("Apply: %v", err)
	}
	st := s.State().Apply
	if st.Pending || st.Error != "" || st.PortErrors["nas-ssh"] != "bind_failed: address in use" {
		t.Fatalf("apply status = %+v", st)
	}
}
