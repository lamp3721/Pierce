package main

import (
	"context"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"

	"pierce/pierced/internal/updater"
)

// testPid is a pid that cannot exist, so the launcher's kill/wait helpers are
// no-ops during unit tests.
const testPid = 1 << 22

func newTestLauncher(t *testing.T, healthURL string) *launcher {
	t.Helper()
	dir := t.TempDir()
	binPath := filepath.Join(dir, "pierced")
	if err := os.WriteFile(binPath, []byte("subject-binary"), 0o755); err != nil {
		t.Fatalf("write subject binary: %v", err)
	}
	return &launcher{
		binPath:       binPath,
		markerPath:    updater.MarkerPath(filepath.Join(dir, "data")),
		healthURL:     healthURL,
		webDir:        filepath.Join(dir, "web"),
		keepBackups:   1,
		healthWait:    300 * time.Millisecond,
		shutdownGrace: 200 * time.Millisecond,
		killWait:      20 * time.Millisecond,
		sigCh:         make(chan os.Signal, 4),
		exitCh:        make(chan procExit, 16),
		healthCh:      make(chan healthResult, 16),
	}
}

func superviseAsync(l *launcher, isUpdate bool, marker *updater.UpdateMarker) <-chan childResult {
	ch := make(chan childResult, 1)
	go func() { ch <- l.supervise(testPid, isUpdate, marker) }()
	return ch
}

func waitResult(t *testing.T, ch <-chan childResult) childResult {
	t.Helper()
	select {
	case r := <-ch:
		return r
	case <-time.After(5 * time.Second):
		t.Fatal("supervise did not return")
		return childResult{}
	}
}

func writePendingMarker(t *testing.T, l *launcher, oldVersion, newVersion, backup string) *updater.UpdateMarker {
	t.Helper()
	m := updater.NewMarker(oldVersion, newVersion, backup)
	if err := updater.WriteMarker(l.markerPath, m); err != nil {
		t.Fatalf("write marker: %v", err)
	}
	return m
}

func waitMarkerState(t *testing.T, path, want string) *updater.UpdateMarker {
	t.Helper()
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		m, err := updater.ReadMarker(path)
		if err != nil {
			t.Fatalf("read marker: %v", err)
		}
		if m != nil && m.State == want {
			return m
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("marker never reached state %q", want)
	return nil
}

func okHealthServer(t *testing.T) *httptest.Server {
	t.Helper()
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	t.Cleanup(srv.Close)
	return srv
}

func failingHealthServer(t *testing.T) *httptest.Server {
	t.Helper()
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusInternalServerError)
	}))
	t.Cleanup(srv.Close)
	return srv
}

// TestShouldRestartOnlyOnSwapExitCode pins the launcher's only restart rule.
func TestShouldRestartOnlyOnSwapExitCode(t *testing.T) {
	if !shouldRestart(updater.ExitRestartForUpdate) {
		t.Fatalf("exit code %d must restart the subject", updater.ExitRestartForUpdate)
	}
	for _, code := range []int{0, 1, 2, 127, 137, updater.ExitRestartForUpdate + 1} {
		if shouldRestart(code) {
			t.Fatalf("exit code %d must not restart the subject", code)
		}
	}
}

// TestSuperviseRestartsImmediatelyOnSwapCode proves the 76 path restarts at
// once: no crash counting, no backoff and no health gate (the health endpoint
// is failing and no marker exists).
func TestSuperviseRestartsImmediatelyOnSwapCode(t *testing.T) {
	l := newTestLauncher(t, failingHealthServer(t).URL+"/api/health")
	// Buffer the exit first: the 76 path must not wait for the health gate.
	l.exitCh <- procExit{pid: testPid, code: updater.ExitRestartForUpdate}
	ch := superviseAsync(l, false, nil)

	res := waitResult(t, ch)
	if !res.restart {
		t.Fatalf("result = %+v, want an immediate restart", res)
	}
	if m, err := updater.ReadMarker(l.markerPath); err != nil || m != nil {
		t.Fatalf("marker = %+v err=%v, want none", m, err)
	}
}

// TestSuperviseMirrorsSubjectExitCode covers "no respawn": a normal or crashed
// subject takes the launcher down with exactly the same code.
func TestSuperviseMirrorsSubjectExitCode(t *testing.T) {
	for _, code := range []int{0, 1, 7, 137} {
		l := newTestLauncher(t, failingHealthServer(t).URL+"/api/health")
		l.exitCh <- procExit{pid: testPid, code: code}
		ch := superviseAsync(l, false, nil)

		res := waitResult(t, ch)
		if res.restart {
			t.Fatalf("code %d: result = %+v, want an exit without respawn", code, res)
		}
		if res.code != code {
			t.Fatalf("code %d: launcher exit = %d, want the same code", code, res.code)
		}
		if m, err := updater.ReadMarker(l.markerPath); err != nil || m != nil {
			t.Fatalf("code %d: marker = %+v err=%v, want none", code, m, err)
		}
	}
}

