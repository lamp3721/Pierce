package supervisor

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"time"
)

const (
	seriesSize      = 60
	dialTimeout     = 300 * time.Millisecond
	connectRetry    = 500 * time.Millisecond
	spawnRetryDelay = 3 * time.Second
	restartDelay    = 3 * time.Second
	shutdownGrace   = 3 * time.Second
)

// applyAckTimeout bounds how long Apply waits for the data plane's apply
// acknowledgement. A variable so tests can shorten it.
var applyAckTimeout = 3 * time.Second

var (
	errProcessExited = errors.New("rust process exited")
	errConnLost      = errors.New("control connection lost before the data plane acknowledged apply")
)

// Options configures a Supervisor.
type Options struct {
	DataDir       string
	RustBin       string
	Provider      ConfigProvider
	ClientUpdates *ClientUpdateStore
	Logger        *slog.Logger
}

// Supervisor owns the rust data-plane process and the control connection.
type Supervisor struct {
	rustBin       string
	sockPath      string
	provider      ConfigProvider
	clientUpdates *ClientUpdateStore
	log           *slog.Logger

	mu           sync.Mutex
	conn         net.Conn
	connected    bool
	shutdownSent bool
	applyAck     bool
	connSeq      uint64
	// needsApply is the dirty flag: the persisted config has not been
	// acknowledged by the data plane (offline apply, timeout or rejection).
	// The next connection always replays the full config, which clears it.
	needsApply bool
	applyWait  chan error
	applyErr   string
	applyAt    int64
	currentCmd *exec.Cmd
	portErrors map[string]string
	snapshot   StatsSnapshot
	series     []SeriesPoint
	prevRx     int64
	prevTx     int64
	prevReqs   int64
	prevTs     int64
	hasPrev    bool
	lastRxBps  int64
	lastTxBps  int64

	writeMu sync.Mutex
	applyMu sync.Mutex

	runMu  sync.Mutex
	cancel context.CancelFunc
	wg     sync.WaitGroup
}

// New creates a Supervisor. Call Start to launch the data plane.
func New(opts Options) *Supervisor {
	log := opts.Logger
	if log == nil {
		log = slog.Default()
	}
	dataDir := opts.DataDir
	if abs, err := filepath.Abs(dataDir); err == nil {
		dataDir = abs
	}
	rustBin := opts.RustBin
	if rustBin != "" {
		if abs, err := filepath.Abs(rustBin); err == nil {
			rustBin = abs
		}
	}
	return &Supervisor{
		rustBin:       rustBin,
		sockPath:      filepath.Join(dataDir, "control.sock"),
		provider:      opts.Provider,
		clientUpdates: opts.ClientUpdates,
		log:           log,
		snapshot: StatsSnapshot{
			Ts: time.Now().Unix(),
		},
		series: make([]SeriesPoint, 0, seriesSize),
	}
}

// SocketPath returns the control socket path.
func (s *Supervisor) SocketPath() string { return s.sockPath }

// BinPath returns the absolute path of the supervised data-plane binary.
func (s *Supervisor) BinPath() string { return s.rustBin }

// Start launches the supervision loop in the background.
func (s *Supervisor) Start(parent context.Context) {
	s.runMu.Lock()
	if s.cancel != nil {
		s.runMu.Unlock()
		return
	}
	ctx, cancel := context.WithCancel(parent)
	s.cancel = cancel
	s.wg.Add(1)
	s.runMu.Unlock()
	go s.run(ctx)
}

