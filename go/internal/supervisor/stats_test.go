package supervisor

import (
	"encoding/json"
	"testing"
)

func TestStatsSnapshotParsesGovernanceCounters(t *testing.T) {
	raw := `{
		"ts": 1, "uptime_sec": 2, "entry": [], "active_streams": 1,
		"rejected": 17,
		"clients": {},
		"tunnels": {
			"nas": {"rx_bytes": 10, "tx_bytes": 20, "requests": 3, "errors": 1, "busy": 5, "online": true},
			"ssh": {"rx_bytes": 0, "tx_bytes": 0, "requests": 0, "errors": 0, "online": true}
		}
	}`
	var snap StatsSnapshot
	if err := json.Unmarshal([]byte(raw), &snap); err != nil {
		t.Fatalf("unmarshal stats snapshot: %v", err)
	}
	if snap.Rejected != 17 {
		t.Fatalf("rejected = %d, want 17", snap.Rejected)
	}
	if got := snap.Tunnels["nas"].Busy; got != 5 {
		t.Fatalf("nas.busy = %d, want 5", got)
	}
	if got := snap.Tunnels["ssh"].Busy; got != 0 {
		t.Fatalf("missing busy must default to 0, got %d", got)
	}

	// A snapshot without the new fields (older data plane) decodes as zero.
	var old StatsSnapshot
	if err := json.Unmarshal([]byte(`{"ts":1,"tunnels":{"nas":{"requests":2}}}`), &old); err != nil {
		t.Fatalf("unmarshal legacy snapshot: %v", err)
	}
	if old.Rejected != 0 || old.Tunnels["nas"].Busy != 0 || old.Tunnels["nas"].Requests != 2 {
		t.Fatalf("legacy snapshot = %+v", old)
	}
}
