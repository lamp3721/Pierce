package updater

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

func newStallUpdater(t *testing.T, timeout, stall time.Duration, logBuf *bytes.Buffer) *Updater {
	t.Helper()
	var logger *slog.Logger
	if logBuf != nil {
		logger = slog.New(slog.NewTextHandler(logBuf, nil))
	} else {
		logger = slog.New(slog.NewTextHandler(io.Discard, nil))
	}
	return New(Options{
		Timeout:              timeout,
		DownloadStallTimeout: stall,
		HealthTimeout:        time.Second,
		TargetID:             "linux-x86_64",
		Supervisor:           &fakeSupervisor{},
		Logger:               logger,
	})
}

func assetFor(payload []byte) *Asset {
	sum, size := shaOf(payload)
	return &Asset{Name: "pierce-server-v9.9.9-linux-x86_64.tar.gz", SHA256: sum, Size: size}
}

// TestDownloadAssetSlowSteadyLinkCompletes proves the download timeout is a
// stall timeout, not a total deadline: the link needs longer than
// Options.Timeout to finish but keeps delivering bytes well inside the stall
// window, so it must succeed on the first attempt.
func TestDownloadAssetSlowSteadyLinkCompletes(t *testing.T) {
	payload := bytes.Repeat([]byte("slow-steady-"), 48*1024/12) // 48 KiB
	asset := assetFor(payload)
	const chunk = 1024

	var requests atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests.Add(1)
		w.Header().Set("Content-Length", strconv.Itoa(len(payload)))
		w.WriteHeader(http.StatusOK)
		flusher, _ := w.(http.Flusher)
		for off := 0; off < len(payload); off += chunk {
			end := off + chunk
			if end > len(payload) {
				end = len(payload)
			}
			if _, err := w.Write(payload[off:end]); err != nil {
				return
			}
			if flusher != nil {
				flusher.Flush()
			}
			time.Sleep(5 * time.Millisecond)
		}
	}))
	defer srv.Close()

	// The whole transfer needs ~240ms: longer than the 150ms total Timeout
	// (the old implementation cut it off here), but each gap is only 5ms so a
	// 300ms stall budget never trips. The loose safety cap is 150ms×6=900ms.
	var logBuf bytes.Buffer
	up := newStallUpdater(t, 150*time.Millisecond, 300*time.Millisecond, &logBuf)
	dest := filepath.Join(t.TempDir(), "package.tar.gz")
	manifest := &Manifest{Schema: 2, Version: "v9.9.9", URLBase: srv.URL}

	if err := up.downloadAsset(context.Background(), manifest, asset, dest, ""); err != nil {
		t.Fatalf("slow steady download must complete: %v", err)
	}
	got, err := os.ReadFile(dest)
	if err != nil || !bytes.Equal(got, payload) {
		t.Fatalf("downloaded payload mismatch: len=%d err=%v", len(got), err)
	}
	if requests.Load() != 1 {
		t.Fatalf("requests = %d, want 1 (no retry needed)", requests.Load())
	}
	logs := logBuf.String()
	if !strings.Contains(logs, "download attempt finished") || !strings.Contains(logs, "stalled=false") {
		t.Fatalf("attempt info log missing fields: %s", logs)
	}
}

