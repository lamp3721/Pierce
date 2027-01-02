package api_test

import (
	"archive/tar"
	"archive/zip"
	"bytes"
	"compress/gzip"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"mime/multipart"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"pierce/pierced/internal/config"
	"pierce/pierced/internal/pkgarchive"
	"pierce/pierced/internal/store"
	"pierce/pierced/internal/supervisor"
	"pierce/pierced/internal/updater"
)

type pkgFile struct {
	name string
	data []byte
	mode os.FileMode
}

func newUploadEnv(t *testing.T, mutate func(*config.Config), opts ...envOption) (*testEnv, string) {
	t.Helper()
	e := newTestEnvWith(t, mutate, opts...)
	up := updater.New(updater.Options{
		CurrentVersion: "v3.4.0",
		ClientVersion:  "v3.4.0",
		TargetID:       "linux-x86_64",
		DataDir:        e.cfg.DataDir,
		UpdateDir:      "",
	})
	e.apiSrv.SetUpdater(up)
	return e, e.login("admin", "admin123")
}

func manifestJSON(t *testing.T, m pkgarchive.Manifest) []byte {
	t.Helper()
	b, err := pkgarchive.MarshalManifest(m)
	if err != nil {
		t.Fatalf("marshal manifest: %v", err)
	}
	return b
}

func buildTarGzPackage(t *testing.T, m pkgarchive.Manifest, files []pkgFile) []byte {
	t.Helper()
	var buf bytes.Buffer
	gz := gzip.NewWriter(&buf)
	tw := tar.NewWriter(gz)
	write := func(name string, data []byte, mode os.FileMode) {
		if err := tw.WriteHeader(&tar.Header{Name: name, Mode: int64(mode.Perm()), Size: int64(len(data)), ModTime: time.Unix(1700000000, 0)}); err != nil {
			t.Fatalf("tar header %s: %v", name, err)
		}
		if _, err := tw.Write(data); err != nil {
			t.Fatalf("tar write %s: %v", name, err)
		}
	}
	write("manifest.json", manifestJSON(t, m), 0o644)
	for _, f := range files {
		write(f.name, f.data, f.mode)
	}
	if err := tw.Close(); err != nil {
		t.Fatalf("tar close: %v", err)
	}
	if err := gz.Close(); err != nil {
		t.Fatalf("gzip close: %v", err)
	}
	return buf.Bytes()
}

func buildTarGzWithoutManifest(t *testing.T, files []pkgFile) []byte {
	t.Helper()
	var buf bytes.Buffer
	gz := gzip.NewWriter(&buf)
	tw := tar.NewWriter(gz)
	for _, f := range files {
		if err := tw.WriteHeader(&tar.Header{Name: f.name, Mode: int64(f.mode.Perm()), Size: int64(len(f.data)), ModTime: time.Unix(1700000000, 0)}); err != nil {
			t.Fatalf("tar header %s: %v", f.name, err)
		}
		if _, err := tw.Write(f.data); err != nil {
			t.Fatalf("tar write %s: %v", f.name, err)
		}
	}
	if err := tw.Close(); err != nil {
		t.Fatalf("tar close: %v", err)
	}
	if err := gz.Close(); err != nil {
		t.Fatalf("gzip close: %v", err)
	}
	return buf.Bytes()
}

func buildZipPackage(t *testing.T, m pkgarchive.Manifest, files []pkgFile) []byte {
	t.Helper()
	var buf bytes.Buffer
	zw := zip.NewWriter(&buf)
	write := func(name string, data []byte, mode os.FileMode) {
		hdr := &zip.FileHeader{Name: name, Method: zip.Deflate}
		hdr.SetMode(mode)
		hdr.Modified = time.Unix(1700000000, 0)
		w, err := zw.CreateHeader(hdr)
		if err != nil {
			t.Fatalf("zip header %s: %v", name, err)
		}
		if _, err := w.Write(data); err != nil {
			t.Fatalf("zip write %s: %v", name, err)
		}
	}
	write("manifest.json", manifestJSON(t, m), 0o644)
	for _, f := range files {
		write(f.name, f.data, f.mode)
	}
	if err := zw.Close(); err != nil {
		t.Fatalf("zip close: %v", err)
	}
	return buf.Bytes()
}

