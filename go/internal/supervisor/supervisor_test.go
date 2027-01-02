package supervisor

import (
	"bufio"
	"context"
	"encoding/json"
	"io"
	"log/slog"
	"net"
	"testing"
	"time"
)

func TestControlLoopApplyStatsAndShutdown(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	bindPort := 15000
	provider := func() (ServerConfig, error) {
		return ServerConfig{
			TunnelListen:      []string{"0.0.0.0:5000"},
			PublicHTTPListen:  []string{"0.0.0.0:80"},
			PublicHTTPSListen: []string{"0.0.0.0:443"},
			PoolTarget:        32,
			PoolLow:           8,
			PoolMax:           128,
			HTTPIdlePerTunnel: 32,
			PortRange:         "10000-20000",
			HeartbeatSec:      15,
			Certs:             []CertConfig{},
			Clients:           []ClientCred{{ID: "home", Token: "tok"}},
			Tunnels: []TunnelCfg{
				{
					Kind: "site", Name: "web1", ClientID: "home", Side: "http", Backend: "plain",
					Domains: []string{"app.example.com"},
					Local:   "127.0.0.1:8080", Enabled: true,
				},
				{
					Kind: "port", Name: "nas-ssh", ClientID: "home",
					BindPort: &bindPort, BindAddr: "127.0.0.1", Proto: "tcp",
					Local: "127.0.0.1:22", Enabled: true,
				},
			},
		}, nil
	}
	s := New(Options{
		DataDir:  t.TempDir(),
		RustBin:  "unused",
		Provider: provider,
		Logger:   logger,
	})

	client, server := net.Pipe()
	defer client.Close()
	defer server.Close()

	lines := make(chan []byte, 64)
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

	nextLine := func() map[string]any {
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

	// First op is the full apply, second asks for an immediate stats snapshot.
	apply := nextLine()
	if apply["op"] != "apply" {
		t.Fatalf("first op = %v, want apply", apply["op"])
	}
	cfg, ok := apply["config"].(map[string]any)
	if !ok {
		t.Fatalf("apply missing config: %v", apply)
	}
	if tl, ok := cfg["tunnel_listen"].([]any); !ok || len(tl) != 1 || tl[0] != "0.0.0.0:5000" {
		t.Fatalf("apply config tunnel_listen: %v", cfg["tunnel_listen"])
	}
	if pl, ok := cfg["public_http_listen"].([]any); !ok || len(pl) != 1 || pl[0] != "0.0.0.0:80" {
		t.Fatalf("apply config public_http_listen: %v", cfg["public_http_listen"])
	}
	if pl, ok := cfg["public_https_listen"].([]any); !ok || len(pl) != 1 || pl[0] != "0.0.0.0:443" {
		t.Fatalf("apply config public_https_listen: %v", cfg["public_https_listen"])
	}
	if _, ok := cfg["entry_listen"]; ok {
		t.Fatalf("apply config must not contain entry_listen: %v", cfg)
	}
	if _, ok := cfg["gateway_listen"]; ok {
		t.Fatalf("apply config must not contain gateway_listen: %v", cfg)
	}
	if _, ok := cfg["vhost_http_listen"]; ok {
		t.Fatalf("apply config must not contain vhost_http_listen: %v", cfg)
	}
	if _, ok := cfg["vhost_https_listen"]; ok {
		t.Fatalf("apply config must not contain vhost_https_listen: %v", cfg)
	}
	if cfg["pool_target"] != float64(32) || cfg["pool_low"] != float64(8) ||
		cfg["pool_max"] != float64(128) || cfg["http_idle_per_tunnel"] != float64(32) {
		t.Fatalf("apply config pool fields: %v", cfg)
	}
	if _, ok := cfg["transport"]; ok {
		t.Fatalf("apply config must not contain transport: %v", cfg)
	}
	if _, ok := cfg["stream_window"]; ok {
		t.Fatalf("apply config must not contain stream_window: %v", cfg)
	}
	if cfg["port_range"] != "10000-20000" {
		t.Fatalf("apply config port_range = %v", cfg["port_range"])
	}
	tunnels, _ := cfg["tunnels"].([]any)
	if len(tunnels) != 2 {
		t.Fatalf("apply config tunnels: %v", cfg["tunnels"])
	}
	if t0, ok := tunnels[0].(map[string]any); !ok || t0["kind"] != "site" ||
		t0["side"] != "http" || t0["backend"] != "plain" || t0["local"] != "127.0.0.1:8080" {
		t.Fatalf("apply config site tunnel: %v", tunnels[0])
	}
	if t1, ok := tunnels[1].(map[string]any); !ok || t1["kind"] != "port" ||
		t1["bind_port"] != float64(15000) || t1["bind_addr"] != "127.0.0.1" ||
		t1["local"] != "127.0.0.1:22" {
		t.Fatalf("apply config port tunnel: %v", tunnels[1])
	}
	statsOp := nextLine()
	if statsOp["op"] != "stats" {
		t.Fatalf("second op = %v, want stats", statsOp["op"])
	}

	ctx, cancel := context.WithCancel(context.Background())
	readDone := make(chan struct{})
	go func() {
		_ = s.readLoop(ctx, client, nil)
		close(readDone)
	}()

	push := func(stats StatsSnapshot) {
		t.Helper()
		b, err := json.Marshal(map[string]any{"event": "stats", "stats": stats})
		if err != nil {
			t.Fatalf("marshal stats: %v", err)
		}
		b = append(b, '\n')
		if _, err := server.Write(b); err != nil {
			t.Fatalf("write stats: %v", err)
		}
	}
	snap := func(ts, rx, tx, req int64) StatsSnapshot {
		return StatsSnapshot{
			Ts: ts, UptimeSec: 42,
			Entry: []EntryStatus{
				{Addr: "0.0.0.0:5000", Role: "tunnel", Listening: true},
				{Addr: "0.0.0.0:80", Role: "public", Listening: true},
				{Addr: "0.0.0.0:443", Role: "public", Listening: false, Error: "bind_failed: address in use"},
			},
			Relay:         RelayStats{SpliceEnabled: false, PipeCapacity: 8192, SpliceConns: 2, CopyConns: 1234},
			ActiveStreams: 3,
			Clients: map[string]ClientStats{"home": {
				Online: true, RemoteAddr: "1.2.3.4:5555", ConnectedAt: 100, WorkConns: 4, IdleConns: 3,
				ReadyConns: 1, ReuseConns: 2, BorrowHits: 1280, BorrowWaits: 3, BorrowTimeouts: 4,
				WaitMsAvg: 0.8, WaitMsMax: 4.2, Version: "0.1.0",
			}},
			Tunnels: map[string]TunnelStats{"web1": {
				RxBytes: rx, TxBytes: tx, Requests: req, Errors: 1, ActiveStreams: 1, Online: true,
				ReuseHits: 199, ReuseMisses: 1, SpliceConns: 2, CopyConns: 12,
			}},
		}
	}

	push(snap(1000, 1000, 2000, 5))
	waitFor(t, func() bool { return len(s.State().Series) == 1 })
	push(snap(1002, 3000, 4000, 9))
	waitFor(t, func() bool { return len(s.State().Series) == 2 })

	st := s.State()
	if !st.Connected {
		t.Fatalf("state should be connected")
	}
	if st.RxBps != 1000 || st.TxBps != 1000 {
		t.Fatalf("rates = %d/%d, want 1000/1000", st.RxBps, st.TxBps)
	}
	if st.Series[1].Reqs != 4 {
		t.Fatalf("series reqs delta = %d, want 4", st.Series[1].Reqs)
	}
	if st.Stats.ActiveStreams != 3 || !st.Stats.Tunnels["web1"].Online {
		t.Fatalf("stats not applied: %+v", st.Stats)
	}
	if st.Stats.Clients["home"].IdleConns != 3 {
		t.Fatalf("idle_conns not parsed: %+v", st.Stats.Clients["home"])
	}
	if st.Stats.Relay.SpliceEnabled || st.Stats.Relay.PipeCapacity != 8192 ||
		st.Stats.Relay.SpliceConns != 2 || st.Stats.Relay.CopyConns != 1234 {
		t.Fatalf("relay stats not parsed: %+v", st.Stats.Relay)
	}
	ch := st.Stats.Clients["home"]
	if ch.ReadyConns != 1 || ch.ReuseConns != 2 || ch.BorrowHits != 1280 || ch.BorrowWaits != 3 ||
		ch.BorrowTimeouts != 4 || ch.WaitMsAvg != 0.8 || ch.WaitMsMax != 4.2 {
		t.Fatalf("client C5 stats not parsed: %+v", ch)
	}
	th := st.Stats.Tunnels["web1"]
	if th.ReuseHits != 199 || th.ReuseMisses != 1 || th.SpliceConns != 2 || th.CopyConns != 12 {
		t.Fatalf("tunnel C5 stats not parsed: %+v", th)
	}
	if len(st.Stats.Entry) != 3 || st.Stats.Entry[0].Role != "tunnel" || !st.Stats.Entry[0].Listening ||
		st.Stats.Entry[1].Role != "public" || !st.Stats.Entry[1].Listening ||
		st.Stats.Entry[2].Listening || st.Stats.Entry[2].Error != "bind_failed: address in use" {
		t.Fatalf("entry stats not parsed: %+v", st.Stats.Entry)
	}

	// apply response port_errors -> tunnel runtime error, online=false.
	portErr, err := json.Marshal(map[string]any{
		"ok": true, "op": "apply",
		"port_errors": map[string]string{"nas-ssh": "bind_failed: address in use"},
	})
	if err != nil {
		t.Fatalf("marshal port_errors: %v", err)
	}
	if _, err := server.Write(append(portErr, '\n')); err != nil {
		t.Fatalf("write port_errors: %v", err)
	}
	waitFor(t, func() bool {
		ts, ok := s.State().Stats.Tunnels["nas-ssh"]
		return ok && !ts.Online && ts.Error == "bind_failed: address in use"
	})

	// stats event tunnels[t].error is parsed as well.
	errSnap := snap(1004, 3000, 4000, 9)
	ws := errSnap.Tunnels["web1"]
	ws.Error = "upstream dial failed"
	errSnap.Tunnels["web1"] = ws
	push(errSnap)
	waitFor(t, func() bool {
		return s.State().Stats.Tunnels["web1"].Error == "upstream dial failed"
	})

	// Ring buffer keeps at most 60 points.
	for i := int64(0); i < 70; i++ {
		s.handleStats(snap(2000+i*2, 3000+i, 4000+i, 9+i))
	}
	series := s.State().Series
	if len(series) != 60 {
		t.Fatalf("series length = %d, want 60", len(series))
	}
	if series[len(series)-1].T != 2000+69*2 {
		t.Fatalf("series tail = %+v", series[len(series)-1])
	}

	// Graceful shutdown: cancelling ctx sends the shutdown op.
	cancel()
	shutdown := nextLine()
	if shutdown["op"] != "shutdown" {
		t.Fatalf("shutdown op = %v", shutdown)
	}
	select {
	case <-readDone:
	case <-time.After(2 * time.Second):
		t.Fatalf("readLoop did not stop")
	}

	s.detach(client)
	off := s.State()
	if off.Connected || off.RxBps != 0 || off.TxBps != 0 || off.Stats.ActiveStreams != 0 {
		t.Fatalf("offline state not cleared: %+v", off)
	}
	if off.Stats.Tunnels["web1"].Online {
		t.Fatalf("tunnel should be offline")
	}
}

func TestApplySendsLatestProviderConfig(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	current := ServerConfig{
		TunnelListen:      []string{"0.0.0.0:5000"},
		PublicHTTPListen:  []string{"0.0.0.0:80"},
		PublicHTTPSListen: []string{"0.0.0.0:443"},
		PoolTarget:        32,
		PoolLow:           8,
		PoolMax:           128,
		HTTPIdlePerTunnel: 32,
		HeartbeatSec:      15,
		Certs:             []CertConfig{},
		Clients:           []ClientCred{},
		Tunnels:           []TunnelCfg{},
	}
	provider := func() (ServerConfig, error) { return current, nil }
	s := New(Options{
		DataDir:  t.TempDir(),
		RustBin:  "unused",
		Provider: provider,
		Logger:   logger,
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
		t.Fatalf("onConnected first op = %v, want apply", op["op"])
	}
	if op := next(); op["op"] != "stats" {
		t.Fatalf("onConnected second op = %v, want stats", op["op"])
	}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go func() { _ = s.readLoop(ctx, client, nil) }()

	// Settings changed in SQLite -> provider returns new values -> Apply pushes them.
	current.TunnelListen = []string{"127.0.0.1:15000"}
	current.PublicHTTPListen = []string{"127.0.0.1:18091"}
	current.PublicHTTPSListen = []string{"127.0.0.1:18444"}
	current.PoolTarget = 64
	current.PoolLow = 16
	current.PoolMax = 192
	current.HTTPIdlePerTunnel = 48
	current.HeartbeatSec = 20
	line := applyWithAck(t, s, server, next)
	cfg, ok := line["config"].(map[string]any)
	if !ok {
		t.Fatalf("apply missing config: %v", line)
	}
	tl, _ := cfg["tunnel_listen"].([]any)
	pl, _ := cfg["public_http_listen"].([]any)
	ps, _ := cfg["public_https_listen"].([]any)
	if len(tl) != 1 || tl[0] != "127.0.0.1:15000" || len(pl) != 1 || len(ps) != 1 ||
		cfg["pool_target"] != float64(64) ||
		cfg["pool_low"] != float64(16) || cfg["pool_max"] != float64(192) ||
		cfg["http_idle_per_tunnel"] != float64(48) || cfg["heartbeat_sec"] != float64(20) {
		t.Fatalf("apply config did not pick up new settings: %v", cfg)
	}
}

func TestSpawnArgsHaveNoServerSubcommand(t *testing.T) {
	s := New(Options{
		DataDir: t.TempDir(),
		RustBin: "/usr/local/bin/pierce-server",
	})
	args := s.commandArgs()
	if len(args) != 2 || args[0] != "--control" || args[1] != "unix:"+s.SocketPath() {
		t.Fatalf("commandArgs = %v", args)
	}
	for _, arg := range args {
		if arg == "server" {
			t.Fatalf("argv must not contain the removed 'server' subcommand: %v", args)
		}
	}
}

// ackApply replies to an apply op the way the real data plane does.
func ackApply(t *testing.T, conn net.Conn) {
	t.Helper()
	if _, err := conn.Write([]byte("{\"ok\":true,\"op\":\"apply\"}\n")); err != nil {
		t.Fatalf("write apply ack: %v", err)
	}
}

// applyWithAck runs Apply, reads the op it sent and acknowledges it.
func applyWithAck(t *testing.T, s *Supervisor, dataConn net.Conn, next func() map[string]any) map[string]any {
	t.Helper()
	done := make(chan error, 1)
	go func() { done <- s.Apply() }()
	line := next()
	if line["op"] != "apply" {
		t.Fatalf("apply op = %v, want apply", line["op"])
	}
	ackApply(t, dataConn)
	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("Apply: %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatalf("Apply did not return after ack")
	}
	return line
}

func waitFor(t *testing.T, cond func() bool) {
	t.Helper()
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if cond() {
			return
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatalf("condition not met in time")
}
