// Command pierce-init is the resident launcher for pierced. It keeps the
// control plane supervised across self-updates: when pierced exits with code
// 76 it restarts immediately, verifies /api/health and rolls back to the saved
// backup if the new binary never becomes healthy.
package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"strings"
	"syscall"
	"time"

	"pierce/pierced/internal/config"
	"pierce/pierced/internal/updater"
)

const (
	healthPollInterval = 250 * time.Millisecond
	healthTimeout      = 30 * time.Second
	shutdownGrace      = 10 * time.Second
	crashWindow        = 60 * time.Second
	maxCrashes         = 5
)

type procExit struct {
	pid  int
	code int
}

type healthResult struct {
	gen int
	ok  bool
	err error
}

type launcher struct {
	cfgPath     string
	binPath     string
	markerPath  string
	healthURL   string
	keepBackups int

	sigCh    chan os.Signal
	exitCh   chan procExit
	healthCh chan healthResult

	gen      int
	childPid int
	crashes  []time.Time
}

func main() {
	code, err := run()
	if err != nil {
		fmt.Fprintf(os.Stderr, "pierce-init: %v\n", err)
		if code == 0 {
			code = 1
		}
	}
	os.Exit(code)
}

func run() (int, error) {
	configFlag := flag.String("config", "pierced.toml", "path to pierced TOML config")
	binaryFlag := flag.String("binary", "", "path to pierced binary (default: pierced next to pierce-init, then PATH)")
	flag.Parse()

	exeDir, err := config.ExecutableDir()
	if err != nil {
		return 1, err
	}
	cfgPath := config.ResolveConfigPath(*configFlag, exeDir)
	cfg, err := config.Load(cfgPath)
	if err != nil {
		return 1, err
	}
	healthURL, err := healthURLFor(cfg.Listen)
	if err != nil {
		return 1, err
	}
	binPath, err := resolveBinary(*binaryFlag, exeDir)
	if err != nil {
		return 1, err
	}

	l := &launcher{
		cfgPath:     cfgPath,
		binPath:     binPath,
		markerPath:  updater.MarkerPath(cfg.DataDir),
		healthURL:   healthURL,
		keepBackups: cfg.UpdateKeepBackups,
		sigCh:       make(chan os.Signal, 8),
		exitCh:      make(chan procExit, 32),
		healthCh:    make(chan healthResult, 8),
	}
	signal.Notify(l.sigCh, syscall.SIGTERM, syscall.SIGINT)

	sigchld := make(chan os.Signal, 16)
	signal.Notify(sigchld, syscall.SIGCHLD)
	go reapLoop(sigchld, l.exitCh)

	slog.Info("pierce-init starting", "binary", binPath, "config", cfgPath, "health", healthURL)
	return l.loop(), nil
}

// reapLoop reaps every exited child via wait4(WNOHANG). It never uses cmd.Wait
// so the main process exit can be matched by pid.
func reapLoop(sigchld <-chan os.Signal, exitCh chan<- procExit) {
	for range sigchld {
		for {
			var ws syscall.WaitStatus
			pid, err := syscall.Wait4(-1, &ws, syscall.WNOHANG, nil)
			if pid <= 0 {
				if err == syscall.EINTR {
					continue
				}
				break
			}
			exitCh <- procExit{pid: pid, code: exitCode(ws)}
		}
	}
}

func exitCode(ws syscall.WaitStatus) int {
	if ws.Exited() {
		return ws.ExitStatus()
	}
	if ws.Signaled() {
		return 128 + int(ws.Signal())
	}
	return 1
}

type childOutcome int

const (
	outcomeRestart childOutcome = iota
	outcomeExit0
	outcomeExit1
)