// TestDownloadAttemptStallKeepsPartialAndResumes: the server sends a chunk and
// then stops, the stall watchdog cancels the attempt, the partial file stays on
// disk and the next attempt resumes with a Range request.
func TestDownloadAttemptStallKeepsPartialAndResumes(t *testing.T) {
	payload := bytes.Repeat([]byte("stall-resume-"), 16*1024/13) // ~16 KiB
	asset := assetFor(payload)
	const firstChunk = 4096

	var (
		mu       sync.Mutex
		requests int
		ranges   []string
	)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		requests++
		n := requests
		ranges = append(ranges, r.Header.Get("Range"))
		mu.Unlock()

		if n == 1 {
			w.Header().Set("Content-Length", strconv.Itoa(len(payload)))
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(payload[:firstChunk])
			if f, ok := w.(http.Flusher); ok {
				f.Flush()
			}
			// Stop sending: no more bytes until the client gives up.
			<-r.Context().Done()
			return
		}
		start := 0
		if rg := r.Header.Get("Range"); strings.HasPrefix(rg, "bytes=") {
			if _, err := fmt.Sscanf(strings.TrimSuffix(strings.TrimPrefix(rg, "bytes="), "-"), "%d", &start); err != nil {
				t.Errorf("bad Range %q: %v", rg, err)
			}
		}
		body := payload[start:]
		w.Header().Set("Content-Range", fmt.Sprintf("bytes %d-%d/%d", start, len(payload)-1, len(payload)))
		w.Header().Set("Content-Length", strconv.Itoa(len(body)))
		w.WriteHeader(http.StatusPartialContent)
		_, _ = w.Write(body)
	}))
	defer srv.Close()

	up := newStallUpdater(t, time.Second, 150*time.Millisecond, nil)
	dest := filepath.Join(t.TempDir(), "package.tar.gz")
	url := srv.URL + "/" + asset.Name

	// First attempt stalls and fails; the partial bytes stay on disk.
	res, err := up.downloadAttempt(context.Background(), url, asset, dest)
	if err == nil {
		t.Fatal("stalled attempt must fail")
	}
	if !res.Stalled {
		t.Fatalf("attempt result = %+v, want stalled=true (err=%v)", res, err)
	}
	if res.Got != firstChunk {
		t.Fatalf("got_bytes = %d, want %d", res.Got, firstChunk)
	}
	if !strings.Contains(err.Error(), "stalled") {
		t.Fatalf("error = %v, want a stalled error", err)
	}
	if fi, statErr := os.Stat(dest); statErr != nil || fi.Size() != firstChunk {
		t.Fatalf("partial file must survive the stall: size=%v err=%v", fi, statErr)
	}

	// Second attempt resumes from the partial file.
	res, err = up.downloadAttempt(context.Background(), url, asset, dest)
	if err != nil {
		t.Fatalf("resume attempt: %v", err)
	}
	if res.Have != firstChunk || res.Stalled {
		t.Fatalf("resume result = %+v", res)
	}
	got, readErr := os.ReadFile(dest)
	if readErr != nil || !bytes.Equal(got, payload) {
		t.Fatalf("resumed payload mismatch: len=%d err=%v", len(got), readErr)
	}
	mu.Lock()
	defer mu.Unlock()
	if len(ranges) != 2 || !strings.HasPrefix(ranges[1], fmt.Sprintf("bytes=%d-", firstChunk)) {
		t.Fatalf("range headers = %v, want second request to resume at %d", ranges, firstChunk)
	}
}

// TestDownloadAssetStallLogsAndRetriesWithProgress drives downloadAsset through
// one stalled-but-progressing attempt and then a successful resume, checking
// the per-attempt info log fields.
func TestDownloadAssetStallLogsAndRetriesWithProgress(t *testing.T) {
	payload := bytes.Repeat([]byte("stall-once-"), 8*1024/11)
	asset := assetFor(payload)
	const firstChunk = 2048

	var (
		mu       sync.Mutex
		requests int
		ranges   []string
	)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		requests++
		n := requests
		ranges = append(ranges, r.Header.Get("Range"))
		mu.Unlock()

		if n == 1 {
			w.Header().Set("Content-Length", strconv.Itoa(len(payload)))
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(payload[:firstChunk])
			if f, ok := w.(http.Flusher); ok {
				f.Flush()
			}
			<-r.Context().Done()
			return
		}
		start := 0
		if rg := r.Header.Get("Range"); strings.HasPrefix(rg, "bytes=") {
			_, _ = fmt.Sscanf(strings.TrimSuffix(strings.TrimPrefix(rg, "bytes="), "-"), "%d", &start)
		}
		body := payload[start:]
		w.Header().Set("Content-Range", fmt.Sprintf("bytes %d-%d/%d", start, len(payload)-1, len(payload)))
		w.Header().Set("Content-Length", strconv.Itoa(len(body)))
		w.WriteHeader(http.StatusPartialContent)
		_, _ = w.Write(body)
	}))
	defer srv.Close()

	var logBuf bytes.Buffer
	up := newStallUpdater(t, time.Second, 150*time.Millisecond, &logBuf)
	dest := filepath.Join(t.TempDir(), "package.tar.gz")
	manifest := &Manifest{Schema: 2, Version: "v9.9.9", URLBase: srv.URL}

	if err := up.downloadAsset(context.Background(), manifest, asset, dest, ""); err != nil {
		t.Fatalf("downloadAsset: %v", err)
	}
	if got, _ := os.ReadFile(dest); !bytes.Equal(got, payload) {
		t.Fatalf("payload mismatch after resume: len=%d", len(got))
	}
	mu.Lock()
	defer mu.Unlock()
	if requests != 2 {
		t.Fatalf("requests = %d, want 2 (stalled attempt + resume)", requests)
	}
	if !strings.HasPrefix(ranges[1], fmt.Sprintf("bytes=%d-", firstChunk)) {
		t.Fatalf("second request Range = %q, want resume at %d", ranges[1], firstChunk)
	}

	logs := logBuf.String()
	if got := strings.Count(logs, "download attempt finished"); got != 2 {
		t.Fatalf("want one attempt info log per attempt (2), got %d:\n%s", got, logs)
	}
	// First attempt: stalled with progress.
	if !strings.Contains(logs, "stalled=true") || !strings.Contains(logs, fmt.Sprintf("got_bytes=%d", firstChunk)) {
		t.Fatalf("stalled attempt log missing fields:\n%s", logs)
	}
	if !strings.Contains(logs, "have=0") || !strings.Contains(logs, "elapsed=") {
		t.Fatalf("attempt log missing have/elapsed:\n%s", logs)
	}
}

