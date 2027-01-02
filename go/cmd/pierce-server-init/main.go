// Command pierce-server-init is the life-bound supervisor of pierced: it starts
// the control plane and shares its fate. The only thing it does on its own is
// restart the subject when the subject asks for it (exit code 76, "binary
// swapped, restart me"); any other exit code is mirrored and the launcher exits
// too, leaving the process restart policy to systemd / docker.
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
	defaultHealthWait  = 30 * time.Second
	defaultShutdown    = 10 * time.Second
	defaultKillWait    = 5 * time.Second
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

// childResult is the single decision the launcher can make about a finished
// subject: restart it right away, or die with it.
type childResult struct {
	restart bool
	code    int
}

type launcher struct {
	cfgPath     string
	binPath     string
	markerPath  string
	healthURL   string
	webDir      string
	keepBackups int

	// Durations; tests shorten them.
	healthWait    time.Duration
	shutdownGrace time.Duration
	killWait      time.Duration

	sigCh    chan os.Signal
	exitCh   chan procExit
	healthCh chan healthResult

	gen      int
	childPid int
}

func main() {
	code, err := run()
	if err != nil {
		fmt.Fprintf(os.Stderr, "pierce-server-init: %v\n", err)
		if code == 0 {
			code = 1
		}
	}
	os.Exit(code)
}

func run() (int, error) {
	configFlag := flag.String("config", "pierced.toml", "path to pierced TOML config")
	binaryFlag := flag.String("binary", "", "path to pierced binary (default: pierced next to pierce-server-init, then PATH)")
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
		cfgPath:       cfgPath,
		binPath:       binPath,
		markerPath:    updater.MarkerPath(cfg.DataDir),
		healthURL:     healthURL,
		webDir:        cfg.WebDir,
		keepBackups:   cfg.UpdateKeepBackups,
		healthWait:    defaultHealthWait,
		shutdownGrace: defaultShutdown,
		killWait:      defaultKillWait,
		sigCh:         make(chan os.Signal, 8),
		exitCh:        make(chan procExit, 32),
		healthCh:      make(chan healthResult, 8),
	}
	signal.Notify(l.sigCh, syscall.SIGTERM, syscall.SIGINT)

	sigchld := make(chan os.Signal, 16)
	signal.Notify(sigchld, syscall.SIGCHLD)
	go reapLoop(sigchld, l.exitCh)

	slog.Info("pierce-server-init starting", "binary", binPath, "config", cfgPath, "health", healthURL)
	return l.loop(), nil
}

// reapLoop reaps every exited child via wait4(WNOHANG). It never uses cmd.Wait
// so the subject exit can be matched by pid.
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

// shouldRestart reports whether a subject exit code means "my binary is already
// swapped, start me again". It is the launcher's only restart rule: no crash
// counting, no backoff.
func shouldRestart(code int) bool {
	return code == updater.ExitRestartForUpdate
}

func (l *launcher) loop() int {
	for {
		marker, isUpdate := l.loadPendingMarker()
		pid, err := l.startSubject()
		if err != nil {
			slog.Error("start pierced failed", "binary", l.binPath, "err", err)
			if isUpdate && marker != nil {
				if rbErr := l.rollback(marker, fmt.Sprintf("start new pierced failed: %v", err)); rbErr != nil {
					slog.Error("rollback failed", "err", rbErr)
					return 1
				}
				continue
			}
			return 1
		}
		l.childPid = pid
		if isUpdate {
			slog.Info("verifying updated pierced", "pid", pid, "from", marker.OldVersion, "to", marker.NewVersion)
		} else {
			slog.Info("pierced started", "pid", pid)
		}
		res := l.supervise(pid, isUpdate, marker)
		if res.restart {
			continue
		}
		return res.code
	}
}

