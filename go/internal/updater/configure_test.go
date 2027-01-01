package updater

import (
	"context"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

func configureTestManifest(version string) string {
	return fmt.Sprintf(`{"schema":2,"server_version":%q,"client_version":"v1.0.0",
		"url_base":"https://example.com/download","targets":[{"id":"linux-x86_64",
		"server":{"name":"pierce-server-%s-linux-x86_64.tar.gz",
		"sha256":"0000000000000000000000000000000000000000000000000000000000000000","size":1}}]}`,
		version, version)
}

// manifestCounter serves a valid manifest after an optional delay and counts
// requests.
func manifestCounter(t *testing.T, count *atomic.Int32, delay time.Duration) *httptest.Server {
	t.Helper()
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		count.Add(1)
		if delay > 0 {
			select {
			case <-time.After(delay):
			case <-r.Context().Done():
				return
			}
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = io.WriteString(w, configureTestManifest("v1.0.0"))
	}))
	t.Cleanup(srv.Close)
	return srv
}

func newConfigureTestUpdater(url string, interval, timeout time.Duration) *Updater {
	return New(Options{
		URL:            url,
		Interval:       interval,
		Timeout:        timeout,
		HealthTimeout:  time.Second,
		CurrentVersion: "v1.0.0",
		TargetID:       "linux-x86_64",
		Supervisor:     &fakeSupervisor{},
		Logger:         slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
}

func waitFor(t *testing.T, what string, timeout time.Duration, cond func() bool) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		if cond() {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for %s", what)
}

// TestConfigureSwitchesURLAndPolicy: after Configure the next check uses the
// new manifest URL and the new timeout/stall/backup values.
func TestConfigureSwitchesURLAndPolicy(t *testing.T) {
	var first, second atomic.Int32
	s1 := manifestCounter(t, &first, 0)
	s2 := manifestCounter(t, &second, 0)

	up := newConfigureTestUpdater(s1.URL+"/manifest.json", time.Hour, 2*time.Second)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	up.Start(ctx)
	defer func() { _ = up.Stop(context.Background()) }()

	waitFor(t, "first manifest check", 3*time.Second, func() bool { return first.Load() > 0 })

	up.Configure(UpdateSettings{
		URL:          s2.URL + "/manifest.json",
		Interval:     time.Hour,
		Timeout:      7 * time.Second,
		StallTimeout: 9 * time.Second,
		KeepBackups:  4,
		Insecure:     false,
	})
	waitFor(t, "check against the new URL", 3*time.Second, func() bool { return second.Load() > 0 })
	if up.ManifestURL() != s2.URL+"/manifest.json" {
		t.Fatalf("manifest URL = %q", up.ManifestURL())
	}
	if got := up.timeoutNow(); got != 7*time.Second {
		t.Fatalf("timeout = %s, want 7s", got)
	}
	if got := up.stallTimeoutNow(); got != 9*time.Second {
		t.Fatalf("stall timeout = %s, want 9s", got)
	}
	if got := up.keepBackupsNow(); got != 4 {
		t.Fatalf("keep backups = %d, want 4", got)
	}
}

// TestConfigureTimeoutAppliesToNextCheck: a check that times out with the old
// timeout succeeds after Configure raises it, without restarting the Updater.
func TestConfigureTimeoutAppliesToNextCheck(t *testing.T) {
	var count atomic.Int32
	srv := manifestCounter(t, &count, 300*time.Millisecond)

	up := newConfigureTestUpdater(srv.URL+"/manifest.json", time.Hour, 100*time.Millisecond)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	up.Start(ctx)
	defer func() { _ = up.Stop(context.Background()) }()

	waitFor(t, "timed-out first check", 3*time.Second, func() bool {
		st := up.Status()
		return st.LastCheckedAt > 0 && st.LastError != ""
	})
	up.Configure(UpdateSettings{
		URL:          srv.URL + "/manifest.json",
		Interval:     time.Hour,
		Timeout:      2 * time.Second,
		StallTimeout: 500 * time.Millisecond,
		KeepBackups:  1,
	})
	if !up.TriggerCheck() {
		t.Fatal("TriggerCheck rejected after Configure")
	}
	waitFor(t, "successful check with the new timeout", 4*time.Second, func() bool {
		st := up.Status()
		return st.LastError == "" && st.State == StateIdle
	})
}

// TestConfigureIntervalTakesEffectImmediately: changing the interval re-arms
// the timer instead of waiting for the old (2s) period.
func TestConfigureIntervalTakesEffectImmediately(t *testing.T) {
	var count atomic.Int32
	srv := manifestCounter(t, &count, 0)

	up := newConfigureTestUpdater(srv.URL+"/manifest.json", 2*time.Second, time.Second)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	up.Start(ctx)
	defer func() { _ = up.Stop(context.Background()) }()

	waitFor(t, "initial check", 3*time.Second, func() bool { return count.Load() >= 1 })
	configuredAt := time.Now()
	up.Configure(UpdateSettings{
		URL:          srv.URL + "/manifest.json",
		Interval:     200 * time.Millisecond,
		Timeout:      time.Second,
		StallTimeout: time.Second,
		KeepBackups:  1,
	})
	waitFor(t, "check after the shortened interval", 1500*time.Millisecond, func() bool { return count.Load() >= 2 })
	if elapsed := time.Since(configuredAt); elapsed >= 1200*time.Millisecond {
		t.Fatalf("next check took %s after Configure; old 2s ticker was not reset", elapsed)
	}
}

// TestConfigureStartsAndStopsLoopWithSources: disabling -> enabling auto-starts
// the loop, enabling -> disabling stops it.
func TestConfigureStartsAndStopsLoopWithSources(t *testing.T) {
	var count atomic.Int32
	srv := manifestCounter(t, &count, 0)

	up := newConfigureTestUpdater("", time.Hour, time.Second)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	up.Start(ctx)
	defer func() { _ = up.Stop(context.Background()) }()

	if up.Enabled() {
		t.Fatal("updater must start disabled without url/dir")
	}

	up.Configure(UpdateSettings{
		URL:          srv.URL + "/manifest.json",
		Interval:     200 * time.Millisecond,
		Timeout:      time.Second,
		StallTimeout: time.Second,
		KeepBackups:  1,
	})
	waitFor(t, "loop auto-start after enabling", 3*time.Second, func() bool { return count.Load() > 0 })
	if !up.Enabled() {
		t.Fatal("updater must be enabled after Configure supplies a URL")
	}

	up.Configure(UpdateSettings{
		URL:          "",
		Interval:     time.Hour,
		Timeout:      time.Second,
		StallTimeout: time.Second,
		KeepBackups:  1,
	})
	if up.Enabled() {
		t.Fatal("updater must be disabled after clearing every source")
	}
	up.runMu.Lock()
	running := up.cancel != nil
	up.runMu.Unlock()
	if running {
		t.Fatal("loop must stop when every update source is cleared")
	}
	stable := count.Load()
	time.Sleep(400 * time.Millisecond)
	if got := count.Load(); got != stable {
		t.Fatalf("manifest requests kept coming after disable: %d -> %d", stable, got)
	}
}

// TestConfigureNormalizesZeroValues guards against a broken Configure call
// producing a zero interval/ticker panic.
func TestConfigureNormalizesZeroValues(t *testing.T) {
	up := newConfigureTestUpdater("", time.Hour, time.Second)
	up.Configure(UpdateSettings{URL: "", Interval: 0, Timeout: 0, StallTimeout: 0, KeepBackups: -1})
	if got := up.intervalNow(); got != time.Hour {
		t.Fatalf("interval = %s, want 1h fallback", got)
	}
	if got := up.timeoutNow(); got != 5*time.Minute {
		t.Fatalf("timeout = %s, want 5m fallback", got)
	}
	if got := up.stallTimeoutNow(); got != 60*time.Second {
		t.Fatalf("stall = %s, want 60s fallback", got)
	}
	if got := up.keepBackupsNow(); got != 0 {
		t.Fatalf("keep backups = %d, want 0", got)
	}
	// No URL means no pending check URL noise.
	if strings.TrimSpace(up.ManifestURL()) != "" {
		t.Fatalf("manifest URL = %q", up.ManifestURL())
	}
}