// Stop gracefully stops the data plane (sends the shutdown op) and waits for
// the supervision loop to finish or for ctx to expire.
func (s *Supervisor) Stop(ctx context.Context) error {
	s.runMu.Lock()
	cancel := s.cancel
	s.cancel = nil
	s.runMu.Unlock()
	if cancel == nil {
		return nil
	}
	cancel()
	done := make(chan struct{})
	go func() {
		s.wg.Wait()
		close(done)
	}()
	select {
	case <-done:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

// Restart stops the current pierce-server generation (graceful shutdown op,
// falling back to kill), waits for a fresh process to connect and complete its
// initial apply, and returns nil only when the data plane is healthy again.
// timeout covers both the restart and health wait.
func (s *Supervisor) Restart(ctx context.Context, timeout time.Duration) error {
	if timeout <= 0 {
		timeout = 30 * time.Second
	}
	s.mu.Lock()
	prevSeq := s.connSeq
	conn := s.conn
	cmd := s.currentCmd
	s.mu.Unlock()

	if conn != nil {
		if err := s.writeLine(conn, map[string]any{"op": "shutdown"}); err != nil {
			s.log.Warn("send shutdown for restart failed", "err", err)
			killProcess(cmd)
		} else {
			deadline := time.Now().Add(2 * time.Second)
			for time.Now().Before(deadline) && ctx.Err() == nil {
				s.mu.Lock()
				cur := s.currentCmd
				connected := s.connected
				s.mu.Unlock()
				if cur != cmd || !connected {
					break
				}
				time.Sleep(50 * time.Millisecond)
			}
			s.mu.Lock()
			cur := s.currentCmd
			s.mu.Unlock()
			if cur == cmd {
				killProcess(cmd)
			}
		}
	} else if cmd != nil {
		killProcess(cmd)
	}
	return s.waitReady(ctx, prevSeq, timeout)
}

func killProcess(cmd *exec.Cmd) {
	if cmd == nil || cmd.Process == nil {
		return
	}
	_ = cmd.Process.Kill()
}

func (s *Supervisor) waitReady(ctx context.Context, afterSeq uint64, timeout time.Duration) error {
	deadline := time.Now().Add(timeout)
	for {
		s.mu.Lock()
		ready := s.connected && s.applyAck && s.connSeq > afterSeq
		s.mu.Unlock()
		if ready {
			// Small stability window so a new binary that crashes immediately
			// after connecting is treated as a failed health check.
			select {
			case <-ctx.Done():
				return ctx.Err()
			case <-time.After(200 * time.Millisecond):
			}
			s.mu.Lock()
			still := s.connected && s.applyAck && s.connSeq > afterSeq
			s.mu.Unlock()
			if still {
				return nil
			}
		}
		if time.Now().After(deadline) {
			return fmt.Errorf("data plane did not become ready within %s", timeout)
		}
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-time.After(100 * time.Millisecond):
		}
	}
}

// Apply pushes the current full ServerConfig to the data plane and waits for
// its acknowledgement. While the data plane is offline it only marks the
// configuration dirty: that is still not an error (the config is persisted and
// replayed on the next connection).
func (s *Supervisor) Apply() error {
	s.applyMu.Lock()
	defer s.applyMu.Unlock()
	conn := s.currentConn()
	if conn == nil {
		s.mu.Lock()
		s.needsApply = true
		s.mu.Unlock()
		return nil
	}
	return s.applyAndWait(conn)
}

// applyAndWait sends the full config on conn and blocks until the data plane
// answers op=apply, the connection drops, or applyAckTimeout expires. Any
// failure marks the configuration dirty so the next connection replays it.
// Callers must hold applyMu.
func (s *Supervisor) applyAndWait(conn net.Conn) error {
	done := make(chan error, 1)
	s.mu.Lock()
	s.applyWait = done
	s.mu.Unlock()

	err := s.sendApply(conn)
	if err != nil {
		s.clearApplyWait(done)
		s.recordApply(err)
		return err
	}
	select {
	case err = <-done:
	case <-time.After(applyAckTimeout):
		s.clearApplyWait(done)
		err = fmt.Errorf("data plane did not acknowledge apply within %s", applyAckTimeout)
	}
	s.recordApply(err)
	return err
}

func (s *Supervisor) clearApplyWait(done chan error) {
	s.mu.Lock()
	if s.applyWait == done {
		s.applyWait = nil
	}
	s.mu.Unlock()
}

// recordApply stores the last apply outcome for GET /api/overview
// (server.apply) and keeps the dirty flag in sync.
func (s *Supervisor) recordApply(err error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.applyAt = time.Now().Unix()
	if err != nil {
		s.applyErr = err.Error()
		s.needsApply = true
		return
	}
	s.applyErr = ""
	s.needsApply = false
}

// applyStatusLocked renders the last apply outcome for the overview snapshot.
func (s *Supervisor) applyStatusLocked() ApplyStatus {
	portErrors := make(map[string]string, len(s.portErrors))
	for name, msg := range s.portErrors {
		portErrors[name] = msg
	}
	return ApplyStatus{
		Ok:         s.applyErr == "",
		Pending:    s.needsApply,
		Error:      s.applyErr,
		PortErrors: portErrors,
		At:         s.applyAt,
	}
}

// failApplyWaitLocked wakes a pending Apply when the control connection goes
// away mid-apply, so the caller learns immediately instead of timing out.
func (s *Supervisor) failApplyWaitLocked() {
	if s.applyWait == nil {
		return
	}
	waiter := s.applyWait
	s.applyWait = nil
	select {
	case waiter <- errConnLost:
	default:
	}
}

func (s *Supervisor) currentConn() net.Conn {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.conn
}

func (s *Supervisor) sendApply(conn net.Conn) error {
	if s.provider == nil {
		return errors.New("no config provider")
	}
	cfg, err := s.provider()
	if err != nil {
		return fmt.Errorf("build server config: %w", err)
	}
	// Pending client update directives are merged at apply assembly time, so
	// offline clients receive them on their next apply as well.
	s.clientUpdates.Merge(&cfg)
	if err := s.writeLine(conn, map[string]any{"op": "apply", "config": cfg}); err != nil {
		return fmt.Errorf("send apply: %w", err)
	}
	s.log.Info("applied server config",
		"tunnels", len(cfg.Tunnels), "clients", len(cfg.Clients), "certs", len(cfg.Certs))
	return nil
}

// State returns a snapshot of runtime stats, rates and history.
func (s *Supervisor) State() State {
	s.mu.Lock()
	defer s.mu.Unlock()
	stats := s.snapshot
	if len(s.portErrors) > 0 {
		tunnels := make(map[string]TunnelStats, len(stats.Tunnels)+len(s.portErrors))
		for k, v := range stats.Tunnels {
			tunnels[k] = v
		}
		for name, msg := range s.portErrors {
			ts := tunnels[name]
			ts.Online = false
			ts.ActiveStreams = 0
			ts.Error = msg
			tunnels[name] = ts
		}
		stats.Tunnels = tunnels
	}
	st := State{
		Stats:     stats,
		RxBps:     s.lastRxBps,
		TxBps:     s.lastTxBps,
		Connected: s.connected,
		Apply:     s.applyStatusLocked(),
		Series:    make([]SeriesPoint, len(s.series)),
	}
	copy(st.Series, s.series)
	return st
}

func (s *Supervisor) run(ctx context.Context) {
	defer s.wg.Done()
	for {
		if ctx.Err() != nil {
			s.markOffline()
			return
		}
		gen, err := s.spawn()
		if err != nil {
			if ctx.Err() != nil {
				s.markOffline()
				return
			}
			s.log.Warn("failed to start rust data plane", "bin", s.rustBin, "err", err,
				"retry_in", spawnRetryDelay.String())
			if !sleepCtx(ctx, spawnRetryDelay) {
				s.markOffline()
				return
			}
			continue
		}
		s.log.Info("started rust data plane", "bin", s.rustBin,
			"pid", gen.cmd.Process.Pid, "socket", s.sockPath)

		for ctx.Err() == nil && !gen.hasExited() {
			conn, err := s.dial(ctx, gen)
			if err != nil {
				if ctx.Err() != nil || gen.hasExited() {
					break
				}
				if !sleepCtx(ctx, connectRetry) {
					break
				}
				continue
			}
			s.attach(conn)
			s.log.Info("connected to rust control socket", "socket", s.sockPath)
			s.onConnected(conn)
			err = s.readLoop(ctx, conn, gen)
			s.detach(conn)
			if err != nil && ctx.Err() == nil && !gen.hasExited() {
				s.log.Warn("rust control connection lost", "err", err)
			}
			if ctx.Err() != nil || gen.hasExited() {
				break
			}
			if !sleepCtx(ctx, connectRetry) {
				break
			}
		}

		s.stopGeneration(gen)
		if ctx.Err() != nil {
			s.markOffline()
			return
		}
		s.log.Warn("rust data plane exited, restarting", "err", gen.exitErr(), "in", restartDelay.String())
		s.markOffline()
		if !sleepCtx(ctx, restartDelay) {
			return
		}
	}
}

type generation struct {
	cmd  *exec.Cmd
	done chan struct{}
	mu   sync.Mutex
	err  error
}

func (g *generation) hasExited() bool {
	select {
	case <-g.done:
		return true
	default:
		return false
	}
}

func (g *generation) exitErr() error {
	g.mu.Lock()
	defer g.mu.Unlock()
	return g.err
}

func (s *Supervisor) commandArgs() []string {
	// pierce-server has no subcommand; flags only.
	return []string{"--control", "unix:" + s.sockPath}
}

func (s *Supervisor) spawn() (*generation, error) {
	if s.rustBin == "" {
		return nil, errors.New("rust_bin is empty")
	}
	if err := os.MkdirAll(filepath.Dir(s.sockPath), 0o700); err != nil {
		return nil, fmt.Errorf("create socket dir: %w", err)
	}
	if err := os.Chmod(filepath.Dir(s.sockPath), 0o700); err != nil {
		return nil, fmt.Errorf("secure socket dir: %w", err)
	}
	// A stale socket from a previous crash must not block the new process.
	_ = os.Remove(s.sockPath)

	cmd := exec.Command(s.rustBin, s.commandArgs()...)
	cmd.Stdout = &logWriter{log: s.log, level: slog.LevelInfo, prefix: "rust.stdout"}
	cmd.Stderr = &logWriter{log: s.log, level: slog.LevelWarn, prefix: "rust.stderr"}
	if err := cmd.Start(); err != nil {
		return nil, err
	}
	s.mu.Lock()
	s.currentCmd = cmd
	s.mu.Unlock()
	gen := &generation{cmd: cmd, done: make(chan struct{})}
	go func() {
		err := cmd.Wait()
		gen.mu.Lock()
		gen.err = err
		gen.mu.Unlock()
		close(gen.done)
		// Wake up the reader if the process died while connected.
		s.mu.Lock()
		if s.currentCmd == cmd {
			s.currentCmd = nil
		}
		conn := s.conn
		s.mu.Unlock()
		if conn != nil {
			_ = conn.Close()
		}
	}()
	return gen, nil
}

func (s *Supervisor) dial(ctx context.Context, gen *generation) (net.Conn, error) {
	for {
		if ctx.Err() != nil {
			return nil, ctx.Err()
		}
		if gen.hasExited() {
			return nil, errProcessExited
		}
		conn, err := net.DialTimeout("unix", s.sockPath, dialTimeout)
		if err == nil {
			return conn, nil
		}
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
		case <-gen.done:
			return nil, errProcessExited
		case <-time.After(200 * time.Millisecond):
		}
	}
}

