// Package statshistory reads the data plane's append-only stats history
// (<data_dir>/stats-history/stats-YYYYMMDD.jsonl) and aggregates per-hour
// deltas for GET /api/stats/history. The data plane writes cumulative counters
// once a minute; deletions/resets are handled by clamping deltas to >= 0.
package statshistory

import (
	"bufio"
	"context"
	"encoding/json"
	"log/slog"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"
)

const (
	dirName  = "stats-history"
	filePref = "stats-"
	fileExt  = ".jsonl"
	keepDays = 30
)

// HourBucket is one UTC hour of aggregated deltas.
type HourBucket struct {
	Hour     time.Time
	Rx       int64
	Tx       int64
	Requests int64
	Errors   int64
	Busy     int64
}

// History is the aggregated result: totals across tunnels plus per-tunnel
// series. Every series is aligned to the same hour buckets.
type History struct {
	Buckets []HourBucket
	Tunnels map[string][]HourBucket
}

type lineCounters struct {
	Rx   int64 `json:"rx"`
	Tx   int64 `json:"tx"`
	Req  int64 `json:"req"`
	Err  int64 `json:"err"`
	Busy int64 `json:"busy"`
}

type historyLine struct {
	TS      int64                   `json:"ts"`
	Tunnels map[string]lineCounters `json:"tunnels"`
	Srv     map[string]any          `json:"srv"`
}

// Read aggregates the history for the last hours hours. now is injected for
// tests. A non-empty tunnel filter limits the result to that tunnel. Missing or
// malformed files/lines are skipped quietly.
func Read(dataDir string, now time.Time, hours int, tunnel string) History {
	now = now.UTC()
	if hours <= 0 {
		hours = 24
	}
	start := now.Add(-time.Duration(hours) * time.Hour)
	startHour := start.Truncate(time.Hour)
	endHour := now.Truncate(time.Hour)
	count := int(endHour.Sub(startHour)/time.Hour) + 1
	if count < 1 {
		count = 1
	}

	buckets := make([]HourBucket, count)
	for i := range buckets {
		buckets[i].Hour = startHour.Add(time.Duration(i) * time.Hour)
	}
	series := make(map[string][]HourBucket)
	ensureSeries := func(name string) []HourBucket {
		if s, ok := series[name]; ok {
			return s
		}
		s := make([]HourBucket, count)
		for i := range s {
			s[i].Hour = startHour.Add(time.Duration(i) * time.Hour)
		}
		series[name] = s
		return s
	}
	indexOf := func(t time.Time) (int, bool) {
		if t.Before(startHour) || t.After(endHour.Add(time.Hour-time.Nanosecond)) {
			return 0, false
		}
		i := int(t.Sub(startHour) / time.Hour)
		if i < 0 || i >= count {
			return 0, false
		}
		return i, true
	}

	prev := make(map[string]lineCounters)
	for _, path := range dayFiles(dataDir, startHour, endHour) {
		f, err := os.Open(path)
		if err != nil {
			continue
		}
		sc := bufio.NewScanner(f)
		sc.Buffer(make([]byte, 64*1024), 4<<20)
		for sc.Scan() {
			raw := strings.TrimSpace(sc.Text())
			if raw == "" {
				continue
			}
			var ln historyLine
			if json.Unmarshal([]byte(raw), &ln) != nil || ln.TS <= 0 {
				continue
			}
			ts := time.Unix(ln.TS, 0).UTC()
			for name, cur := range ln.Tunnels {
				delta := cur
				if p, ok := prev[name]; ok {
					delta = diffCounters(cur, p)
				} else {
					delta = lineCounters{} // first sample has no predecessor
				}
				prev[name] = cur

				i, ok := indexOf(ts)
				if !ok {
					continue
				}
				if tunnel != "" && name != tunnel {
					continue
				}
				buckets[i].Rx += delta.Rx
				buckets[i].Tx += delta.Tx
				buckets[i].Requests += delta.Req
				buckets[i].Errors += delta.Err
				buckets[i].Busy += delta.Busy

				s := ensureSeries(name)
				s[i].Rx += delta.Rx
				s[i].Tx += delta.Tx
				s[i].Requests += delta.Req
				s[i].Errors += delta.Err
				s[i].Busy += delta.Busy
			}
		}
		_ = f.Close()
	}

	if tunnel != "" {
		// Keep the requested tunnel visible even when it has no samples.
		ensureSeries(tunnel)
	} else {
		// Drop series that never appeared in the window.
		for name, s := range series {
			empty := true
			for _, b := range s {
				if b.Rx|b.Tx|b.Requests|b.Errors|b.Busy != 0 {
					empty = false
					break
				}
			}
			if empty {
				delete(series, name)
			}
		}
	}
	return History{Buckets: buckets, Tunnels: series}
}

