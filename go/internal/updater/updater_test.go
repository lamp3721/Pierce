package updater

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

type fakeSupervisor struct {
	mu        sync.Mutex
	calls     int
	onRestart func(call int) error
}

func (f *fakeSupervisor) Restart(ctx context.Context, timeout time.Duration) error {
	f.mu.Lock()
	f.calls++
	call := f.calls
	fn := f.onRestart
	f.mu.Unlock()
	if fn != nil {
		return fn(call)
	}
	return nil
}

func (f *fakeSupervisor) Calls() int {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.calls
}

func (f *fakeSupervisor) Stop(ctx context.Context) error {
	return nil
}

type releaseServer struct {
	srv       *httptest.Server
	version   string
	assetName string
	asset     []byte
	mu        sync.Mutex
	manifest  []byte
}

func newReleaseServer(t *testing.T, version, assetName string, asset []byte) *releaseServer {
	t.Helper()
	rs := &releaseServer{version: version, assetName: assetName, asset: asset}
	mux := http.NewServeMux()
	mux.HandleFunc("/manifest.json", func(w http.ResponseWriter, r *http.Request) {
		rs.mu.Lock()
		data := rs.manifest
		rs.mu.Unlock()
		_, _ = w.Write(data)
	})
	mux.HandleFunc("/download/", func(w http.ResponseWriter, r *http.Request) {
		if !strings.HasSuffix(r.URL.Path, "/"+rs.assetName) {
			http.NotFound(w, r)
			return
		}
		_, _ = w.Write(rs.asset)
	})
	rs.srv = httptest.NewTLSServer(mux)
	t.Cleanup(rs.srv.Close)
	return rs
}

func (rs *releaseServer) setManifestJSON(m Manifest) []byte {
	rs.mu.Lock()
	data, _ := json.Marshal(m)
	rs.manifest = data
	rs.mu.Unlock()
	return data
}

func (rs *releaseServer) manifestURL() string { return rs.srv.URL + "/manifest.json" }
func (rs *releaseServer) urlBase() string {
	return rs.srv.URL + "/download/" + rs.version
}

func makeServerPackage(t *testing.T, content []byte, version, target string) ([]byte, string, int64) {
	t.Helper()
	var buf bytes.Buffer
	gz := gzip.NewWriter(&buf)
	tw := tar.NewWriter(gz)
	name := "pierce-server-" + version + "-" + target + "/pierce-server"
	if err := tw.WriteHeader(&tar.Header{Name: name, Mode: 0o755, Size: int64(len(content))}); err != nil {
		t.Fatalf("tar header: %v", err)
	}
	if _, err := tw.Write(content); err != nil {
		t.Fatalf("tar write: %v", err)
	}
	if err := tw.Close(); err != nil {
		t.Fatalf("tar close: %v", err)
	}
	if err := gz.Close(); err != nil {
		t.Fatalf("gzip close: %v", err)
	}
	data := buf.Bytes()
	sum := sha256.Sum256(data)
	return data, hex.EncodeToString(sum[:]), int64(len(data))
}

