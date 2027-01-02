package statshistory

import (
	"os"
	"path/filepath"
	"testing"
	"time"
)

func writeLines(t *testing.T, dataDir, name string, lines ...string) {
	t.Helper()
	dir := filepath.Join(dataDir, dirName)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatalf("mkdir: %v", err)
	}
	body := ""
	for _, l := range lines {
		body += l + "\n"
	}
	if err := os.WriteFile(filepath.Join(dir, name), []byte(body), 0o644); err != nil {
		t.Fatalf("write %s: %v", name, err)
	}
}

func line(ts int64, tunnel string, rx, tx, req, errs, busy int64) string {
	return `{"ts":` + itoa(ts) + `,"tunnels":{"` + tunnel + `":{"rx":` + itoa(rx) +
		`,"tx":` + itoa(tx) + `,"req":` + itoa(req) + `,"err":` + itoa(errs) +
		`,"busy":` + itoa(busy) + `}},"srv":{"rejected":0,"borrow_timeouts":0,"conns":1}}`
}

func itoa(n int64) string {
	if n == 0 {
		return "0"
	}
	neg := n < 0
	if neg {
		n = -n
	}
	var b [20]byte
	i := len(b)
	for n > 0 {
		i--
		b[i] = byte('0' + n%10)
		n /= 10
	}
	if neg {
		i--
		b[i] = '-'
	}
	return string(b[i:])
}

func findBucket(t *testing.T, buckets []HourBucket, hour string) HourBucket {
	t.Helper()
	for _, b := range buckets {
		if b.Hour.Format(time.RFC3339) == hour {
			return b
		}
	}
	t.Fatalf("bucket %s not found in %d buckets", hour, len(buckets))
	return HourBucket{}
}

func TestReadAggregatesDeltasAndResets(t *testing.T) {
	dataDir := t.TempDir()
	now := time.Date(2027, 1, 3, 12, 30, 0, 0, time.UTC)
	// Previous sample before the 24h window (still in the same day file).
	writeLines(t, dataDir, "stats-20270102.jsonl",
		line(time.Date(2027, 1, 2, 11, 59, 0, 0, time.UTC).Unix(), "a", 100, 1000, 0, 0, 0),
		line(time.Date(2027, 1, 2, 12, 10, 0, 0, time.UTC).Unix(), "a", 150, 1000, 10, 1, 0),
		`{"ts":123,"tunnels":`+"not-json", // corrupt line must be skipped
		line(time.Date(2027, 1, 2, 12, 40, 0, 0, time.UTC).Unix(), "a", 150, 1000, 10, 1, 0),
		line(time.Date(2027, 1, 2, 13, 10, 0, 0, time.UTC).Unix(), "a", 120, 1000, 10, 1, 0), // reset: clamp 0
		line(time.Date(2027, 1, 2, 13, 20, 0, 0, time.UTC).Unix(), "a", 140, 1000, 10, 1, 0),
	)
	writeLines(t, dataDir, "stats-20270103.jsonl",
		line(time.Date(2027, 1, 3, 0, 10, 0, 0, time.UTC).Unix(), "a", 200, 1000, 10, 1, 0),
	)
	// A second tunnel: first sample (delta 0) then an increase.
	appendToFile(t, filepath.Join(dataDir, dirName, "stats-20270102.jsonl"),
		line(time.Date(2027, 1, 2, 12, 40, 0, 0, time.UTC).Unix(), "b", 10, 100, 1, 0, 0))
	appendToFile(t, filepath.Join(dataDir, dirName, "stats-20270102.jsonl"),
		line(time.Date(2027, 1, 2, 13, 5, 0, 0, time.UTC).Unix(), "b", 30, 100, 3, 0, 0))

	h := Read(dataDir, now, 24, "")
	if len(h.Buckets) != 25 {
		t.Fatalf("buckets = %d, want 25", len(h.Buckets))
	}
	b12 := findBucket(t, h.Buckets, "2027-01-02T12:00:00Z")
	if b12.Rx != 50 || b12.Requests != 10 || b12.Errors != 1 {
		t.Fatalf("12:00 bucket = %+v, want rx=50 requests=10 errors=1", b12)
	}
	b13 := findBucket(t, h.Buckets, "2027-01-02T13:00:00Z")
	if b13.Rx != 40 {
		t.Fatalf("13:00 bucket = %+v, want rx=40 (a reset +20, b +20)", b13)
	}
	b00 := findBucket(t, h.Buckets, "2027-01-03T00:00:00Z")
	if b00.Rx != 60 {
		t.Fatalf("00:00 bucket = %+v, want rx=60 across files", b00)
	}

	a := h.Tunnels["a"]
	if got := findBucket(t, a, "2027-01-02T12:00:00Z").Rx; got != 50 {
		t.Fatalf("tunnel a 12:00 rx = %d", got)
	}
	if got := findBucket(t, a, "2027-01-03T00:00:00Z").Rx; got != 60 {
		t.Fatalf("tunnel a 00:00 rx = %d", got)
	}
	b := h.Tunnels["b"]
	if got := findBucket(t, b, "2027-01-02T12:00:00Z").Rx; got != 0 {
		t.Fatalf("tunnel b first sample delta = %d, want 0", got)
	}
	if got := findBucket(t, b, "2027-01-02T13:00:00Z").Rx; got != 20 {
		t.Fatalf("tunnel b 13:00 rx = %d, want 20", got)
	}

	// tunnel filter keeps only that series and its totals.
	filtered := Read(dataDir, now, 24, "a")
	if len(filtered.Tunnels) != 1 || filtered.Tunnels["a"] == nil {
		t.Fatalf("filtered tunnels = %+v", filtered.Tunnels)
	}
	if got := findBucket(t, filtered.Buckets, "2027-01-02T12:00:00Z").Rx; got != 50 {
		t.Fatalf("filtered 12:00 rx = %d, want 50", got)
	}
}