// TestSuperviseHealthGateConfirmsUpdate covers 76 -> restart with a healthy new
// subject: the marker flips to healthy and only the newest backup survives.
func TestSuperviseHealthGateConfirmsUpdate(t *testing.T) {
	l := newTestLauncher(t, okHealthServer(t).URL+"/api/health")
	backup := l.binPath + ".bak-v1.0.0"
	if err := os.WriteFile(backup, []byte("old-binary"), 0o755); err != nil {
		t.Fatalf("write backup: %v", err)
	}
	marker := writePendingMarker(t, l, "v1.0.0", "v2.0.0", backup)

	ch := superviseAsync(l, true, marker)
	m := waitMarkerState(t, l.markerPath, updater.MarkerStateHealthy)
	if m.NewVersion != "v2.0.0" || m.Backup != backup || m.Error != "" {
		t.Fatalf("healthy marker = %+v", m)
	}
	if _, err := os.Stat(backup); err != nil {
		t.Fatalf("keep_backups=1 must keep the latest backup: %v", err)
	}
	if got, _ := os.ReadFile(l.binPath); string(got) != "subject-binary" {
		t.Fatalf("confirmed binary must stay in place, got %q", got)
	}

	// The confirmed subject is now an ordinary one: a later swap still restarts.
	l.exitCh <- procExit{pid: testPid, code: updater.ExitRestartForUpdate}
	if res := waitResult(t, ch); !res.restart {
		t.Fatalf("result = %+v, want a restart", res)
	}
}

// TestSuperviseHealthGateRollsBack covers an unhealthy new subject: restore the
// backup, record rolled_back and bring the old binary back up.
func TestSuperviseHealthGateRollsBack(t *testing.T) {
	l := newTestLauncher(t, failingHealthServer(t).URL+"/api/health")
	if err := os.WriteFile(l.binPath, []byte("new-binary"), 0o755); err != nil {
		t.Fatalf("write new binary: %v", err)
	}
	backup := l.binPath + ".bak-v1.0.0"
	if err := os.WriteFile(backup, []byte("old-binary"), 0o755); err != nil {
		t.Fatalf("write backup: %v", err)
	}
	marker := writePendingMarker(t, l, "v1.0.0", "v2.0.0", backup)

	res := waitResult(t, superviseAsync(l, true, marker))
	if !res.restart {
		t.Fatalf("result = %+v, want a restart of the restored binary", res)
	}
	if got, _ := os.ReadFile(l.binPath); string(got) != "old-binary" {
		t.Fatalf("binary was not restored, got %q", got)
	}
	m := waitMarkerState(t, l.markerPath, updater.MarkerStateRolledBack)
	if !strings.Contains(m.Error, "health check failed") {
		t.Fatalf("rolled_back marker error = %q", m.Error)
	}
}

// TestRollbackRestoresWebBackup covers the launcher's health-gate rollback:
// alongside the binary, the old console tree in web_backup goes back to web_dir.
func TestRollbackRestoresWebBackup(t *testing.T) {
	l := newTestLauncher(t, "")
	if err := os.MkdirAll(l.webDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(l.webDir, "index.html"), []byte("new-web"), 0o644); err != nil {
		t.Fatal(err)
	}
	webBackup := l.webDir + ".bak-v1.0.0"
	if err := os.MkdirAll(webBackup, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(webBackup, "index.html"), []byte("old-web"), 0o644); err != nil {
		t.Fatal(err)
	}
	backup := l.binPath + ".bak-v1.0.0"
	if err := os.WriteFile(backup, []byte("old-binary"), 0o755); err != nil {
		t.Fatal(err)
	}
	marker := writePendingMarker(t, l, "v1.0.0", "v2.0.0", backup)
	marker.WebBackup = webBackup
	if err := updater.WriteMarker(l.markerPath, marker); err != nil {
		t.Fatal(err)
	}

	if err := l.rollback(marker, "test rollback"); err != nil {
		t.Fatalf("rollback: %v", err)
	}
	if got, _ := os.ReadFile(filepath.Join(l.webDir, "index.html")); string(got) != "old-web" {
		t.Fatalf("web index = %q, want old-web", got)
	}
	if _, err := os.Stat(webBackup); !os.IsNotExist(err) {
		t.Fatalf("web backup must be consumed by rollback: %v", err)
	}
	if got, _ := os.ReadFile(l.binPath); string(got) != "old-binary" {
		t.Fatalf("binary = %q, want old-binary", got)
	}
}