func uploadPackage(t *testing.T, e *testEnv, token, kind, filename string, data []byte) (*http.Response, []byte) {
	t.Helper()
	var buf bytes.Buffer
	mw := multipart.NewWriter(&buf)
	if err := mw.WriteField("kind", kind); err != nil {
		t.Fatalf("write kind: %v", err)
	}
	fw, err := mw.CreateFormFile("file", filename)
	if err != nil {
		t.Fatalf("create file field: %v", err)
	}
	if _, err := fw.Write(data); err != nil {
		t.Fatalf("write file field: %v", err)
	}
	if err := mw.Close(); err != nil {
		t.Fatalf("close multipart: %v", err)
	}
	req, err := http.NewRequest(http.MethodPost, e.srv.URL+"/api/update/upload", &buf)
	if err != nil {
		t.Fatalf("new upload request: %v", err)
	}
	req.Header.Set("Content-Type", mw.FormDataContentType())
	req.Header.Set("Authorization", "Bearer "+token)
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatalf("upload: %v", err)
	}
	defer resp.Body.Close()
	var out bytes.Buffer
	if _, err := out.ReadFrom(resp.Body); err != nil {
		t.Fatalf("read upload response: %v", err)
	}
	return resp, out.Bytes()
}

type uploadSkipped struct {
	ID      string `json:"id"`
	Reason  string `json:"reason"`
	Message string `json:"message"`
}

type uploadEnvelope struct {
	Upload struct {
		Kind      string           `json:"kind"`
		Version   string           `json:"version"`
		Target    string           `json:"target"`
		SHA256    string           `json:"sha256"`
		Size      int64            `json:"size"`
		Filename  string           `json:"filename"`
		Triggered bool             `json:"triggered"`
		State     string           `json:"state"`
		Stage     string           `json:"stage"`
		Note      string           `json:"note"`
		Warning   string           `json:"warning"`
		Pushed    *int             `json:"pushed"`
		Skipped   *[]uploadSkipped `json:"skipped"`
	} `json:"upload"`
}

func decodeUpload(t *testing.T, body []byte) uploadEnvelope {
	t.Helper()
	var env uploadEnvelope
	if err := json.Unmarshal(body, &env); err != nil {
		t.Fatalf("decode upload response %s: %v", body, err)
	}
	return env
}

func serverPkgFiles() []pkgFile {
	return []pkgFile{
		{"pierce-server", []byte("server"), 0o755},
		{"pierced", []byte("self"), 0o755},
	}
}

func clientPkgFiles() []pkgFile {
	return []pkgFile{{"pierce-client", []byte("client"), 0o755}}
}

func TestUpdateUploadServerPackageStoresAndTriggers(t *testing.T) {
	e, token := newUploadEnv(t, nil)
	data := buildTarGzPackage(t, pkgarchive.Manifest{
		Package: "pierce", Kind: pkgarchive.KindServer, Version: "v3.5.0",
		Target: "linux-x86_64", Files: []string{"pierce-server", "pierced"},
	}, serverPkgFiles())

	resp, body := uploadPackage(t, e, token, "server", "server.tar.gz", data)
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("upload status %d body %s", resp.StatusCode, body)
	}
	env := decodeUpload(t, body).Upload
	if env.Kind != "server" || env.Version != "v3.5.0" || env.Target != "linux-x86_64" ||
		!env.Triggered || env.Filename != "pierce-server-v3.5.0-linux-x86_64.tar.gz" {
		t.Fatalf("upload response = %+v", env)
	}
	if env.Note == "" {
		t.Fatalf("auto update_dir fallback must be explained in note: %+v", env)
	}
	if env.SHA256 == "" || env.Size <= 0 {
		t.Fatalf("digest/size missing: %+v", env)
	}

	dir := filepath.Join(e.cfg.DataDir, "update")
	stored := filepath.Join(dir, env.Filename)
	info, err := os.Stat(stored)
	if err != nil {
		t.Fatalf("stored package missing: %v", err)
	}
	if info.Mode().Perm() != 0o600 {
		t.Fatalf("stored package mode = %o, want 600", info.Mode().Perm())
	}
	pkg, err := pkgarchive.Open(stored)
	if err != nil {
		t.Fatalf("open stored package: %v", err)
	}
	if pkg.Manifest.Kind != pkgarchive.KindServer || pkg.Manifest.Version != "v3.5.0" {
		t.Fatalf("stored manifest = %+v", pkg.Manifest)
	}
	if got, ok, err := e.st.GetSetting(store.SettingUpdateDir); err != nil || !ok || got != dir {
		t.Fatalf("persisted update_dir = %q ok=%v err=%v, want %q", got, ok, err, dir)
	}
}