func appendToFile(t *testing.T, path, line string) {
	t.Helper()
	f, err := os.OpenFile(path, os.O_APPEND|os.O_WRONLY, 0o644)
	if err != nil {
		t.Fatalf("open append: %v", err)
	}
	if _, err := f.WriteString(line + "\n"); err != nil {
		t.Fatalf("append: %v", err)
	}
	if err := f.Close(); err != nil {
		t.Fatalf("close append: %v", err)
	}
}

func TestReadMissingDirIsEmpty(t *testing.T) {
	h := Read(t.TempDir(), time.Now(), 24, "")
	if len(h.Buckets) != 25 {
		t.Fatalf("buckets = %d, want 25 zero-filled", len(h.Buckets))
	}
	if len(h.Tunnels) != 0 {
		t.Fatalf("tunnels = %+v, want empty", h.Tunnels)
	}
}

func TestCleanupRemovesExpiredOnly(t *testing.T) {
	dataDir := t.TempDir()
	writeLines(t, dataDir, "stats-20261201.jsonl", "")
	writeLines(t, dataDir, "stats-20261205.jsonl", "")
	writeLines(t, dataDir, "stats-20270103.jsonl", "")
	writeLines(t, dataDir, "notes.txt", "")

	now := time.Date(2027, 1, 3, 12, 0, 0, 0, time.UTC)
	if n := Cleanup(dataDir, now); n != 1 {
		t.Fatalf("removed = %d, want 1", n)
	}
	if _, err := os.Stat(filepath.Join(dataDir, dirName, "stats-20261201.jsonl")); !os.IsNotExist(err) {
		t.Fatalf("expired file must be removed, err=%v", err)
	}
	for _, keep := range []string{"stats-20261205.jsonl", "stats-20270103.jsonl", "notes.txt"} {
		if _, err := os.Stat(filepath.Join(dataDir, dirName, keep)); err != nil {
			t.Fatalf("%s should be kept: %v", keep, err)
		}
	}
	// Idempotent.
	if n := Cleanup(dataDir, now); n != 0 {
		t.Fatalf("second cleanup removed %d, want 0", n)
	}
}
