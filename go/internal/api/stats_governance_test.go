package api_test

import (
	"encoding/json"
	"net/http"
	"testing"

	"pierce/pierced/internal/supervisor"
)

func TestOverviewExposesRejectedAndBusy(t *testing.T) {
	sup := &fakeSupervisor{state: supervisor.State{
		Series: []supervisor.SeriesPoint{},
		Stats: supervisor.StatsSnapshot{
			Rejected: 42,
			Tunnels: map[string]supervisor.TunnelStats{
				"nas":       {Busy: 2, Online: true},
				"nas#https": {Busy: 3, Online: true},
				"ssh":       {Busy: 7, Online: true},
			},
		},
	}}
	e := newTestEnvWith(t, nil, withSupervisor(sup))
	token := e.login("admin", "admin123")

	mustCreateSite(t, e, token, siteBodyFull("nas", "home", []string{"nas.example.com"},
		map[string]any{"upstream": "127.0.0.1:80"},
		map[string]any{"upstream": "127.0.0.1:443", "backend": "tls"}))
	mustCreateSite(t, e, token, siteBody("quiet", "home",
		[]string{"quiet.example.com"}, "127.0.0.1:8080", "", ""))
	if resp, body := e.do(http.MethodPost, "/api/tunnels", portBody("ssh", "home", 2222, "127.0.0.1:22"), token); resp.StatusCode != http.StatusCreated {
		t.Fatalf("create port tunnel: status %d body %s", resp.StatusCode, body)
	}

	resp, body := e.do(http.MethodGet, "/api/overview", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("overview: status %d body %s", resp.StatusCode, body)
	}
	var ov struct {
		Server struct {
			Rejected int64 `json:"rejected"`
		} `json:"server"`
		Tunnels []struct {
			Name  string `json:"name"`
			Stats struct {
				Busy int64 `json:"busy"`
			} `json:"stats"`
		} `json:"tunnels"`
	}
	if err := json.Unmarshal(body, &ov); err != nil {
		t.Fatalf("decode overview: %v body %s", err, body)
	}
	if ov.Server.Rejected != 42 {
		t.Fatalf("server.rejected = %d, want 42: %s", ov.Server.Rejected, body)
	}
	busy := map[string]int64{}
	for _, tn := range ov.Tunnels {
		busy[tn.Name] = tn.Stats.Busy
	}
	if busy["nas"] != 5 {
		t.Fatalf("site nas busy = %d, want 2+3 merged from #https side: %s", busy["nas"], body)
	}
	if busy["ssh"] != 7 {
		t.Fatalf("port ssh busy = %d, want 7", busy["ssh"])
	}
	if busy["quiet"] != 0 {
		t.Fatalf("tunnel without counters must report busy=0, got %d", busy["quiet"])
	}
}

func TestOverviewGovernanceCountersDefaultToZero(t *testing.T) {
	// A stats snapshot from an older data plane has neither field.
	e := newTestEnvWith(t, nil, withSupervisor(&fakeSupervisor{state: supervisor.State{Series: []supervisor.SeriesPoint{}}}))
	token := e.login("admin", "admin123")
	mustCreateSite(t, e, token, siteBody("nas", "home", []string{"nas.example.com"}, "127.0.0.1:8080", "", ""))

	resp, body := e.do(http.MethodGet, "/api/overview", nil, token)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("overview: status %d body %s", resp.StatusCode, body)
	}
	var ov struct {
		Server struct {
			Rejected int64 `json:"rejected"`
		} `json:"server"`
		Tunnels []struct {
			Stats map[string]any `json:"stats"`
		} `json:"tunnels"`
	}
	if err := json.Unmarshal(body, &ov); err != nil {
		t.Fatalf("decode overview: %v body %s", err, body)
	}
	if ov.Server.Rejected != 0 || len(ov.Tunnels) != 1 || ov.Tunnels[0].Stats["busy"] != float64(0) {
		t.Fatalf("defaults = rejected %d, stats %v body %s", ov.Server.Rejected, ov.Tunnels, body)
	}
}