func (s *Supervisor) attach(conn net.Conn) {
	s.mu.Lock()
	s.conn = conn
	s.connected = true
	s.shutdownSent = false
	s.applyAck = false
	s.connSeq++
	s.mu.Unlock()
}

func (s *Supervisor) detach(conn net.Conn) {
	s.mu.Lock()
	if s.conn == conn {
		s.conn = nil
		s.connected = false
		s.applyAck = false
		s.failApplyWaitLocked()
		s.offlineLocked()
		s.lastRxBps = 0
		s.lastTxBps = 0
		s.hasPrev = false
	}
	s.mu.Unlock()
	_ = conn.Close()
}

func (s *Supervisor) markOffline() {
	s.mu.Lock()
	s.connected = false
	s.applyAck = false
	s.failApplyWaitLocked()
	s.offlineLocked()
	s.lastRxBps = 0
	s.lastTxBps = 0
	s.mu.Unlock()
}

func (s *Supervisor) offlineLocked() {
	snap := s.snapshot
	if snap.Clients != nil {
		cs := make(map[string]ClientStats, len(snap.Clients))
		for k, v := range snap.Clients {
			v.Online = false
			v.IdleConns = 0
			cs[k] = v
		}
		snap.Clients = cs
	}
	if snap.Tunnels != nil {
		ts := make(map[string]TunnelStats, len(snap.Tunnels))
		for k, v := range snap.Tunnels {
			v.Online = false
			v.ActiveStreams = 0
			v.Error = ""
			ts[k] = v
		}
		snap.Tunnels = ts
	}
	s.portErrors = nil
	snap.ActiveStreams = 0
	snap.UptimeSec = 0
	s.snapshot = snap
}