// diffCounters returns cur-prev with every field clamped to >= 0 (a decrease
// means the tunnel was recreated/reset).
func diffCounters(cur, prev lineCounters) lineCounters {
	clamp := func(a, b int64) int64 {
		d := a - b
		if d < 0 {
			return 0
		}
		return d
	}
	return lineCounters{
		Rx:   clamp(cur.Rx, prev.Rx),
		Tx:   clamp(cur.Tx, prev.Tx),
		Req:  clamp(cur.Req, prev.Req),
		Err:  clamp(cur.Err, prev.Err),
		Busy: clamp(cur.Busy, prev.Busy),
	}
}

// dayFiles lists the day files covering [startHour, endHour]. It includes the
// previous day so the first in-window delta can use its predecessor sample.
func dayFiles(dataDir string, startHour, endHour time.Time) []string {
	dir := filepath.Join(dataDir, dirName)
	startDay := startHour.AddDate(0, 0, -1)
	endDay := endHour
	entries, err := os.ReadDir(dir)
	if err != nil {
		return nil
	}
	paths := make([]string, 0, 8)
	for _, e := range entries {
		if e.IsDir() {
			continue
		}
		day, ok := parseDayFile(e.Name())
		if !ok {
			continue
		}
		if day.Before(startDay) || day.After(endDay) {
			continue
		}
		paths = append(paths, filepath.Join(dir, e.Name()))
	}
	sort.Strings(paths)
	return paths
}

func parseDayFile(name string) (time.Time, bool) {
	if !strings.HasPrefix(name, filePref) || !strings.HasSuffix(name, fileExt) {
		return time.Time{}, false
	}
	raw := strings.TrimSuffix(strings.TrimPrefix(name, filePref), fileExt)
	day, err := time.Parse("20060102", raw)
	if err != nil {
		return time.Time{}, false
	}
	return day.UTC(), true
}

// Cleanup removes stats-*.jsonl files older than keepDays (by filename date).
// It is idempotent and returns how many files were removed.
func Cleanup(dataDir string, now time.Time) int {
	dir := filepath.Join(dataDir, dirName)
	entries, err := os.ReadDir(dir)
	if err != nil {
		return 0
	}
	cutoff := now.UTC().AddDate(0, 0, -keepDays).Truncate(24 * time.Hour)
	removed := 0
	for _, e := range entries {
		if e.IsDir() {
			continue
		}
		day, ok := parseDayFile(e.Name())
		if !ok || !day.Before(cutoff) {
			continue
		}
		if err := os.Remove(filepath.Join(dir, e.Name())); err == nil {
			removed++
		}
	}
	return removed
}

// StartCleaner runs Cleanup immediately and then every 24h until ctx is done.
func StartCleaner(ctx context.Context, dataDir string, log *slog.Logger) {
	if strings.TrimSpace(dataDir) == "" {
		return
	}
	if log == nil {
		log = slog.Default()
	}
	clean := func() {
		if n := Cleanup(dataDir, time.Now()); n > 0 {
			log.Info("removed expired stats history files", "count", n)
		}
	}
	clean()
	ticker := time.NewTicker(24 * time.Hour)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			clean()
		}
	}
}
