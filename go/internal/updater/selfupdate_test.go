package updater

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
)

// shaOf returns the hex sha256 and byte length of payload.
func shaOf(payload []byte) (string, int64) {
	sum := sha256.Sum256(payload)
	return hex.EncodeToString(sum[:]), int64(len(payload))
}

// writeLocalServerPackage drops a real pierce-server tarball into dir and
// returns its file name.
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

// countingServer counts requests so a local update can prove it never went out
// to the network.
type countingServer struct {
	srv   *httptest.Server
	mu    sync.Mutex
	count int
}

func newCountingServer(t *testing.T) *countingServer {
	t.Helper()
	cs := &countingServer{}
	cs.srv = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		cs.mu.Lock()
		cs.count++
		cs.mu.Unlock()
		http.Error(w, "must not be called", http.StatusInternalServerError)
	}))
	t.Cleanup(cs.srv.Close)
	return cs
}

func (c *countingServer) Count() int {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.count
}

func TestServerUpdatePrefersLocalPackage(t *testing.T) {
	newContent := []byte("#!/bin/sh\necho local-upgrade\n")
	updateDir := t.TempDir()
	writeLocalServerPackage(t, updateDir, "v9.9.9", "x86_64-unknown-linux-gnu", newContent)

	remote := newCountingServer(t)
	binPath := filepath.Join(t.TempDir(), "pierce-server")
	if err := os.WriteFile(binPath, []byte("old-binary"), 0o755); err != nil {
		t.Fatalf("write old binary: %v", err)
	}
	sup := &fakeSupervisor{}
	up := testUpdater(t, binPath, remote.srv.URL+"/manifest.json", sup)
	up.SetUpdateDir(updateDir)

	up.CheckOnce(context.Background())

	st := up.Status()
	if st.State != StateUpdated || st.CurrentVersion != "v9.9.9" || st.LastError != "" {
		t.Fatalf("status = %+v, want updated v9.9.9", st)
	}
	if !strings.HasPrefix(st.CheckURL, "local:") {
		t.Fatalf("check_url = %q, want a local: source", st.CheckURL)
	}
	if remote.Count() != 0 {
		t.Fatalf("remote requests = %d, a local package must not touch the network", remote.Count())
	}
	if sup.Calls() != 1 {
		t.Fatalf("restart calls = %d, want 1", sup.Calls())
	}
	got, err := os.ReadFile(binPath)
	if err != nil || !bytes.Equal(got, newContent) {
		t.Fatalf("binary not replaced by the local package: %q err=%v", got, err)
	}
}

func TestServerUpdateLocalSameVersionNoAction(t *testing.T) {
	updateDir := t.TempDir()
	writeLocalServerPackage(t, updateDir, "v1.0.0", "x86_64-unknown-linux-gnu", []byte("same-version"))
	remote := newCountingServer(t)
	binPath := filepath.Join(t.TempDir(), "pierce-server")
	if err := os.WriteFile(binPath, []byte("old-binary"), 0o755); err != nil {
		t.Fatalf("write old binary: %v", err)
	}
	sup := &fakeSupervisor{}
	up := testUpdater(t, binPath, remote.srv.URL+"/manifest.json", sup)
	up.SetUpdateDir(updateDir)

	up.CheckOnce(context.Background())

	st := up.Status()
	if st.State != StateIdle || st.LastError != "" {
		t.Fatalf("status = %+v, want idle", st)
	}
	if !strings.HasPrefix(st.CheckURL, "local:") {
		t.Fatalf("check_url = %q", st.CheckURL)
	}
	if sup.Calls() != 0 || remote.Count() != 0 {
		t.Fatalf("restart=%d requests=%d, want 0/0", sup.Calls(), remote.Count())
	}
	if got, _ := os.ReadFile(binPath); string(got) != "old-binary" {
		t.Fatalf("binary must stay untouched, got %q", got)
	}
}