func TestUpdateUploadRejectsWrongKindAndTarget(t *testing.T) {
	e, token := newUploadEnv(t, nil)

	// A client package cannot update the server.
	clientPkg := buildTarGzPackage(t, pkgarchive.Manifest{
		Package: "pierce", Kind: pkgarchive.KindClient, Version: "v3.5.0",
		Target: "linux-x86_64", Files: []string{"pierce-client"},
	}, clientPkgFiles())
	resp, body := uploadPackage(t, e, token, "server", "client.tar.gz", clientPkg)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), "wrong_package_kind") ||
		!strings.Contains(string(body), "client package cannot update the server") {
		t.Fatalf("client-as-server = %d %s", resp.StatusCode, body)
	}

	// A server package cannot update a client.
	serverPkg := buildTarGzPackage(t, pkgarchive.Manifest{
		Package: "pierce", Kind: pkgarchive.KindServer, Version: "v3.5.0",
		Target: "linux-x86_64", Files: []string{"pierce-server", "pierced"},
	}, serverPkgFiles())
	resp, body = uploadPackage(t, e, token, "client", "server.tar.gz", serverPkg)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), "wrong_package_kind") ||
		!strings.Contains(string(body), "server package cannot update a client") {
		t.Fatalf("server-as-client = %d %s", resp.StatusCode, body)
	}

	// Server package for another target.
	wrongTarget := buildTarGzPackage(t, pkgarchive.Manifest{
		Package: "pierce", Kind: pkgarchive.KindServer, Version: "v3.5.0",
		Target: "linux-aarch64", Files: []string{"pierce-server", "pierced"},
	}, serverPkgFiles())
	resp, body = uploadPackage(t, e, token, "server", "arm.tar.gz", wrongTarget)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), "wrong_target") {
		t.Fatalf("wrong target = %d %s", resp.StatusCode, body)
	}

	// Client packages must match this server's target too.
	wrongClientTarget := buildTarGzPackage(t, pkgarchive.Manifest{
		Package: "pierce", Kind: pkgarchive.KindClient, Version: "v3.5.0",
		Target: "linux-aarch64", Files: []string{"pierce-client"},
	}, clientPkgFiles())
	resp, body = uploadPackage(t, e, token, "client", "arm-client.tar.gz", wrongClientTarget)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), "wrong_target") {
		t.Fatalf("client wrong target = %d %s", resp.StatusCode, body)
	}
}

func TestUpdateUploadRejectsOldVersionAndBadPackage(t *testing.T) {
	e, token := newUploadEnv(t, nil)

	// Use the running version as the package version so the "not newer" check
	// stays stable when the compiled-in version changes.
	resp, verBody := e.do(http.MethodGet, "/api/version", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET /api/version: status %d body %s", resp.StatusCode, verBody)
	}
	var verEnv struct {
		Version struct {
			CurrentVersion string `json:"current_version"`
		} `json:"version"`
	}
	if err := json.Unmarshal(verBody, &verEnv); err != nil {
		t.Fatalf("decode version: %v body %s", err, verBody)
	}
	current := verEnv.Version.CurrentVersion
	if current == "" {
		t.Fatalf("current_version is empty: %s", verBody)
	}
	old := buildTarGzPackage(t, pkgarchive.Manifest{
		Package: "pierce", Kind: pkgarchive.KindServer, Version: current,
		Target: "linux-x86_64", Files: []string{"pierce-server", "pierced"},
	}, serverPkgFiles())
	resp, body := uploadPackage(t, e, token, "server", "old.tar.gz", old)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), "version_not_newer") {
		t.Fatalf("old version = %d %s", resp.StatusCode, body)
	}

	noManifest := buildTarGzWithoutManifest(t, serverPkgFiles())
	resp, body = uploadPackage(t, e, token, "server", "nomani.tar.gz", noManifest)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), "bad_package") ||
		!strings.Contains(string(body), "manifest.json") {
		t.Fatalf("missing manifest = %d %s", resp.StatusCode, body)
	}
}