func (s *Supervisor) stopGeneration(gen *generation) {
	conn := s.currentConn()
	s.mu.Lock()
	alreadySent := s.shutdownSent
	s.mu.Unlock()
	sentShutdown := alreadySent
	if conn != nil && !gen.hasExited() {
		if err := s.writeLine(conn, map[string]any{"op": "shutdown"}); err == nil {
			sentShutdown = true
			s.mu.Lock()
			s.shutdownSent = true
			s.mu.Unlock()
			s.log.Info("sent shutdown op to rust data plane")
		}
	}
	s.mu.Lock()
	if s.conn != nil {
		_ = s.conn.Close()
		s.conn = nil
	}
	s.connected = false
	s.failApplyWaitLocked()
	s.mu.Unlock()

	if gen.hasExited() {
		s.markOffline()
		return
	}
	grace := time.Second
	if sentShutdown && !alreadySent {
		grace = shutdownGrace
	}
	timer := time.NewTimer(grace)
	defer timer.Stop()
	select {
	case <-gen.done:
	case <-timer.C:
		if gen.cmd.Process != nil {
			_ = gen.cmd.Process.Kill()
		}
		select {
		case <-gen.done:
		case <-time.After(time.Second):
		}
	}
	s.markOffline()
}

func (s *Supervisor) onConnected(conn net.Conn) {
	s.applyMu.Lock()
	err := s.sendApply(conn)
	s.applyMu.Unlock()
	if err != nil {
		s.log.Error("initial apply failed", "err", err)
	} else {
		// A fresh connection always receives the full config, so a config
		// dropped while the data plane was offline counts as replayed.
		s.mu.Lock()
		s.needsApply = false
		s.mu.Unlock()
	}
	// Ask for an immediate stats snapshot in addition to the 2s pushes.
	if err := s.writeLine(conn, map[string]any{"op": "stats"}); err != nil {
		s.log.Debug("send stats op failed", "err", err)
	}
}