func TestServerUpdateLocalBehindVersionNoAction(t *testing.T) {
	updateDir := t.TempDir()
	writeLocalServerPackage(t, updateDir, "v0.9.0", "x86_64-unknown-linux-gnu", []byte("older"))
	sup := &fakeSupervisor{}
	binPath := filepath.Join(t.TempDir(), "pierce-server")
	if err := os.WriteFile(binPath, []byte("old-binary"), 0o755); err != nil {
		t.Fatalf("write old binary: %v", err)
	}
	up := testUpdater(t, binPath, "", sup)
	up.SetUpdateDir(updateDir)

	up.CheckOnce(context.Background())

	st := up.Status()
	if st.State != StateIdle || !strings.Contains(st.Note, "behind") || !strings.Contains(st.Note, "local") {
		t.Fatalf("status = %+v, want idle with a local-behind note", st)
	}
	if sup.Calls() != 0 {
		t.Fatalf("restart calls = %d, want 0", sup.Calls())
	}
}

func TestServerUpdateFallsBackToManifest(t *testing.T) {
	// update_dir holds only a client package: the server must fall back to the
	// release manifest instead of picking up a wrong archive.
	updateDir := t.TempDir()
	if err := os.WriteFile(filepath.Join(updateDir, "pierce-client-v9.9.9-x86_64-unknown-linux-gnu.tar.gz"), []byte("client"), 0o644); err != nil {
		t.Fatalf("write client package: %v", err)
	}
	newContent := []byte("from-manifest")
	pkg, sha, size := makeServerPackage(t, newContent, "v2.0.0", "linux-x86_64")
	name := "pierce-server-v2.0.0-linux-x86_64.tar.gz"
	rs := newReleaseServer(t, "v2.0.0", name, pkg)
	rs.setManifestJSON(Manifest{
		Schema: 1, Version: "v2.0.0", URLBase: rs.urlBase(),
		Targets: []Target{{ID: "linux-x86_64", Server: &Asset{Name: name, SHA256: sha, Size: size}}},
	})

	binPath := filepath.Join(t.TempDir(), "pierce-server")
	if err := os.WriteFile(binPath, []byte("old-binary"), 0o755); err != nil {
		t.Fatalf("write old binary: %v", err)
	}
	sup := &fakeSupervisor{}
	up := testUpdater(t, binPath, rs.manifestURL(), sup)
	up.SetUpdateDir(updateDir)

	up.CheckOnce(context.Background())

	st := up.Status()
	if st.State != StateUpdated || st.CurrentVersion != "v2.0.0" || strings.HasPrefix(st.CheckURL, "local:") {
		t.Fatalf("status = %+v, want an updated manifest-sourced release", st)
	}
	if got, _ := os.ReadFile(binPath); !bytes.Equal(got, newContent) {
		t.Fatalf("binary not replaced from the manifest: %q", got)
	}
}

// TestDownloadAssetResumesPartialFile proves the resume + retry path: the first
// response is cut short, the second one must be a Range continuation.
func TestDownloadAssetResumesPartialFile(t *testing.T) {
	payload := bytes.Repeat([]byte("pierce-resume-"), 4096)
	sum, size := shaOf(payload)
	half := len(payload) / 2

	var (
		mu       sync.Mutex
		requests int
		ranges   []string
	)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		requests++
		ranges = append(ranges, r.Header.Get("Range"))
		n := requests
		mu.Unlock()

		if n == 1 {
			// Announce the full length but only deliver half, then drop the
			// connection: the client sees an unexpected EOF.
			w.Header().Set("Content-Length", fmt.Sprintf("%d", len(payload)))
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(payload[:half])
			return
		}
		start := 0
		if rg := r.Header.Get("Range"); strings.HasPrefix(rg, "bytes=") {
			if _, err := fmt.Sscanf(strings.TrimPrefix(rg, "bytes="), "%d-", &start); err != nil {
				t.Errorf("bad range %q: %v", rg, err)
			}
		}
		body := payload[start:]
		w.Header().Set("Content-Range", fmt.Sprintf("bytes %d-%d/%d", start, len(payload)-1, len(payload)))
		w.Header().Set("Content-Length", fmt.Sprintf("%d", len(body)))
		w.WriteHeader(http.StatusPartialContent)
		_, _ = w.Write(body)
	}))
	defer srv.Close()

	dest := filepath.Join(t.TempDir(), "package.tar.gz")
	up := testUpdater(t, filepath.Join(t.TempDir(), "pierce-server"), "", &fakeSupervisor{})
	manifest := &Manifest{Schema: 1, Version: "v9.9.9", URLBase: srv.URL}
	asset := &Asset{Name: "pierce-server-v9.9.9-linux-x86_64.tar.gz", SHA256: sum, Size: size}

	if err := up.downloadAsset(context.Background(), manifest, asset, dest, ""); err != nil {
		t.Fatalf("downloadAsset: %v", err)
	}
	got, err := os.ReadFile(dest)
	if err != nil || !bytes.Equal(got, payload) {
		t.Fatalf("resumed file mismatch: len=%d err=%v", len(got), err)
	}
	mu.Lock()
	defer mu.Unlock()
	if requests != 2 {
		t.Fatalf("requests = %d, want 2 (interrupted + resume)", requests)
	}
	if ranges[0] != "" {
		t.Fatalf("first request must not carry Range, got %q", ranges[0])
	}
	if !strings.HasPrefix(ranges[1], "bytes=") {
		t.Fatalf("second request must resume with Range, got %q", ranges[1])
	}
}