func TestUpdateUploadClientZipPushesWithLocalSource(t *testing.T) {
	sup := &fakeSupervisor{state: supervisor.State{
		Stats: supervisor.StatsSnapshot{Clients: map[string]supervisor.ClientStats{
			"c1": {Online: true},
		}},
	}}
	e, token := newUploadEnv(t, func(c *config.Config) {
		c.UpdateBaseURL = "http://203.0.113.10:8080"
	}, withSupervisor(sup))
	if err := e.st.CreateClient(store.Client{ID: "c1", Name: "c1", Token: "tok", CreatedAt: 1}); err != nil {
		t.Fatalf("create client: %v", err)
	}

	zipData := buildZipPackage(t, pkgarchive.Manifest{
		Package: "pierce", Kind: pkgarchive.KindClient, Version: "v3.5.0",
		Target: "linux-x86_64", Files: []string{"pierce-client"},
	}, clientPkgFiles())
	resp, body := uploadPackage(t, e, token, "client", "client.zip", zipData)
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("client upload status %d body %s", resp.StatusCode, body)
	}
	env := decodeUpload(t, body).Upload
	if !env.Triggered || env.Pushed == nil || *env.Pushed != 1 || env.Skipped == nil || len(*env.Skipped) != 0 {
		t.Fatalf("client upload push result = %+v", env)
	}
	if env.Filename != "pierce-client-v3.5.0-linux-x86_64.tar.gz" {
		t.Fatalf("filename = %q", env.Filename)
	}
	stored := filepath.Join(e.cfg.DataDir, "update", env.Filename)
	pkg, err := pkgarchive.Open(stored)
	if err != nil {
		t.Fatalf("converted zip package: %v", err)
	}
	if pkg.Manifest.Kind != pkgarchive.KindClient {
		t.Fatalf("converted manifest = %+v", pkg.Manifest)
	}
	st, ok := e.updates.Status("c1")
	if !ok || st.State != supervisor.ClientUpdateRequested || st.TargetVersion != "v3.5.0" {
		t.Fatalf("client directive = %+v ok=%v", st, ok)
	}
}

func TestUpdateUploadClientUnreachableBaseIsWarning(t *testing.T) {
	e, token := newUploadEnv(t, nil)
	if err := e.st.CreateClient(store.Client{ID: "c1", Name: "c1", Token: "tok", CreatedAt: 1}); err != nil {
		t.Fatalf("create client: %v", err)
	}
	data := buildTarGzPackage(t, pkgarchive.Manifest{
		Package: "pierce", Kind: pkgarchive.KindClient, Version: "v3.5.0",
		Target: "linux-x86_64", Files: []string{"pierce-client"},
	}, clientPkgFiles())
	resp, body := uploadPackage(t, e, token, "client", "client.tar.gz", data)
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("client upload status %d body %s", resp.StatusCode, body)
	}
	env := decodeUpload(t, body).Upload
	if env.Triggered {
		t.Fatalf("loopback update_base_url must not be reported as triggered: %+v", env)
	}
	if !strings.Contains(env.Warning, "update_base_url") {
		t.Fatalf("warning = %q, want update_base_url hint", env.Warning)
	}
	if env.Pushed == nil || *env.Pushed != 0 || env.Skipped == nil || len(*env.Skipped) != 1 {
		t.Fatalf("pushed/skipped = %+v", env)
	}
	// The package is still stored for a later retry.
	if _, err := os.Stat(filepath.Join(e.cfg.DataDir, "update", env.Filename)); err != nil {
		t.Fatalf("package not stored on warning: %v", err)
	}
}