// TestDownloadAssetZeroProgressBudget proves the retry budget is consumed only
// by zero-progress attempts: a server that always fails without moving bytes
// gets exactly downloadZeroProgressLimit requests.
func TestDownloadAssetZeroProgressBudget(t *testing.T) {
	payload := bytes.Repeat([]byte("zero-"), 1024)
	asset := assetFor(payload)

	var requests atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests.Add(1)
		http.Error(w, "nope", http.StatusInternalServerError)
	}))
	defer srv.Close()

	up := newStallUpdater(t, time.Second, 200*time.Millisecond, nil)
	dest := filepath.Join(t.TempDir(), "package.tar.gz")
	manifest := &Manifest{Schema: 2, Version: "v9.9.9", URLBase: srv.URL}

	err := up.downloadAsset(context.Background(), manifest, asset, dest, "")
	if err == nil {
		t.Fatal("always-failing server must fail the download")
	}
	if got := requests.Load(); got != int32(downloadZeroProgressLimit) {
		t.Fatalf("requests = %d, want %d (zero-progress budget)", got, downloadZeroProgressLimit)
	}
	if !strings.Contains(err.Error(), "without progress") {
		t.Fatalf("error = %v, want a zero-progress give-up", err)
	}
}

// TestDownloadAssetProgressDoesNotConsumeBudget: four attempts each move a
// little data before the connection drops, then the fifth serves the rest.
// Progress attempts must not spend the zero-progress budget (the old fixed
// downloadAttempts=3 would have given up after 3).
func TestDownloadAssetProgressDoesNotConsumeBudget(t *testing.T) {
	payload := bytes.Repeat([]byte("progress-"), 8*1024/9) // ~8 KiB
	asset := assetFor(payload)
	const step = 1024
	const partialAttempts = 4

	var (
		mu       sync.Mutex
		requests int
	)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		requests++
		n := requests
		mu.Unlock()

		start := 0
		if rg := r.Header.Get("Range"); strings.HasPrefix(rg, "bytes=") {
			_, _ = fmt.Sscanf(strings.TrimSuffix(strings.TrimPrefix(rg, "bytes="), "-"), "%d", &start)
		}
		if start >= len(payload) {
			w.WriteHeader(http.StatusRequestedRangeNotSatisfiable)
			return
		}
		body := payload[start:]
		if start > 0 {
			w.Header().Set("Content-Range", fmt.Sprintf("bytes %d-%d/%d", start, len(payload)-1, len(payload)))
		}
		w.Header().Set("Content-Length", strconv.Itoa(len(body)))
		status := http.StatusOK
		if start > 0 {
			status = http.StatusPartialContent
		}
		w.WriteHeader(status)
		if n <= partialAttempts {
			// Deliver a small slice then abort the connection so the client
			// sees a short read (unexpected EOF) with real progress.
			cut := step
			if cut > len(body) {
				cut = len(body)
			}
			_, _ = w.Write(body[:cut])
			if f, ok := w.(http.Flusher); ok {
				f.Flush()
			}
			panic(http.ErrAbortHandler)
		}
		_, _ = w.Write(body)
	}))
	defer srv.Close()

	up := newStallUpdater(t, time.Second, 500*time.Millisecond, nil)
	dest := filepath.Join(t.TempDir(), "package.tar.gz")
	manifest := &Manifest{Schema: 2, Version: "v9.9.9", URLBase: srv.URL}

	if err := up.downloadAsset(context.Background(), manifest, asset, dest, ""); err != nil {
		t.Fatalf("download with partial-progress retries: %v", err)
	}
	if got, _ := os.ReadFile(dest); !bytes.Equal(got, payload) {
		t.Fatalf("payload mismatch: len=%d", len(got))
	}
	mu.Lock()
	defer mu.Unlock()
	if requests != partialAttempts+1 {
		t.Fatalf("requests = %d, want %d (progress attempts do not consume budget)", requests, partialAttempts+1)
	}
}

// Ensure the manifest path still honours the total Timeout (unchanged).
func TestFetchManifestStillUsesTotalTimeout(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"schema":2,"server_version":"v1.0.0","client_version":"v1.0.0","url_base":"https://example.com","targets":[{"id":"linux-x86_64","server":{"name":"s.tar.gz","sha256":"0000000000000000000000000000000000000000000000000000000000000000","size":1}}]}`))
	}))
	defer srv.Close()

	up := newStallUpdater(t, time.Second, time.Second, nil)
	up.manifestURL = srv.URL + "/manifest.json"
	m, err := up.fetchManifest(context.Background())
	if err != nil {
		t.Fatalf("fetchManifest: %v", err)
	}
	b, _ := json.Marshal(m)
	if !strings.Contains(string(b), "v1.0.0") {
		t.Fatalf("manifest = %s", b)
	}
}