func (l *launcher) loop() int {
	for {
		marker, isUpdate := l.loadPendingMarker()
		pid, err := l.startChild()
		if err != nil {
			slog.Error("start pierced failed", "binary", l.binPath, "err", err)
			if isUpdate && marker != nil {
				if rbErr := l.rollback(marker, fmt.Sprintf("start new pierced failed: %v", err)); rbErr != nil {
					slog.Error("rollback failed", "err", rbErr)
					return 1
				}
				continue
			}
			if !l.recordCrash() {
				return 1
			}
			if !l.sleepBackoff() {
				return 0
			}
			continue
		}
		l.childPid = pid
		if isUpdate {
			slog.Info("verifying updated pierced", "pid", pid, "from", marker.OldVersion, "to", marker.NewVersion)
		} else {
			slog.Info("pierced started", "pid", pid)
		}
		switch l.superviseChild(pid, isUpdate, marker) {
		case outcomeExit0:
			return 0
		case outcomeExit1:
			return 1
		}
	}
}

func (l *launcher) superviseChild(pid int, isUpdate bool, marker *updater.UpdateMarker) childOutcome {
	l.gen++
	gen := l.gen
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go l.pollHealth(ctx, gen)

	for {
		select {
		case sig := <-l.sigCh:
			l.shutdown(pid, sig)
			l.childPid = 0
			return outcomeExit0
		case ex := <-l.exitCh:
			if ex.pid != pid {
				continue
			}
			l.childPid = 0
			// Clean up any grandchildren left behind by a crash/exit that skipped
			// pierced's graceful supervisor shutdown.
			l.killGroup(pid)
			switch {
			case ex.code == updater.ExitRestartForUpdate:
				slog.Info("pierced exited for update; restarting immediately", "exit_code", ex.code)
				l.crashes = nil
				return outcomeRestart
			case ex.code == 0:
				slog.Info("pierced stopped normally")
				return outcomeExit0
			default:
				slog.Warn("pierced crashed", "exit_code", ex.code)
				if isUpdate && marker != nil {
					if rbErr := l.rollback(marker, fmt.Sprintf("new pierced exited with code %d before becoming healthy", ex.code)); rbErr != nil {
						slog.Error("rollback failed", "err", rbErr)
						return outcomeExit1
					}
					return outcomeRestart
				}
				if !l.recordCrash() {
					return outcomeExit1
				}
				if !l.sleepBackoff() {
					return outcomeExit0
				}
				return outcomeRestart
			}
		case hr := <-l.healthCh:
			if hr.gen != gen {
				continue
			}
			if !isUpdate || marker == nil {
				continue
			}
			if hr.ok {
				slog.Info("updated pierced is healthy", "from", marker.OldVersion, "to", marker.NewVersion)
				l.finalizeHealthy(marker)
				l.crashes = nil
				isUpdate = false
				marker = nil
				continue
			}
			slog.Warn("updated pierced failed health check; rolling back", "err", hr.err)
			l.stopChild(pid)
			l.childPid = 0
			if rbErr := l.rollback(marker, fmt.Sprintf("health check failed: %v", hr.err)); rbErr != nil {
				slog.Error("rollback failed", "err", rbErr)
				return outcomeExit1
			}
			return outcomeRestart
		}
	}
}

func (l *launcher) startChild() (int, error) {
	attr := &os.ProcAttr{
		Env:   os.Environ(),
		Files: []*os.File{os.Stdin, os.Stdout, os.Stderr},
		// Own process group so a rollback/crash cleanup can also reap the
		// pierce-server grandchild if pierced exited without stopping it.
		Sys: &syscall.SysProcAttr{Setpgid: true},
	}
	proc, err := os.StartProcess(l.binPath, []string{l.binPath, "--config", l.cfgPath}, attr)
	if err != nil {
		return 0, err
	}
	pid := proc.Pid
	_ = proc.Release()
	return pid, nil
}