// stageSupervisor holds the restart step open so the installing/restarting
// stages can be observed from the REST layer.
type stageSupervisor struct {
	entered chan struct{}
	release chan struct{}
}

func (s *stageSupervisor) Restart(ctx context.Context, _ time.Duration) error {
	select {
	case s.entered <- struct{}{}:
	default:
	}
	select {
	case <-s.release:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

func (s *stageSupervisor) Stop(context.Context) error { return nil }

func TestUpdateUploadServerReportsInstallingStage(t *testing.T) {
	sup := &stageSupervisor{entered: make(chan struct{}, 1), release: make(chan struct{})}
	e := newTestEnvWith(t, nil)
	binDir := t.TempDir()
	binPath := filepath.Join(binDir, "pierce-server")
	if err := os.WriteFile(binPath, []byte("old-server"), 0o755); err != nil {
		t.Fatal(err)
	}
	selfPath := filepath.Join(binDir, "pierced")
	if err := os.WriteFile(selfPath, []byte("old-self"), 0o755); err != nil {
		t.Fatal(err)
	}
	up := updater.New(updater.Options{
		CurrentVersion: "v3.4.0",
		TargetID:       "linux-x86_64",
		BinaryPath:     binPath,
		SelfPath:       selfPath,
		DataDir:        e.cfg.DataDir,
		KeepBackups:    1,
		HealthTimeout:  2 * time.Second,
		Supervisor:     sup,
		ExitFunc:       func(int) {},
		Logger:         slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	e.apiSrv.SetUpdater(up)
	token := e.login("admin", "admin123")

	data := buildTarGzPackage(t, pkgarchive.Manifest{
		Package: "pierce", Kind: pkgarchive.KindServer, Version: "v3.5.0",
		Target: "linux-x86_64", Files: []string{"pierce-server", "pierced"},
	}, serverPkgFiles())
	resp, body := uploadPackage(t, e, token, "server", "server.tar.gz", data)
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("upload status %d body %s", resp.StatusCode, body)
	}
	env := decodeUpload(t, body).Upload
	if !env.Triggered {
		t.Fatalf("server upload not triggered: %+v", env)
	}
	if env.State != updater.StateInstalling {
		t.Fatalf("upload state = %q, want installing", env.State)
	}
	if env.Stage != updater.StageInstalling && env.Stage != updater.StageRestarting {
		t.Fatalf("upload stage = %q, want installing or restarting", env.Stage)
	}

	// Let the restart finish; the terminal update must clear the stage.
	close(sup.release)
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		st := up.Status()
		if st.State == updater.StateUpdated && st.Stage == "" {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("update did not reach a clean terminal state: %+v", up.Status())
}

func TestUpdateUploadClientReportsPushingStage(t *testing.T) {
	entered := make(chan struct{})
	release := make(chan struct{})
	sup := &fakeSupervisor{
		state: supervisor.State{Stats: supervisor.StatsSnapshot{Clients: map[string]supervisor.ClientStats{
			"c1": {Online: true},
		}}},
		applyFn: func() error {
			close(entered)
			<-release
			return nil
		},
	}
	e, token := newUploadEnv(t, func(c *config.Config) {
		c.UpdateBaseURL = "http://203.0.113.10:8080"
	}, withSupervisor(sup))
	if err := e.st.CreateClient(store.Client{ID: "c1", Name: "c1", Token: "tok", CreatedAt: 1}); err != nil {
		t.Fatalf("create client: %v", err)
	}

	data := buildTarGzPackage(t, pkgarchive.Manifest{
		Package: "pierce", Kind: pkgarchive.KindClient, Version: "v3.5.0",
		Target: "linux-x86_64", Files: []string{"pierce-client"},
	}, clientPkgFiles())

	errCh := make(chan error, 1)
	go func() {
		var buf bytes.Buffer
		mw := multipart.NewWriter(&buf)
		if err := mw.WriteField("kind", "client"); err != nil {
			errCh <- err
			return
		}
		fw, err := mw.CreateFormFile("file", "client.tar.gz")
		if err != nil {
			errCh <- err
			return
		}
		if _, err := fw.Write(data); err != nil {
			errCh <- err
			return
		}
		if err := mw.Close(); err != nil {
			errCh <- err
			return
		}
		req, err := http.NewRequest(http.MethodPost, e.srv.URL+"/api/update/upload", &buf)
		if err != nil {
			errCh <- err
			return
		}
		req.Header.Set("Content-Type", mw.FormDataContentType())
		req.Header.Set("Authorization", "Bearer "+token)
		resp, err := http.DefaultClient.Do(req)
		if err != nil {
			errCh <- err
			return
		}
		resp.Body.Close()
		if resp.StatusCode != http.StatusAccepted {
			errCh <- fmt.Errorf("upload status %d", resp.StatusCode)
			return
		}
		errCh <- nil
	}()

	select {
	case <-entered:
	case <-time.After(3 * time.Second):
		t.Fatal("client push never reached apply")
	}
	// While the push is held open /api/version must report stage=pushing.
	resp, body := e.do(http.MethodGet, "/api/version", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET version: status %d body %s", resp.StatusCode, body)
	}
	var ver struct {
		Version struct {
			Stage string `json:"stage"`
		} `json:"version"`
	}
	if err := json.Unmarshal(body, &ver); err != nil {
		t.Fatalf("decode version: %v body %s", err, body)
	}
	if ver.Version.Stage != updater.StagePushing {
		t.Fatalf("stage during push = %q, want pushing", ver.Version.Stage)
	}

	close(release)
	if err := <-errCh; err != nil {
		t.Fatalf("client upload: %v", err)
	}
	resp, body = e.do(http.MethodGet, "/api/version", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET version after push: status %d body %s", resp.StatusCode, body)
	}
	var after struct {
		Version struct {
			Stage string `json:"stage"`
		} `json:"version"`
	}
	if err := json.Unmarshal(body, &after); err != nil {
		t.Fatalf("decode version: %v body %s", err, body)
	}
	if after.Version.Stage != "" {
		t.Fatalf("stage after push = %q, want cleared", after.Version.Stage)
	}
}

func TestUpdateUploadClientVersionRules(t *testing.T) {
	e, token := newUploadEnv(t, func(c *config.Config) {
		c.UpdateBaseURL = "http://203.0.113.10:8080"
	}, withSupervisor(&fakeSupervisor{}))

	// Older client package is rejected with a clear message.
	old := buildTarGzPackage(t, pkgarchive.Manifest{
		Package: "pierce", Kind: pkgarchive.KindClient, Version: "v3.3.0",
		Target: "linux-x86_64", Files: []string{"pierce-client"},
	}, clientPkgFiles())
	resp, body := uploadPackage(t, e, token, "client", "old-client.tar.gz", old)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), "version_not_newer") ||
		!strings.Contains(string(body), "is older than the current client version v3.4.0; upload a newer package") {
		t.Fatalf("older client package: status %d body %s", resp.StatusCode, body)
	}

	// Same-version client package is accepted (push current client to older clients).
	equal := buildTarGzPackage(t, pkgarchive.Manifest{
		Package: "pierce", Kind: pkgarchive.KindClient, Version: "v3.4.0",
		Target: "linux-x86_64", Files: []string{"pierce-client"},
	}, clientPkgFiles())
	resp, body = uploadPackage(t, e, token, "client", "equal-client.tar.gz", equal)
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("equal client package: status %d body %s", resp.StatusCode, body)
	}
	env := decodeUpload(t, body).Upload
	if env.Version != "v3.4.0" || env.Filename != "pierce-client-v3.4.0-linux-x86_64.tar.gz" {
		t.Fatalf("equal client upload response = %+v", env)
	}

	// Newer client package is accepted too.
	newer := buildTarGzPackage(t, pkgarchive.Manifest{
		Package: "pierce", Kind: pkgarchive.KindClient, Version: "v3.5.0",
		Target: "linux-x86_64", Files: []string{"pierce-client"},
	}, clientPkgFiles())
	resp, body = uploadPackage(t, e, token, "client", "newer-client.tar.gz", newer)
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("newer client package: status %d body %s", resp.StatusCode, body)
	}
}