// TestFinalizeHealthyRemovesWebBackup covers the healthy path: the console
// backup retained for a possible rollback is cleaned up after confirmation.
func TestFinalizeHealthyRemovesWebBackup(t *testing.T) {
	l := newTestLauncher(t, "")
	webBackup := l.webDir + ".bak-v1.0.0"
	if err := os.MkdirAll(webBackup, 0o755); err != nil {
		t.Fatal(err)
	}
	marker := &updater.UpdateMarker{
		OldVersion: "v1.0.0", NewVersion: "v2.0.0", Backup: l.binPath + ".bak-v1.0.0",
		WebBackup: webBackup, State: updater.MarkerStatePending,
	}
	l.finalizeHealthy(marker)
	if _, err := os.Stat(webBackup); !os.IsNotExist(err) {
		t.Fatalf("web backup must be removed after healthy update: %v", err)
	}
}

// TestSuperviseUpdateCrashRollsBack covers a new subject that dies before it
// ever becomes healthy: same rollback, then the old binary is restarted.
func TestSuperviseUpdateCrashRollsBack(t *testing.T) {
	// An unreachable health endpoint keeps the gate pending while the exit
	// event is handled, so the test is deterministic.
	l := newTestLauncher(t, "http://127.0.0.1:1/api/health")
	if err := os.WriteFile(l.binPath, []byte("new-binary"), 0o755); err != nil {
		t.Fatalf("write new binary: %v", err)
	}
	backup := l.binPath + ".bak-v1.0.0"
	if err := os.WriteFile(backup, []byte("old-binary"), 0o755); err != nil {
		t.Fatalf("write backup: %v", err)
	}
	marker := writePendingMarker(t, l, "v1.0.0", "v2.0.0", backup)

	l.exitCh <- procExit{pid: testPid, code: 2}
	ch := superviseAsync(l, true, marker)

	res := waitResult(t, ch)
	if !res.restart || res.code != 0 {
		t.Fatalf("result = %+v, want a restart of the restored binary", res)
	}
	if got, _ := os.ReadFile(l.binPath); string(got) != "old-binary" {
		t.Fatalf("binary was not restored, got %q", got)
	}
	m := waitMarkerState(t, l.markerPath, updater.MarkerStateRolledBack)
	if !strings.Contains(m.Error, "exited with code 2") {
		t.Fatalf("rolled_back marker error = %q", m.Error)
	}
}

// TestSuperviseForwardsSignalAndMirrorsCode covers SIGTERM: forward, wait, then
// exit with the subject's code.
func TestSuperviseForwardsSignalAndMirrorsCode(t *testing.T) {
	l := newTestLauncher(t, okHealthServer(t).URL+"/api/health")
	l.shutdownGrace = 2 * time.Second
	ch := superviseAsync(l, false, nil)

	l.sigCh <- syscall.SIGTERM
	time.Sleep(50 * time.Millisecond)
	l.exitCh <- procExit{pid: testPid, code: 143}

	res := waitResult(t, ch)
	if res.restart {
		t.Fatalf("result = %+v, a signalled stop must not respawn", res)
	}
	if res.code != 143 {
		t.Fatalf("launcher exit = %d, want the subject's 143", res.code)
	}
}

func TestPollHealth(t *testing.T) {
	t.Run("healthy", func(t *testing.T) {
		l := newTestLauncher(t, okHealthServer(t).URL+"/api/health")
		l.pollHealth(context.Background(), 7)
		select {
		case hr := <-l.healthCh:
			if hr.gen != 7 || !hr.ok || hr.err != nil {
				t.Fatalf("health result = %+v", hr)
			}
		case <-time.After(3 * time.Second):
			t.Fatal("no health result")
		}
	})
	t.Run("unhealthy", func(t *testing.T) {
		l := newTestLauncher(t, failingHealthServer(t).URL+"/api/health")
		l.healthWait = 250 * time.Millisecond
		l.pollHealth(context.Background(), 8)
		select {
		case hr := <-l.healthCh:
			if hr.gen != 8 || hr.ok || hr.err == nil {
				t.Fatalf("health result = %+v, want a failure with an error", hr)
			}
		case <-time.After(3 * time.Second):
			t.Fatal("no health result")
		}
	})
}

func TestHealthURLFor(t *testing.T) {
	cases := map[string]string{
		"0.0.0.0:8080":      "http://127.0.0.1:8080/api/health",
		"127.0.0.1:18080":   "http://127.0.0.1:18080/api/health",
		"[::]:9000":         "http://127.0.0.1:9000/api/health",
		"192.168.1.10:8080": "http://192.168.1.10:8080/api/health",
	}
	for listen, want := range cases {
		got, err := healthURLFor(listen)
		if err != nil {
			t.Fatalf("healthURLFor(%q): %v", listen, err)
		}
		if got != want {
			t.Fatalf("healthURLFor(%q) = %q, want %q", listen, got, want)
		}
	}
}
