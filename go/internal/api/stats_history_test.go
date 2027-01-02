package api_test

import (
	"encoding/json"
	"fmt"
	"net/http"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestStatsHistoryEndpoint(t *testing.T) {
	e := newTestEnv(t)
	token := e.login("admin", "admin123")

	now := time.Now().UTC()
	dir := filepath.Join(e.cfg.DataDir, "stats-history")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatalf("mkdir: %v", err)
	}
	name := "stats-" + now.Format("20060102") + ".jsonl"
	body := fmt.Sprintf(
		"{\"ts\":%d,\"tunnels\":{\"web1\":{\"rx\":50,\"tx\":0,\"req\":1,\"err\":0,\"busy\":0}},\"srv\":{\"rejected\":0,\"borrow_timeouts\":0,\"conns\":1}}\n"+
			"{\"ts\":%d,\"tunnels\":{\"web1\":{\"rx\":100,\"tx\":0,\"req\":3,\"err\":0,\"busy\":0}},\"srv\":{\"rejected\":0,\"borrow_timeouts\":0,\"conns\":1}}\n"+
			"not-json\n",
		now.Add(-2*time.Minute).Unix(), now.Add(-time.Minute).Unix())
	if err := os.WriteFile(filepath.Join(dir, name), []byte(body), 0o644); err != nil {
		t.Fatalf("write history: %v", err)
	}

	// Unauthenticated -> 401.
	resp, _ := e.do(http.MethodGet, "/api/stats/history", nil, "")
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("unauth history: status %d", resp.StatusCode)
	}

	resp, raw := e.do(http.MethodGet, "/api/stats/history", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("history: status %d body %s", resp.StatusCode, raw)
	}
	var out struct {
		Buckets []struct {
			Hour     string `json:"hour"`
			Rx       int64  `json:"rx"`
			Requests int64  `json:"requests"`
		} `json:"buckets"`
		Tunnels map[string][]struct {
			Rx int64 `json:"rx"`
		} `json:"tunnels"`
	}
	if err := json.Unmarshal(raw, &out); err != nil {
		t.Fatalf("decode: %v body %s", err, raw)
	}
	if len(out.Buckets) != 25 {
		t.Fatalf("default buckets = %d, want 25", len(out.Buckets))
	}
	wantHour := now.Truncate(time.Hour).Format(time.RFC3339)
	found := false
	for _, b := range out.Buckets {
		if b.Hour == wantHour {
			found = true
			if b.Rx != 50 || b.Requests != 2 {
				t.Fatalf("current bucket = %+v, want rx=50 requests=2", b)
			}
		}
	}
	if !found {
		t.Fatalf("current hour bucket %s missing: %s", wantHour, raw)
	}
	if len(out.Tunnels["web1"]) != 25 {
		t.Fatalf("tunnel series = %d, want 25", len(out.Tunnels["web1"]))
	}

	// tunnel filter keeps only that tunnel.
	resp, raw = e.do(http.MethodGet, "/api/stats/history?hours=24&tunnel=web1", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("filtered history: status %d body %s", resp.StatusCode, raw)
	}
	if err := json.Unmarshal(raw, &out); err != nil {
		t.Fatalf("decode filtered: %v", err)
	}
	if len(out.Tunnels) != 1 || out.Tunnels["web1"] == nil {
		t.Fatalf("filtered tunnels = %+v", out.Tunnels)
	}

	// 168h is allowed; other values are rejected.
	resp, raw = e.do(http.MethodGet, "/api/stats/history?hours=168", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("168h history: status %d body %s", resp.StatusCode, raw)
	}
	for _, bad := range []string{"25", "0", "-1", "week"} {
		resp, raw = e.do(http.MethodGet, "/api/stats/history?hours="+bad, nil, token)
		if resp.StatusCode != http.StatusBadRequest {
			t.Fatalf("hours=%s: status %d body %s", bad, resp.StatusCode, raw)
		}
	}
}