func TestClientUpdateDeployAndTargetChecks(t *testing.T) {
	sup := &fakeSupervisor{state: supervisor.State{Stats: supervisor.StatsSnapshot{
		Clients: map[string]supervisor.ClientStats{
			"c-container": {Online: true, Deploy: "container", Target: "linux-x86_64"},
			"c-arm":       {Online: true, Deploy: "bare", Target: "linux-aarch64"},
			"c-ok":        {Online: true, Deploy: "bare", Target: "linux-x86_64"},
		},
	}}}
	e, token := newUploadEnv(t, func(c *config.Config) {
		c.UpdateBaseURL = "http://203.0.113.10:8080"
	}, withSupervisor(sup))
	for i, id := range []string{"c-container", "c-arm", "c-ok"} {
		if err := e.st.CreateClient(store.Client{ID: id, Name: id, Token: "tok", CreatedAt: int64(i + 1)}); err != nil {
			t.Fatalf("create client %s: %v", id, err)
		}
	}

	data := buildTarGzPackage(t, pkgarchive.Manifest{
		Package: "pierce", Kind: pkgarchive.KindClient, Version: "v3.5.0",
		Target: "linux-x86_64", Files: []string{"pierce-client"},
	}, clientPkgFiles())
	resp, body := uploadPackage(t, e, token, "client", "client.tar.gz", data)
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("upload status %d body %s", resp.StatusCode, body)
	}
	env := decodeUpload(t, body).Upload
	if !env.Triggered || env.Pushed == nil || *env.Pushed != 1 || env.Skipped == nil {
		t.Fatalf("upload push result = %+v", env)
	}
	byID := make(map[string]uploadSkipped)
	for _, sk := range *env.Skipped {
		byID[sk.ID] = sk
	}
	if sk := byID["c-container"]; sk.Reason != "container" || sk.Message == "" {
		t.Fatalf("container skip = %+v", sk)
	}
	if sk := byID["c-arm"]; sk.Reason != "target_mismatch" ||
		!strings.Contains(sk.Message, "linux-aarch64") || !strings.Contains(sk.Message, "linux-x86_64") {
		t.Fatalf("target skip = %+v", sk)
	}

	// Single client: container -> 409 container_deploy with an explanation.
	resp, body = e.do(http.MethodPost, "/api/clients/c-container/update", nil, token)
	if resp.StatusCode != http.StatusConflict || !strings.Contains(string(body), "container_deploy") ||
		!strings.Contains(string(body), "镜像") {
		t.Fatalf("single container update: status %d body %s", resp.StatusCode, body)
	}
	// Single client: target mismatch -> 400 target_mismatch naming both.
	resp, body = e.do(http.MethodPost, "/api/clients/c-arm/update", nil, token)
	if resp.StatusCode != http.StatusBadRequest || !strings.Contains(string(body), "target_mismatch") ||
		!strings.Contains(string(body), "linux-aarch64") {
		t.Fatalf("single target update: status %d body %s", resp.StatusCode, body)
	}
	// Normal client still receives the directive.
	resp, body = e.do(http.MethodPost, "/api/clients/c-ok/update", nil, token)
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("single normal update: status %d body %s", resp.StatusCode, body)
	}

	// Batch default: one pushed, two skipped with reasons.
	resp, body = e.do(http.MethodPost, "/api/clients/update", nil, token)
	if resp.StatusCode != http.StatusAccepted {
		t.Fatalf("batch update: status %d body %s", resp.StatusCode, body)
	}
	var batch struct {
		Requested int                `json:"requested"`
		Skipped   []clientUpdateSkip `json:"skipped"`
	}
	if err := json.Unmarshal(body, &batch); err != nil {
		t.Fatalf("decode batch: %v body %s", err, body)
	}
	if batch.Requested != 1 || len(batch.Skipped) != 2 {
		t.Fatalf("batch result = %+v body %s", batch, body)
	}
}

type clientUpdateSkip struct {
	ID      string `json:"id"`
	Reason  string `json:"reason"`
	Message string `json:"message"`
}
