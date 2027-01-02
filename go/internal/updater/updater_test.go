package updater

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"log/slog"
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

func (f *fakeSupervisor) Stop(ctx context.Context) error { return nil }

func makeServerPackage(t *testing.T, content []byte, version, target string) ([]byte, string, int64) {
	t.Helper()
	var buf bytes.Buffer
	gz := gzip.NewWriter(&buf)
	tw := tar.NewWriter(gz)
	dir := "pierce-server-" + version + "-" + target
	manifest := fmt.Sprintf(`{"package":"pierce","kind":"server","version":%q,"target":%q,"files":["pierce-server"]}`, version, target)
	entries := []struct {
		name    string
		content []byte
	}{
		{dir + "/pierce-server", content},
		{dir + "/manifest.json", []byte(manifest)},
	}
	for _, e := range entries {
		if err := tw.WriteHeader(&tar.Header{Name: e.name, Mode: 0o755, Size: int64(len(e.content))}); err != nil {
			t.Fatalf("tar header: %v", err)
		}
		if _, err := tw.Write(e.content); err != nil {
			t.Fatalf("tar write: %v", err)
		}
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

func writeLocalServerPackage(t *testing.T, dir, version, target string, content []byte) string {
	t.Helper()
	pkg, _, _ := makeServerPackage(t, content, version, target)
	name := fmt.Sprintf("pierce-server-%s-%s.tar.gz", version, target)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatalf("mkdir update dir: %v", err)
	}
	if err := os.WriteFile(filepath.Join(dir, name), pkg, 0o644); err != nil {
		t.Fatalf("write local package: %v", err)
	}
	return name
}

func testUpdater(t *testing.T, binPath, updateDir string, sup Supervisor) *Updater {
	t.Helper()
	return New(Options{
		KeepBackups:    1,
		CurrentVersion: "v1.0.0",
		TargetID:       "linux-x86_64",
		BinaryPath:     binPath,
		UpdateDir:      updateDir,
		HealthTimeout:  time.Second,
		Supervisor:     sup,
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

func TestCompareVersions(t *testing.T) {
	cases := []struct {
		a, b string
		want int
	}{
		{"v1.0.0", "v1.0.0", 0},
		{"1.0.0", "v1.0.1", -1},
		{"v2.0.0", "v1.9.9", 1},
		{"v1.0.0-rc1", "v1.0.0", -1},
		{"v1.0.0", "v1.0.0-rc1", 1},
	}
	for _, c := range cases {
		if got := CompareVersions(c.a, c.b); got != c.want {
			t.Fatalf("CompareVersions(%q,%q)=%d want %d", c.a, c.b, got, c.want)
		}
	}
}

func TestInstallLocalUpdatesServer(t *testing.T) {
	dir := t.TempDir()
	updateDir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	if err := os.WriteFile(binPath, []byte("old-server"), 0o755); err != nil {
		t.Fatal(err)
	}
	writeLocalServerPackage(t, updateDir, "v2.0.0", "linux-x86_64", []byte("new-server"))

	sup := &fakeSupervisor{}
	up := testUpdater(t, binPath, updateDir, sup)
	if !up.InstallLocal(context.Background()) {
		t.Fatal("InstallLocal returned false, want an installation to start")
	}
	waitFor(t, "updated status", 2*time.Second, func() bool {
		return up.Status().State == StateUpdated
	})
	if got, _ := os.ReadFile(binPath); string(got) != "new-server" {
		t.Fatalf("binary = %q, want new-server", got)
	}
	if got, _ := os.ReadFile(binPath + ".bak"); string(got) != "old-server" {
		t.Fatalf("backup = %q, want old-server", got)
	}
	if sup.Calls() == 0 {
		t.Fatal("supervisor restart was not called")
	}
}

func TestInstallLocalSameOrOlderDoesNothing(t *testing.T) {
	dir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	_ = os.WriteFile(binPath, []byte("old-server"), 0o755)

	for _, version := range []string{"v1.0.0", "v0.9.0"} {
		updateDir := t.TempDir()
		writeLocalServerPackage(t, updateDir, version, "linux-x86_64", []byte("other-server"))
		sup := &fakeSupervisor{}
		up := testUpdater(t, binPath, updateDir, sup)
		if up.InstallLocal(context.Background()) {
			t.Fatalf("%s: InstallLocal returned true, want no install", version)
		}
		if st := up.Status(); st.State != StateIdle {
			t.Fatalf("%s: state = %q, want idle", version, st.State)
		}
		if sup.Calls() != 0 {
			t.Fatalf("%s: supervisor restarts = %d, want 0", version, sup.Calls())
		}
		if got, _ := os.ReadFile(binPath); string(got) != "old-server" {
			t.Fatalf("%s: binary changed: %q", version, got)
		}
	}
}

func TestInstallLocalNoPackage(t *testing.T) {
	up := testUpdater(t, filepath.Join(t.TempDir(), "pierce-server"), t.TempDir(), &fakeSupervisor{})
	if up.InstallLocal(context.Background()) {
		t.Fatal("InstallLocal returned true with no package")
	}
	if st := up.Status(); st.State != StateIdle || st.LatestVersion != "" {
		t.Fatalf("status = %+v, want idle without latest_version", st)
	}
}

func TestInstallLocalHashMismatchDoesNotReplace(t *testing.T) {
	dir := t.TempDir()
	updateDir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	_ = os.WriteFile(binPath, []byte("old-server"), 0o755)
	name := writeLocalServerPackage(t, updateDir, "v2.0.0", "linux-x86_64", []byte("new-server"))
	info, _ := os.Stat(filepath.Join(updateDir, name))
	up := testUpdater(t, binPath, updateDir, &fakeSupervisor{})
	_, _, _, err := up.installAttempt(context.Background(), "v2.0.0", &Asset{
		Name: name, SHA256: strings.Repeat("0", 64), Size: info.Size(),
	}, updateDir)
	if err == nil {
		t.Fatal("installAttempt must reject a sha256 mismatch")
	}
	if got, _ := os.ReadFile(binPath); string(got) != "old-server" {
		t.Fatalf("binary changed on hash mismatch: %q", got)
	}
}

func TestInstallLocalHealthFailureRollsBack(t *testing.T) {
	dir := t.TempDir()
	updateDir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	_ = os.WriteFile(binPath, []byte("old-server"), 0o755)
	writeLocalServerPackage(t, updateDir, "v2.0.0", "linux-x86_64", []byte("new-server"))

	sup := &fakeSupervisor{onRestart: func(call int) error {
		if call == 1 {
			return errors.New("health check failed")
		}
		return nil
	}}
	up := testUpdater(t, binPath, updateDir, sup)
	if !up.InstallLocal(context.Background()) {
		t.Fatal("InstallLocal returned false")
	}
	waitFor(t, "rolled_back status", 2*time.Second, func() bool {
		return up.Status().State == StateRolledBack
	})
	if got, _ := os.ReadFile(binPath); string(got) != "old-server" {
		t.Fatalf("binary = %q, want old-server after rollback", got)
	}
}

func TestRefreshLocal(t *testing.T) {
	dir := t.TempDir()
	writeLocalServerPackage(t, dir, "v2.0.0", "linux-x86_64", []byte("server"))
	writeLocalPkg(t, dir, "pierce-client-v7.0.0-linux-x86_64.tar.gz", "client")
	up := testUpdater(t, filepath.Join(t.TempDir(), "pierce-server"), dir, &fakeSupervisor{})
	up.RefreshLocal()
	st := up.Status()
	if st.LatestVersion != "v2.0.0" || st.LatestClientVersion != "v7.0.0" {
		t.Fatalf("status = %+v, want latest server/client v2.0.0/v7.0.0", st)
	}
}

func TestClientAssetLocalOnly(t *testing.T) {
	dir := t.TempDir()
	writeLocalPkg(t, dir, "pierce-client-v2.2.1-linux-x86_64.tar.gz", "local-pkg")
	up := testUpdater(t, filepath.Join(t.TempDir(), "pierce-server"), dir, &fakeSupervisor{})
	version, target, asset, err := up.ClientAsset("https://pierce.example.com")
	if err != nil {
		t.Fatalf("ClientAsset: %v", err)
	}
	if version != "v2.2.1" || target == nil || target.ID != "linux-x86_64" {
		t.Fatalf("version/target = %q/%+v", version, target)
	}
	if asset == nil || asset.URL != "https://pierce.example.com/update/pierce-client-v2.2.1-linux-x86_64.tar.gz" {
		t.Fatalf("asset = %+v", asset)
	}
	if asset.Size != int64(len("local-pkg")) || len(asset.SHA256) != 64 {
		t.Fatalf("asset digest = %+v", asset)
	}

	empty := testUpdater(t, filepath.Join(t.TempDir(), "pierce-server"), "", &fakeSupervisor{})
	if _, _, _, err := empty.ClientAsset("https://pierce.example.com"); !errors.Is(err, ErrUpdateDisabled) {
		t.Fatalf("empty update_dir error = %v, want ErrUpdateDisabled", err)
	}
}

func TestClientAssetRejectsLoopbackBase(t *testing.T) {
	dir := t.TempDir()
	writeLocalPkg(t, dir, "pierce-client-v2.2.1-linux-x86_64.tar.gz", "local-pkg")
	up := testUpdater(t, filepath.Join(t.TempDir(), "pierce-server"), dir, &fakeSupervisor{})
	if _, _, _, err := up.ClientAsset("http://127.0.0.1:8080"); !errors.Is(err, ErrUpdateBaseUnreachable) {
		t.Fatalf("loopback base error = %v, want ErrUpdateBaseUnreachable", err)
	}
}

func TestClientDirectiveTimeout(t *testing.T) {
	if got := ClientDirectiveTimeout(0); got != 600 {
		t.Fatalf("size 0 timeout = %d, want 600", got)
	}
	if got := ClientDirectiveTimeout(100 << 20); got != 700 {
		t.Fatalf("100MiB timeout = %d, want 700", got)
	}
	if got := ClientDirectiveTimeout(10 << 30); got != 3600 {
		t.Fatalf("10GiB timeout = %d, want 3600", got)
	}
}

func TestConfigureUpdatesDirAndKeepBackups(t *testing.T) {
	up := New(Options{CurrentVersion: "v1.0.0"})
	up.Configure(UpdateSettings{Dir: " /tmp/x ", KeepBackups: 3})
	if got := up.UpdateDir(); got != "/tmp/x" {
		t.Fatalf("update_dir = %q, want /tmp/x", got)
	}
	if got := up.keepBackupsNow(); got != 3 {
		t.Fatalf("keep_backups = %d, want 3", got)
	}
	up.Configure(UpdateSettings{Dir: "", KeepBackups: -1})
	if got := up.UpdateDir(); got != "" {
		t.Fatalf("update_dir = %q, want empty", got)
	}
	if got := up.keepBackupsNow(); got != 0 {
		t.Fatalf("keep_backups = %d, want 0", got)
	}
}

func TestInstallLocalExposesStages(t *testing.T) {
	dir := t.TempDir()
	updateDir := t.TempDir()
	binPath := filepath.Join(dir, "pierce-server")
	if err := os.WriteFile(binPath, []byte("old-server"), 0o755); err != nil {
		t.Fatal(err)
	}
	writeLocalServerPackage(t, updateDir, "v2.0.0", "linux-x86_64", []byte("new-server"))

	entered := make(chan struct{}, 1)
	release := make(chan struct{})
	sup := &fakeSupervisor{onRestart: func(call int) error {
		select {
		case entered <- struct{}{}:
		default:
		}
		<-release
		return nil
	}}
	up := testUpdater(t, binPath, updateDir, sup)
	if !up.InstallLocal(context.Background()) {
		t.Fatal("InstallLocal returned false")
	}

	// Once the restart is requested the binary/web are already swapped, so the
	// stage must be "restarting" (state stays installing until the gate passes).
	select {
	case <-entered:
	case <-time.After(3 * time.Second):
		t.Fatal("update never reached the restart step")
	}
	if st := up.Status(); st.Stage != StageRestarting || st.State != StateInstalling {
		t.Fatalf("status during restart = %+v, want stage=%s state=%s", st, StageRestarting, StateInstalling)
	}

	// Terminal state clears the stage.
	close(release)
	waitFor(t, "updated terminal state", 3*time.Second, func() bool {
		return up.Status().State == StateUpdated
	})
	if st := up.Status(); st.Stage != "" {
		t.Fatalf("stage after terminal update = %q, want cleared", st.Stage)
	}
}