// TestDownloadAssetLocalManifestCopiesFromDisk proves the self-hosted path does
// not perform any HTTP request at all.
func TestDownloadAssetLocalManifestCopiesFromDisk(t *testing.T) {
	payload := bytes.Repeat([]byte("local-package"), 128)
	sum, size := shaOf(payload)
	dir := t.TempDir()
	name := "pierce-server-v3.0.0-linux-x86_64.tar.gz"
	if err := os.WriteFile(filepath.Join(dir, name), payload, 0o644); err != nil {
		t.Fatalf("write package: %v", err)
	}
	remote := newCountingServer(t)
	dest := filepath.Join(t.TempDir(), "package.tar.gz")
	up := testUpdater(t, filepath.Join(t.TempDir(), "pierce-server"), remote.srv.URL+"/manifest.json", &fakeSupervisor{})

	manifest := &Manifest{Schema: 1, Version: "v3.0.0", URLBase: "file://" + dir}
	asset := &Asset{Name: name, SHA256: sum, Size: size}
	if err := up.downloadAsset(context.Background(), manifest, asset, dest, dir); err != nil {
		t.Fatalf("downloadAsset(local): %v", err)
	}
	if remote.Count() != 0 {
		t.Fatalf("local copy made %d HTTP requests", remote.Count())
	}
	got, err := os.ReadFile(dest)
	if err != nil || !bytes.Equal(got, payload) {
		t.Fatalf("copied file mismatch: %q err=%v", got, err)
	}
}

// TestDownloadAssetLocalHashMismatchFails keeps the sha256 guard on the disk
// copy path.
func TestDownloadAssetLocalHashMismatchFails(t *testing.T) {
	dir := t.TempDir()
	name := "pierce-server-v3.0.0-linux-x86_64.tar.gz"
	if err := os.WriteFile(filepath.Join(dir, name), []byte("tampered"), 0o644); err != nil {
		t.Fatalf("write package: %v", err)
	}
	dest := filepath.Join(t.TempDir(), "package.tar.gz")
	up := testUpdater(t, filepath.Join(t.TempDir(), "pierce-server"), "", &fakeSupervisor{})
	asset := &Asset{Name: name, SHA256: strings.Repeat("0", 64), Size: int64(len("tampered"))}

	err := up.downloadAsset(context.Background(), &Manifest{Version: "v3.0.0"}, asset, dest, dir)
	if err == nil || !strings.Contains(err.Error(), "sha256 mismatch") {
		t.Fatalf("err = %v, want sha256 mismatch", err)
	}
	if _, statErr := os.Stat(dest); !os.IsNotExist(statErr) {
		t.Fatalf("corrupt copy must be removed, stat err = %v", statErr)
	}
}

// TestEnabledWithLocalOnly proves a self-hosted server package is a valid update
// source even when update_url is empty.
func TestEnabledWithLocalOnly(t *testing.T) {
	dir := t.TempDir()
	writeLocalServerPackage(t, dir, "v9.9.9", "x86_64-unknown-linux-gnu", []byte("x"))
	up := testUpdater(t, filepath.Join(t.TempDir(), "pierce-server"), "", &fakeSupervisor{})
	if up.Enabled() {
		t.Fatalf("Enabled() without update_dir must be false")
	}
	up.SetUpdateDir(dir)
	if !up.Enabled() {
		t.Fatalf("Enabled() with a local server package must be true")
	}
}
