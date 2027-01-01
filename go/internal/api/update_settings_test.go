package api_test

import (
	"context"
	"net/http"
	"strings"
	"testing"
	"time"

	"pierce/pierced/internal/updater"
)

// updatePolicySupervisor satisfies updater.Supervisor for tests that only
// exercise console settings.
type updatePolicySupervisor struct{}

func (updatePolicySupervisor) Restart(context.Context, time.Duration) error { return nil }
func (updatePolicySupervisor) Stop(context.Context) error                   { return nil }

func TestSettingsUpdatePolicyConfiguresUpdaterLive(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	up := updater.New(updater.Options{
		URL:            "",
		Interval:       time.Hour,
		Timeout:        5 * time.Second,
		HealthTimeout:  time.Second,
		CurrentVersion: "v1.0.0",
		TargetID:       "linux-x86_64",
		Supervisor:     updatePolicySupervisor{},
	})
	e.apiSrv.SetUpdater(up)

	// Disabled updater: manual check is a 409.
	resp, body := e.do(http.MethodPost, "/api/version/check", nil, token)
	if resp.StatusCode != http.StatusConflict || !strings.Contains(string(body), "update_disabled") {
		t.Fatalf("disabled check: status %d body %s", resp.StatusCode, body)
	}

	// Enable + fully configure from the console; values are stored and pushed
	// into the updater immediately (no restart).
	resp, body = e.do(http.MethodPut, "/api/settings", map[string]any{
		"update_url":               "https://example.com/manifest.json",
		"update_dir":               "",
		"update_interval_sec":      120,
		"update_timeout_sec":       90,
		"update_stall_timeout_sec": 30,
		"update_keep_backups":      3,
		"update_check_insecure":    true,
	}, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("PUT update policy: status %d body %s", resp.StatusCode, body)
	}
	if up.ManifestURL() != "https://example.com/manifest.json" {
		t.Fatalf("updater URL = %q", up.ManifestURL())
	}
	if got := up.TimeoutSec(); got != 90 {
		t.Fatalf("updater timeout = %ds, want 90", got)
	}
	if !up.Enabled() {
		t.Fatal("updater must be enabled after PUT provides update_url")
	}
	resp, body = e.do(http.MethodPost, "/api/version/check", nil, token)
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("enabled check: status %d body %s", resp.StatusCode, body)
	}

	// Clearing every source disables it again and the check endpoint returns 409.
	resp, body = e.do(http.MethodPut, "/api/settings", map[string]any{
		"update_url": "",
		"update_dir": "",
	}, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("PUT disable update: status %d body %s", resp.StatusCode, body)
	}
	if up.Enabled() {
		t.Fatal("updater must be disabled after clearing update_url and update_dir")
	}
	resp, body = e.do(http.MethodPost, "/api/version/check", nil, token)
	if resp.StatusCode != http.StatusConflict || !strings.Contains(string(body), "update_disabled") {
		t.Fatalf("disabled check after clearing: status %d body %s", resp.StatusCode, body)
	}
}

func TestSettingsUpdatePolicyRangeErrorsNameTheField(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	cases := []struct {
		patch map[string]any
		field string
		rng   string
	}{
		{map[string]any{"update_interval_sec": 30}, "update_interval_sec", "60"},
		{map[string]any{"update_timeout_sec": 3601}, "update_timeout_sec", "3600"},
		{map[string]any{"update_stall_timeout_sec": 0}, "update_stall_timeout_sec", "1"},
		{map[string]any{"update_keep_backups": 11}, "update_keep_backups", "10"},
	}
	for _, c := range cases {
		resp, body := e.do(http.MethodPut, "/api/settings", c.patch, token)
		if resp.StatusCode != http.StatusBadRequest {
			t.Fatalf("PUT %v: status %d body %s", c.patch, resp.StatusCode, body)
		}
		text := string(body)
		if !strings.Contains(text, c.field) || !strings.Contains(text, c.rng) {
			t.Fatalf("PUT %v error must name %q and range %q: %s", c.patch, c.field, c.rng, text)
		}
	}
}