func (l *launcher) pollHealth(ctx context.Context, gen int) {
	client := &http.Client{Timeout: time.Second}
	deadline := time.Now().Add(healthTimeout)
	var lastErr error
	for {
		req, err := http.NewRequestWithContext(ctx, http.MethodGet, l.healthURL, nil)
		if err != nil {
			lastErr = err
			break
		}
		resp, err := client.Do(req)
		if err == nil {
			_, _ = io.Copy(io.Discard, resp.Body)
			_ = resp.Body.Close()
			if resp.StatusCode >= 200 && resp.StatusCode < 300 {
				select {
				case l.healthCh <- healthResult{gen: gen, ok: true}:
				case <-ctx.Done():
				}
				return
			}
			lastErr = fmt.Errorf("health status %d", resp.StatusCode)
		} else {
			lastErr = err
		}
		if time.Now().After(deadline) {
			select {
			case l.healthCh <- healthResult{gen: gen, ok: false, err: lastErr}:
			case <-ctx.Done():
			}
			return
		}
		select {
		case <-ctx.Done():
			return
		case <-time.After(healthPollInterval):
		}
	}
	if lastErr == nil {
		lastErr = errors.New("health check aborted")
	}
	select {
	case l.healthCh <- healthResult{gen: gen, ok: false, err: lastErr}:
	case <-ctx.Done():
	}
}

func (l *launcher) loadPendingMarker() (*updater.UpdateMarker, bool) {
	m, err := updater.ReadMarker(l.markerPath)
	if err != nil {
		slog.Warn("read update marker failed", "path", l.markerPath, "err", err)
		return nil, false
	}
	if m == nil || m.State != updater.MarkerStatePending {
		return nil, false
	}
	return m, true
}

func (l *launcher) finalizeHealthy(marker *updater.UpdateMarker) {
	m := *marker
	m.State = updater.MarkerStateHealthy
	m.Error = ""
	if err := updater.WriteMarker(l.markerPath, &m); err != nil {
		slog.Error("write healthy marker failed", "path", l.markerPath, "err", err)
		return
	}
	updater.PruneSelfBackups(l.binPath, l.keepBackups)
}

func (l *launcher) rollback(marker *updater.UpdateMarker, reason string) error {
	if l.childPid != 0 {
		l.stopChild(l.childPid)
		l.childPid = 0
	}
	if strings.TrimSpace(marker.Backup) == "" {
		return fmt.Errorf("update marker has no backup path")
	}
	if err := restoreBackup(marker.Backup, l.binPath); err != nil {
		return fmt.Errorf("restore %s from %s: %w", l.binPath, marker.Backup, err)
	}
	m := *marker
	m.State = updater.MarkerStateRolledBack
	m.Error = reason
	if err := updater.WriteMarker(l.markerPath, &m); err != nil {
		return fmt.Errorf("write rolled_back marker: %w", err)
	}
	l.crashes = nil
	slog.Warn("rolled back pierced", "backup", marker.Backup, "reason", reason)
	return nil
}

func (l *launcher) killGroup(pid int) {
	if pid <= 0 {
		return
	}
	if err := syscall.Kill(-pid, syscall.SIGKILL); err != nil && !errors.Is(err, syscall.ESRCH) {
		slog.Warn("kill process group failed", "pid", pid, "err", err)
	}
}

func (l *launcher) stopChild(pid int) {
	if pid <= 0 {
		return
	}
	l.killGroup(pid)
	if !l.waitExit(pid, 5*time.Second) {
		slog.Warn("pierced did not exit after SIGKILL", "pid", pid)
	}
}

func (l *launcher) shutdown(pid int, sig os.Signal) {
	if pid > 0 {
		if s, ok := sig.(syscall.Signal); ok {
			_ = syscall.Kill(pid, s)
		}
		if !l.waitExit(pid, shutdownGrace) {
			slog.Warn("pierced did not stop in time; sending SIGKILL", "pid", pid)
			l.killGroup(pid)
			_ = l.waitExit(pid, 2*time.Second)
		}
		l.killGroup(pid)
	}
	slog.Info("pierce-init stopped", "signal", sig.String())
}