// supervise waits for the subject to finish and decides what happens next. The
// health gate is only armed on the 76-restart path (isUpdate): every other exit
// is mirrored to the launcher, which then ends the whole unit.
func (l *launcher) supervise(pid int, isUpdate bool, marker *updater.UpdateMarker) childResult {
	l.gen++
	gen := l.gen
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go l.pollHealth(ctx, gen)

	for {
		select {
		case sig := <-l.sigCh:
			code := l.shutdown(pid, sig)
			l.childPid = 0
			return childResult{code: code}
		case ex := <-l.exitCh:
			if ex.pid != pid {
				continue
			}
			l.childPid = 0
			// Reap anything the subject left behind if it exited without
			// shutting its own data plane down.
			l.killGroup(pid)
			if shouldRestart(ex.code) {
				slog.Info("pierced asked for a restart after swapping its binary; restarting immediately", "exit_code", ex.code)
				return childResult{restart: true}
			}
			if isUpdate && marker != nil && ex.code != 0 {
				slog.Warn("updated pierced exited before becoming healthy; rolling back", "exit_code", ex.code)
				if rbErr := l.rollback(marker, fmt.Sprintf("new pierced exited with code %d before becoming healthy", ex.code)); rbErr != nil {
					slog.Error("rollback failed", "err", rbErr)
					return childResult{code: 1}
				}
				return childResult{restart: true}
			}
			slog.Info("pierced exited; launcher exits with the same code", "exit_code", ex.code)
			return childResult{code: ex.code}
		case hr := <-l.healthCh:
			if hr.gen != gen || !isUpdate || marker == nil {
				continue
			}
			if hr.ok {
				slog.Info("updated pierced is healthy", "from", marker.OldVersion, "to", marker.NewVersion)
				l.finalizeHealthy(marker)
				isUpdate = false
				marker = nil
				continue
			}
			slog.Warn("updated pierced failed health check; rolling back", "err", hr.err)
			l.stopChild(pid)
			l.childPid = 0
			if rbErr := l.rollback(marker, fmt.Sprintf("health check failed: %v", hr.err)); rbErr != nil {
				slog.Error("rollback failed", "err", rbErr)
				return childResult{code: 1}
			}
			return childResult{restart: true}
		}
	}
}

func (l *launcher) startSubject() (int, error) {
	attr := &os.ProcAttr{
		Env:   os.Environ(),
		Files: []*os.File{os.Stdin, os.Stdout, os.Stderr},
		// Own process group so a rollback or crash cleanup can also reap the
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
	deadline := time.Now().Add(l.healthWait)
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
	if webBackup := strings.TrimSpace(marker.WebBackup); webBackup != "" {
		if err := os.RemoveAll(webBackup); err != nil {
			slog.Warn("remove web backup failed", "backup", webBackup, "err", err)
		} else {
			slog.Info("removed web backup after healthy update", "backup", webBackup)
		}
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
	if webBackup := strings.TrimSpace(marker.WebBackup); webBackup != "" {
		if err := updater.RestoreWebBackup(l.webDir, webBackup); err != nil {
			// The binary rollback is what keeps the service running; a web
			// restore failure is reported but must not abort the restart.
			slog.Warn("restore web_dir failed", "web_dir", l.webDir, "backup", webBackup, "err", err)
		} else {
			slog.Info("restored web_dir", "web_dir", l.webDir, "backup", webBackup)
		}
	}
	m := *marker
	m.State = updater.MarkerStateRolledBack
	m.Error = reason
	if err := updater.WriteMarker(l.markerPath, &m); err != nil {
		return fmt.Errorf("write rolled_back marker: %w", err)
	}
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
	if _, ok := l.waitExit(pid, l.killWait); !ok {
		slog.Warn("pierced did not exit after SIGKILL", "pid", pid)
	}
}

// shutdown forwards sig to the subject, waits shutdownGrace for it to stop,
// escalates to SIGKILL and returns the subject's exit code so the launcher can
// exit with exactly the same status.
func (l *launcher) shutdown(pid int, sig os.Signal) int {
	code := 0
	if pid > 0 {
		if s, ok := sig.(syscall.Signal); ok {
			if err := syscall.Kill(pid, s); err != nil && !errors.Is(err, syscall.ESRCH) {
				slog.Warn("forward signal failed", "pid", pid, "signal", sig.String(), "err", err)
			}
		}
		var exited bool
		code, exited = l.waitExit(pid, l.shutdownGrace)
		if !exited {
			slog.Warn("pierced did not stop in time; sending SIGKILL", "pid", pid)
			l.killGroup(pid)
			if c, ok := l.waitExit(pid, l.killWait); ok {
				code = c
			} else {
				code = 128 + int(syscall.SIGKILL)
			}
		}
		l.killGroup(pid)
	}
	slog.Info("pierce-server-init stopped", "signal", sig.String(), "exit_code", code)
	return code
}

func (l *launcher) waitExit(pid int, timeout time.Duration) (int, bool) {
	timer := time.NewTimer(timeout)
	defer timer.Stop()
	for {
		select {
		case ex := <-l.exitCh:
			if ex.pid == pid {
				return ex.code, true
			}
		case <-timer.C:
			return 0, false
		}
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