func testUpdater(t *testing.T, binPath, manifestURL string, sup Supervisor) *Updater {
	t.Helper()
	return New(Options{
		URL:            manifestURL,
		Interval:       time.Hour,
		Timeout:        5 * time.Second,
		KeepBackups:    1,
		Insecure:       true,
		CurrentVersion: "v1.0.0",
		TargetID:       "linux-x86_64",
		BinaryPath:     binPath,
		HealthTimeout:  time.Second,
		Supervisor:     sup,
		Logger:         slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
}

func TestCompareVersionsAndManifest(t *testing.T) {
	cases := []struct {
		a, b string
		want int
	}{
		{"v1.0.0", "v1.0.0", 0},
		{"1.0.0", "v1.0.0", 0},
		{"v1.2.0", "v1.10.0", -1},
		{"v2.0.0", "v1.9.9", 1},
		{"v1.0.0-rc1", "v1.0.0", -1},
	}
	for _, c := range cases {
		if got := CompareVersions(c.a, c.b); got != c.want {
			t.Fatalf("CompareVersions(%q,%q)=%d want %d", c.a, c.b, got, c.want)
		}
	}
	if targetIDFor("linux", "amd64") != "linux-x86_64" {
		t.Fatalf("unexpected target id")
	}
	raw := `{"schema":1,"version":"v9.9.9","published_at":"2027-01-01T00:00:00Z","min_supported":"v0.1.0","notes":"n","url_base":"https://example.com/download/v9.9.9","targets":[{"id":"linux-x86_64","server":{"name":"s.tar.gz","sha256":"abc","size":1}}]}`
	m, err := ParseManifest([]byte(raw))
	if err != nil {
		t.Fatalf("ParseManifest: %v", err)
	}
	target, ok := FindTarget(m, "linux-x86_64")
	if !ok || target.Server == nil || target.Server.Name != "s.tar.gz" {
		t.Fatalf("FindTarget: %+v ok=%v", target, ok)
	}
	if _, ok := FindTarget(m, "linux-aarch64"); ok {
		t.Fatalf("unexpected target match")
	}
	if _, err := ParseManifest([]byte(`{"schema":2}`)); err == nil {
		t.Fatalf("expected schema error")
	}
}

func TestUpdateSuccess(t *testing.T) {
	oldContent := []byte("old-server-binary")
	newContent := []byte("new-server-binary-v2")
	pkg, sha, size := makeServerPackage(t, newContent, "v9.9.9", "linux-x86_64")
	rs := newReleaseServer(t, "v9.9.9", "pierce-server-v9.9.9-linux-x86_64.tar.gz", pkg)
	rs.setManifestJSON(Manifest{
		Schema: 1, Version: "v9.9.9", PublishedAt: "2027-01-01T00:00:00Z",
		MinSupported: "v0.1.0", Notes: "test release", URLBase: rs.urlBase(),
		Targets: []Target{{
			ID: "linux-x86_64",
			Server: &Asset{
				Name:   "pierce-server-v9.9.9-linux-x86_64.tar.gz",
				SHA256: sha, Size: size,
			},
		}},
	})

	dir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	if err := os.WriteFile(binPath, oldContent, 0o755); err != nil {
		t.Fatalf("write old binary: %v", err)
	}
	sup := &fakeSupervisor{}
	up := testUpdater(t, binPath, rs.manifestURL(), sup)
	up.CheckOnce(context.Background())

	st := up.Status()
	if st.State != StateUpdated || st.CurrentVersion != "v9.9.9" || st.LatestVersion != "v9.9.9" ||
		st.LastError != "" || st.LastUpdatedAt == 0 || st.LastCheckedAt == 0 {
		t.Fatalf("unexpected status: %+v", st)
	}
	if sup.Calls() != 1 {
		t.Fatalf("restart calls = %d, want 1", sup.Calls())
	}
	got, err := os.ReadFile(binPath)
	if err != nil || !bytes.Equal(got, newContent) {
		t.Fatalf("binary not replaced: %q err=%v", got, err)
	}
	bak, err := os.ReadFile(binPath + ".bak")
	if err != nil || !bytes.Equal(bak, oldContent) {
		t.Fatalf("backup not old binary: %q err=%v", bak, err)
	}
}

func TestUpdateHashMismatchDoesNotReplace(t *testing.T) {
	oldContent := []byte("old-server-binary")
	newContent := []byte("new-server-binary-v2")
	pkg, _, size := makeServerPackage(t, newContent, "v9.9.9", "linux-x86_64")
	rs := newReleaseServer(t, "v9.9.9", "pierce-server-v9.9.9-linux-x86_64.tar.gz", pkg)
	rs.setManifestJSON(Manifest{
		Schema: 1, Version: "v9.9.9", PublishedAt: "2027-01-01T00:00:00Z",
		MinSupported: "v0.1.0", URLBase: rs.urlBase(),
		Targets: []Target{{
			ID: "linux-x86_64",
			Server: &Asset{
				Name:   "pierce-server-v9.9.9-linux-x86_64.tar.gz",
				SHA256: strings.Repeat("0", 64), Size: size,
			},
		}},
	})
	dir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	if err := os.WriteFile(binPath, oldContent, 0o755); err != nil {
		t.Fatalf("write old binary: %v", err)
	}
	sup := &fakeSupervisor{}
	up := testUpdater(t, binPath, rs.manifestURL(), sup)
	up.CheckOnce(context.Background())

	st := up.Status()
	if st.State != StateFailed || !strings.Contains(st.LastError, "sha256 mismatch") {
		t.Fatalf("unexpected status: %+v", st)
	}
	if sup.Calls() != 0 {
		t.Fatalf("restart must not be called on hash mismatch")
	}
	got, _ := os.ReadFile(binPath)
	if !bytes.Equal(got, oldContent) {
		t.Fatalf("old binary changed on hash mismatch: %q", got)
	}
}

func TestUpdateHealthFailureRollsBack(t *testing.T) {
	oldContent := []byte("old-server-binary")
	newContent := []byte("new-server-binary-v2")
	pkg, sha, size := makeServerPackage(t, newContent, "v9.9.9", "linux-x86_64")
	rs := newReleaseServer(t, "v9.9.9", "pierce-server-v9.9.9-linux-x86_64.tar.gz", pkg)
	rs.setManifestJSON(Manifest{
		Schema: 1, Version: "v9.9.9", PublishedAt: "2027-01-01T00:00:00Z",
		MinSupported: "v0.1.0", URLBase: rs.urlBase(),
		Targets: []Target{{
			ID: "linux-x86_64",
			Server: &Asset{
				Name:   "pierce-server-v9.9.9-linux-x86_64.tar.gz",
				SHA256: sha, Size: size,
			},
		}},
	})
	dir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	if err := os.WriteFile(binPath, oldContent, 0o755); err != nil {
		t.Fatalf("write old binary: %v", err)
	}
	sup := &fakeSupervisor{
		onRestart: func(call int) error {
			if call == 1 {
				return errors.New("simulated health check failure")
			}
			return nil
		},
	}
	up := testUpdater(t, binPath, rs.manifestURL(), sup)
	up.CheckOnce(context.Background())

	st := up.Status()
	if st.State != StateRolledBack || st.CurrentVersion != "v1.0.0" || st.LatestVersion != "v9.9.9" ||
		!strings.Contains(st.LastError, "health check failed") {
		t.Fatalf("unexpected status: %+v", st)
	}
	if sup.Calls() != 2 {
		t.Fatalf("restart calls = %d, want 2 (new + rolled back)", sup.Calls())
	}
	got, _ := os.ReadFile(binPath)
	if !bytes.Equal(got, oldContent) {
		t.Fatalf("binary was not rolled back: %q", got)
	}
	bak, _ := os.ReadFile(binPath + ".bak")
	if !bytes.Equal(bak, oldContent) {
		t.Fatalf("backup not preserved on rollback: %q", bak)
	}
}

func TestUpdateVersionComparisonNoAction(t *testing.T) {
	oldContent := []byte("old-server-binary")
	pkg, sha, size := makeServerPackage(t, []byte("new"), "v1.0.0", "linux-x86_64")
	rs := newReleaseServer(t, "v1.0.0", "pierce-server-v1.0.0-linux-x86_64.tar.gz", pkg)
	dir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	if err := os.WriteFile(binPath, oldContent, 0o755); err != nil {
		t.Fatalf("write old binary: %v", err)
	}
	sup := &fakeSupervisor{}
	up := testUpdater(t, binPath, rs.manifestURL(), sup)

	// Same version -> idle.
	rs.setManifestJSON(Manifest{
		Schema: 1, Version: "v1.0.0", URLBase: rs.urlBase(),
		Targets: []Target{{ID: "linux-x86_64", Server: &Asset{Name: "pierce-server-v1.0.0-linux-x86_64.tar.gz", SHA256: sha, Size: size}}},
	})
	up.CheckOnce(context.Background())
	if st := up.Status(); st.State != StateIdle || sup.Calls() != 0 {
		t.Fatalf("same version status=%+v calls=%d", st, sup.Calls())
	}

	// Version behind current -> idle with note + warning, no action.
	rs.setManifestJSON(Manifest{
		Schema: 1, Version: "v0.9.0", URLBase: rs.urlBase(),
		Targets: []Target{{ID: "linux-x86_64", Server: &Asset{Name: "pierce-server-v1.0.0-linux-x86_64.tar.gz", SHA256: sha, Size: size}}},
	})
	up.CheckOnce(context.Background())
	st := up.Status()
	if st.State != StateIdle || !strings.Contains(st.Note, "behind") || sup.Calls() != 0 {
		t.Fatalf("behind version status=%+v calls=%d", st, sup.Calls())
	}

	// Target missing -> failed, no restart.
	rs.setManifestJSON(Manifest{
		Schema: 1, Version: "v9.9.9", URLBase: rs.urlBase(),
		Targets: []Target{{ID: "linux-aarch64", Server: &Asset{Name: "x.tar.gz", SHA256: sha, Size: size}}},
	})
	up.CheckOnce(context.Background())
	st = up.Status()
	if st.State != StateFailed || !strings.Contains(st.LastError, "not found") || sup.Calls() != 0 {
		t.Fatalf("missing target status=%+v calls=%d", st, sup.Calls())
	}
}

func TestUpdateFetchFailureKeepsState(t *testing.T) {
	dir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	if err := os.WriteFile(binPath, []byte("old"), 0o755); err != nil {
		t.Fatalf("write binary: %v", err)
	}
	sup := &fakeSupervisor{}
	up := testUpdater(t, binPath, "https://127.0.0.1:1/manifest.json", sup)
	up.CheckOnce(context.Background())
	st := up.Status()
	if st.State != StateIdle || st.LastError == "" || st.LastCheckedAt == 0 || sup.Calls() != 0 {
		t.Fatalf("fetch failure status=%+v calls=%d", st, sup.Calls())
	}
}

func TestTriggerCheckCoalescesAndRejectsBusy(t *testing.T) {
	up := New(Options{URL: "https://example.com/manifest.json", CurrentVersion: "v1.0.0", BinaryPath: "/nonexistent"})
	if !up.TriggerCheck() {
		t.Fatalf("idle TriggerCheck() = false, want true")
	}
	if len(up.trigger) != 1 {
		t.Fatalf("trigger channel len = %d, want 1", len(up.trigger))
	}
	if up.TriggerCheck() {
		t.Fatalf("second TriggerCheck() while queued = true, want false (coalesced)")
	}
	<-up.trigger

	up.updateStatus(func(s *Status) { s.State = StateChecking })
	if up.TriggerCheck() {
		t.Fatalf("TriggerCheck() while checking = true, want false")
	}
	up.updateStatus(func(s *Status) { s.State = StateUpdating })
	if up.TriggerCheck() {
		t.Fatalf("TriggerCheck() while updating = true, want false")
	}
	up.updateStatus(func(s *Status) { s.State = StateIdle })
	if !up.TriggerCheck() {
		t.Fatalf("TriggerCheck() after returning to idle = false, want true")
	}
}

func TestTriggerCheckRunsCheckInLoop(t *testing.T) {
	var mu sync.Mutex
	requests := 0
	manifest := []byte(`{"schema":1,"version":"v1.0.0","url_base":"https://example.com/download/v1.0.0","targets":[{"id":"linux-x86_64"}]}`)
	srv := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		requests++
		mu.Unlock()
		_, _ = w.Write(manifest)
	}))
	defer srv.Close()

	dir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	if err := os.WriteFile(binPath, []byte("old"), 0o755); err != nil {
		t.Fatalf("write binary: %v", err)
	}
	up := New(Options{
		URL:            srv.URL + "/manifest.json",
		Interval:       time.Hour,
		Timeout:        2 * time.Second,
		Insecure:       true,
		CurrentVersion: "v1.0.0",
		TargetID:       "linux-x86_64",
		BinaryPath:     binPath,
		HealthTimeout:  time.Second,
		Supervisor:     &fakeSupervisor{},
		Logger:         slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	up.Start(ctx)
	defer func() {
		stopCtx, stopCancel := context.WithTimeout(context.Background(), 2*time.Second)
		defer stopCancel()
		_ = up.Stop(stopCtx)
	}()

	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		mu.Lock()
		n := requests
		mu.Unlock()
		st := up.Status()
		if n >= 1 && st.State == StateIdle && st.LastCheckedAt > 0 {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	mu.Lock()
	n1 := requests
	mu.Unlock()
	if n1 < 1 {
		t.Fatalf("initial check did not fetch manifest")
	}
	t1 := up.Status().LastCheckedAt
	// Ensure a later check lands in a strictly greater unix second.
	for time.Now().Unix() <= t1 {
		time.Sleep(20 * time.Millisecond)
	}
	if !up.TriggerCheck() {
		t.Fatalf("TriggerCheck() = false, want true")
	}
	deadline = time.Now().Add(2 * time.Second)
	ok := false
	for time.Now().Before(deadline) {
		mu.Lock()
		n := requests
		mu.Unlock()
		st := up.Status()
		if n > n1 && st.State == StateIdle && st.LastCheckedAt > t1 {
			ok = true
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	if !ok {
		t.Fatalf("run loop did not execute triggered check: requests=%d state=%+v", requests, up.Status())
	}
}

func TestUpdateDisabled(t *testing.T) {
	up := New(Options{URL: "", CurrentVersion: "v1.0.0", BinaryPath: "/nonexistent"})
	if st := up.Status(); st.State != StateIdle || st.CurrentVersion != "v1.0.0" || !strings.Contains(st.Note, "disabled") {
		t.Fatalf("disabled status=%+v", st)
	}
	up.CheckOnce(context.Background())
	if st := up.Status(); st.State != StateIdle || !strings.Contains(st.Note, "disabled") {
		t.Fatalf("disabled check status=%+v", st)
	}
}

func TestClientAssetResolvesClientPackage(t *testing.T) {
	assetName := "pierce-client-v1.5.0-x86_64-unknown-linux-gnu.tar.gz"
	rs := newReleaseServer(t, "v1.5.0", assetName, []byte("client-pkg"))
	sha := strings.Repeat("a", 64)
	rs.setManifestJSON(Manifest{
		Schema: 1, Version: "v1.5.0", PublishedAt: "2027-01-01T00:00:00Z",
		URLBase: rs.urlBase(),
		Targets: []Target{{
			ID: "linux-x86_64",
			Client: &Asset{
				Name:   assetName,
				SHA256: sha,
				Size:   3208702,
			},
		}},
	})
	up := testUpdater(t, filepath.Join(t.TempDir(), "pierce-server"), rs.manifestURL(), &fakeSupervisor{})
	version, target, asset, err := up.ClientAsset(context.Background(), "")
	if err != nil {
		t.Fatalf("ClientAsset: %v", err)
	}
	if version != "v1.5.0" {
		t.Fatalf("version = %q, want v1.5.0", version)
	}
	if target == nil || target.ID != "linux-x86_64" {
		t.Fatalf("target = %+v", target)
	}
	if asset == nil || asset.Name != assetName || asset.SHA256 != sha || asset.Size != 3208702 {
		t.Fatalf("asset = %+v", asset)
	}
	wantURL := rs.urlBase() + "/" + assetName
	if asset.URL != wantURL {
		t.Fatalf("asset URL = %q, want %q", asset.URL, wantURL)
	}
	if up.TimeoutSec() != 5 {
		t.Fatalf("TimeoutSec = %d, want 5", up.TimeoutSec())
	}
	// The server self-update status must be untouched by ClientAsset.
	if st := up.Status(); st.State != StateIdle || st.LastCheckedAt != 0 || st.LastError != "" {
		t.Fatalf("ClientAsset touched server update status: %+v", st)
	}
}

func TestClientAssetDisabled(t *testing.T) {
	up := New(Options{URL: "", CurrentVersion: "v1.0.0", BinaryPath: "/nonexistent"})
	_, _, _, err := up.ClientAsset(context.Background(), "")
	if !errors.Is(err, ErrUpdateDisabled) {
		t.Fatalf("ClientAsset disabled err = %v, want ErrUpdateDisabled", err)
	}
	if up.TimeoutSec() != 300 {
		t.Fatalf("default TimeoutSec = %d, want 300", up.TimeoutSec())
	}
}

func TestClientAssetManifestErrors(t *testing.T) {
	rs := newReleaseServer(t, "v1.5.0", "x.tar.gz", []byte("x"))
	rs.setManifestJSON(Manifest{
		Schema: 1, Version: "v1.5.0", URLBase: rs.urlBase(),
		Targets: []Target{{ID: "linux-aarch64", Client: &Asset{Name: "x.tar.gz", SHA256: strings.Repeat("b", 64)}}},
	})
	up := testUpdater(t, filepath.Join(t.TempDir(), "pierce-server"), rs.manifestURL(), &fakeSupervisor{})
	if _, _, _, err := up.ClientAsset(context.Background(), ""); err == nil || !strings.Contains(err.Error(), "not found") {
		t.Fatalf("missing target err = %v, want not found", err)
	}

	// Target exists but has no client asset.
	rs.setManifestJSON(Manifest{
		Schema: 1, Version: "v1.5.0", URLBase: rs.urlBase(),
		Targets: []Target{{ID: "linux-x86_64", Server: &Asset{Name: "s.tar.gz", SHA256: strings.Repeat("b", 64)}}},
	})
	if _, _, _, err := up.ClientAsset(context.Background(), ""); err == nil || !strings.Contains(err.Error(), "no client asset") {
		t.Fatalf("missing client asset err = %v, want no client asset", err)
	}

	// Missing sha256.
	rs.setManifestJSON(Manifest{
		Schema: 1, Version: "v1.5.0", URLBase: rs.urlBase(),
		Targets: []Target{{ID: "linux-x86_64", Client: &Asset{Name: "c.tar.gz"}}},
	})
	if _, _, _, err := up.ClientAsset(context.Background(), ""); err == nil || !strings.Contains(err.Error(), "sha256") {
		t.Fatalf("missing sha256 err = %v, want sha256", err)
	}

	// Manifest fetch failure.
	bad := testUpdater(t, filepath.Join(t.TempDir(), "pierce-server"), "https://127.0.0.1:1/manifest.json", &fakeSupervisor{})
	if _, _, _, err := bad.ClientAsset(context.Background(), ""); err == nil {
		t.Fatalf("ClientAsset should fail when manifest is unreachable")
	}
}