func (s *Supervisor) writeLine(conn net.Conn, v any) error {
	data, err := json.Marshal(v)
	if err != nil {
		return err
	}
	data = append(data, '\n')
	s.writeMu.Lock()
	defer s.writeMu.Unlock()
	_ = conn.SetWriteDeadline(time.Now().Add(3 * time.Second))
	_, err = conn.Write(data)
	_ = conn.SetWriteDeadline(time.Time{})
	return err
}

type readResult struct {
	line []byte
	err  error
}

func (s *Supervisor) readLoop(ctx context.Context, conn net.Conn, gen *generation) error {
	ch := make(chan readResult, 16)
	go func() {
		r := bufio.NewReaderSize(conn, 64*1024)
		for {
			line, err := r.ReadBytes('\n')
			if len(line) > 0 {
				select {
				case ch <- readResult{line: line}:
				case <-ctx.Done():
					return
				}
			}
			if err != nil {
				select {
				case ch <- readResult{err: err}:
				case <-ctx.Done():
				}
				return
			}
		}
	}()

	for {
		select {
		case <-ctx.Done():
			// Graceful shutdown: tell the data plane to stop and keep the
			// connection open briefly so it can finish and reply.
			if err := s.writeLine(conn, map[string]any{"op": "shutdown"}); err == nil {
				s.mu.Lock()
				s.shutdownSent = true
				s.mu.Unlock()
				if gen != nil {
					timer := time.NewTimer(2 * time.Second)
					select {
					case <-gen.done:
					case <-timer.C:
					}
					timer.Stop()
				}
			}
			_ = conn.Close()
			return ctx.Err()
		case res := <-ch:
			if len(res.line) > 0 {
				if line := strings.TrimSpace(string(res.line)); line != "" {
					s.handleLine(line)
				}
			}
			if res.err != nil {
				return res.err
			}
		}
	}
}

type inboundMessage struct {
	Event      string            `json:"event"`
	Level      string            `json:"level"`
	Msg        string            `json:"msg"`
	Op         string            `json:"op"`
	Ok         *bool             `json:"ok"`
	Error      *inboundError     `json:"error"`
	Stats      *StatsSnapshot    `json:"stats"`
	PortErrors map[string]string `json:"port_errors"`
}

type inboundError struct {
	Code    string `json:"code"`
	Message string `json:"message"`
}

func (s *Supervisor) handleLine(line string) {
	var m inboundMessage
	if err := json.Unmarshal([]byte(line), &m); err != nil {
		s.log.Warn("invalid control message", "err", err)
		return
	}
	switch m.Event {
	case "stats":
		if m.Stats != nil {
			s.handleStats(*m.Stats)
		}
	case "log":
		s.logRustLog(m.Level, m.Msg)
	default:
		if m.Stats != nil {
			s.handleStats(*m.Stats)
		}
	}
	if m.Op == "apply" {
		s.handleApplyAck(m)
	} else if m.Ok != nil && !*m.Ok {
		code, msg := "error", ""
		if m.Error != nil {
			code, msg = m.Error.Code, m.Error.Message
		}
		s.log.Warn("rust control op failed", "op", m.Op, "code", code, "message", msg)
	}
}