func (l *launcher) waitExit(pid int, timeout time.Duration) bool {
	timer := time.NewTimer(timeout)
	defer timer.Stop()
	for {
		select {
		case ex := <-l.exitCh:
			if ex.pid == pid {
				return true
			}
		case <-timer.C:
			return false
		}
	}
}

func (l *launcher) recordCrash() bool {
	now := time.Now()
	cutoff := now.Add(-crashWindow)
	kept := l.crashes[:0]
	for _, t := range l.crashes {
		if t.After(cutoff) {
			kept = append(kept, t)
		}
	}
	l.crashes = append(kept, now)
	if len(l.crashes) >= maxCrashes {
		slog.Error("pierced crashed too many times; giving up", "crashes", len(l.crashes), "window", crashWindow.String())
		return false
	}
	return true
}

func (l *launcher) backoffDelay() time.Duration {
	n := len(l.crashes)
	if n < 1 {
		n = 1
	}
	d := time.Second
	for i := 1; i < n; i++ {
		if d >= 30*time.Second {
			break
		}
		d *= 2
	}
	if d > 30*time.Second {
		d = 30 * time.Second
	}
	return d
}

func (l *launcher) sleepBackoff() bool {
	delay := l.backoffDelay()
	slog.Info("restarting pierced after backoff", "delay", delay.String())
	timer := time.NewTimer(delay)
	defer timer.Stop()
	select {
	case sig := <-l.sigCh:
		slog.Info("pierce-init stopped during backoff", "signal", sig.String())
		return false
	case <-timer.C:
		return true
	}
}

func healthURLFor(listen string) (string, error) {
	host, port, err := net.SplitHostPort(strings.TrimSpace(listen))
	if err != nil {
		return "", fmt.Errorf("parse listen %q: %w", listen, err)
	}
	switch host {
	case "", "0.0.0.0", "::", "[::]":
		host = "127.0.0.1"
	}
	return "http://" + net.JoinHostPort(host, port) + "/api/health", nil
}

func resolveBinary(flagVal, exeDir string) (string, error) {
	candidates := make([]string, 0, 2)
	if strings.TrimSpace(flagVal) != "" {
		v := strings.TrimSpace(flagVal)
		if filepath.IsAbs(v) {
			candidates = append(candidates, v)
		} else {
			if abs, err := filepath.Abs(v); err == nil {
				candidates = append(candidates, abs)
			}
			candidates = append(candidates, filepath.Join(exeDir, v))
		}
	} else {
		candidates = append(candidates, filepath.Join(exeDir, "pierced"))
	}
	for _, c := range candidates {
		if fi, err := os.Stat(c); err == nil && !fi.IsDir() {
			if real, err := filepath.EvalSymlinks(c); err == nil {
				c = real
			}
			if abs, err := filepath.Abs(c); err == nil {
				c = abs
			}
			return c, nil
		}
	}
	name := "pierced"
	if strings.TrimSpace(flagVal) != "" {
		name = flagVal
	}
	if p, err := exec.LookPath(name); err == nil {
		if real, err := filepath.EvalSymlinks(p); err == nil {
			p = real
		}
		return p, nil
	}
	if len(candidates) > 0 {
		return "", fmt.Errorf("pierced binary not found: %s", candidates[0])
	}
	return "", fmt.Errorf("pierced binary %q not found in PATH", name)
}

func restoreBackup(backupPath, target string) error {
	in, err := os.Open(backupPath)
	if err != nil {
		return err
	}
	defer in.Close()
	dir := filepath.Dir(target)
	tmp, err := os.CreateTemp(dir, ".pierce-restore-*")
	if err != nil {
		return err
	}
	tmpName := tmp.Name()
	cleanup := true
	defer func() {
		if cleanup {
			_ = os.Remove(tmpName)
		}
	}()
	if _, err := io.Copy(tmp, in); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Chmod(0o755); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	if err := os.Rename(tmpName, target); err != nil {
		return err
	}
	cleanup = false
	if d, err := os.Open(dir); err == nil {
		_ = d.Sync()
		_ = d.Close()
	}
	return nil
}