// handleApplyAck resolves a pending Apply with the data plane's answer and
// records the outcome for GET /api/overview (server.apply).
func (s *Supervisor) handleApplyAck(m inboundMessage) {
	if m.Ok == nil || *m.Ok {
		s.setPortErrors(m.PortErrors)
		s.mu.Lock()
		s.applyAck = true
		waiter := s.applyWait
		s.applyWait = nil
		s.mu.Unlock()
		if waiter != nil {
			select {
			case waiter <- nil:
			default:
			}
		}
		for name, msg := range m.PortErrors {
			s.log.Warn("tunnel port bind error", "tunnel", name, "error", msg)
		}
		return
	}
	code, msg := "error", ""
	if m.Error != nil {
		code, msg = m.Error.Code, m.Error.Message
	}
	s.log.Warn("rust control op failed", "op", m.Op, "code", code, "message", msg)
	s.mu.Lock()
	waiter := s.applyWait
	s.applyWait = nil
	s.mu.Unlock()
	err := fmt.Errorf("data plane rejected apply: %s: %s", code, msg)
	if waiter != nil {
		select {
		case waiter <- err:
		default:
		}
		return
	}
	// No caller is waiting (e.g. the initial apply on connect).
	s.recordApply(err)
}

func (s *Supervisor) setPortErrors(in map[string]string) {
	var cp map[string]string
	if len(in) > 0 {
		cp = make(map[string]string, len(in))
		for k, v := range in {
			cp[k] = v
		}
	}
	s.mu.Lock()
	s.portErrors = cp
	s.mu.Unlock()
}

func (s *Supervisor) logRustLog(level, msg string) {
	if msg == "" {
		return
	}
	switch strings.ToLower(level) {
	case "error":
		s.log.Error(msg, "src", "rust")
	case "warn", "warning":
		s.log.Warn(msg, "src", "rust")
	case "debug":
		s.log.Debug(msg, "src", "rust")
	default:
		s.log.Info(msg, "src", "rust")
	}
}

func (s *Supervisor) handleStats(stats StatsSnapshot) {
	s.mu.Lock()

	if stats.Ts == 0 {
		stats.Ts = time.Now().Unix()
	}

	var rx, tx, reqs int64
	for _, t := range stats.Tunnels {
		rx += t.RxBytes
		tx += t.TxBytes
		reqs += t.Requests
	}

	var rxBps, txBps, reqDelta int64
	if s.hasPrev {
		dt := stats.Ts - s.prevTs
		if dt <= 0 {
			dt = 2
		}
		drx := rx - s.prevRx
		if drx < 0 {
			drx = 0
		}
		dtx := tx - s.prevTx
		if dtx < 0 {
			dtx = 0
		}
		dreq := reqs - s.prevReqs
		if dreq < 0 {
			dreq = 0
		}
		rxBps = drx / dt
		txBps = dtx / dt
		reqDelta = dreq
	}
	s.prevRx, s.prevTx, s.prevReqs, s.prevTs = rx, tx, reqs, stats.Ts
	s.hasPrev = true
	s.lastRxBps, s.lastTxBps = rxBps, txBps
	s.snapshot = stats
	s.connected = true

	s.series = append(s.series, SeriesPoint{T: stats.Ts, RxBps: rxBps, TxBps: txBps, Reqs: reqDelta})
	if len(s.series) > seriesSize {
		trimmed := make([]SeriesPoint, seriesSize)
		copy(trimmed, s.series[len(s.series)-seriesSize:])
		s.series = trimmed
	}
	snap := s.snapshot
	updates := s.clientUpdates
	s.mu.Unlock()
	if updates != nil {
		updates.ObserveStats(snap)
	}
}

func sleepCtx(ctx context.Context, d time.Duration) bool {
	timer := time.NewTimer(d)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return false
	case <-timer.C:
		return true
	}
}

type logWriter struct {
	log    *slog.Logger
	level  slog.Level
	prefix string
}

func (w *logWriter) Write(p []byte) (int, error) {
	for _, line := range strings.Split(strings.TrimRight(string(p), "\r\n"), "\n") {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		w.log.Log(context.Background(), w.level, line, "src", w.prefix)
	}
	return len(p), nil
}
