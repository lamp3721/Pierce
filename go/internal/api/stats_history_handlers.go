package api

import (
	"net/http"
	"strconv"
	"strings"
	"time"

	"pierce/pierced/internal/statshistory"
)

// statsHistoryBucket is one UTC hour of aggregated counter deltas.
type statsHistoryBucket struct {
	Hour     string `json:"hour"`
	Rx       int64  `json:"rx"`
	Tx       int64  `json:"tx"`
	Requests int64  `json:"requests"`
	Errors   int64  `json:"errors"`
	Busy     int64  `json:"busy"`
}

// handleStatsHistory handles GET /api/stats/history?hours=24|168|720&tunnel=.
// It reads the data plane's append-only stats history and aggregates deltas
// into hourly buckets. Missing/corrupt files and lines are skipped.
func (s *Server) handleStatsHistory(w http.ResponseWriter, r *http.Request) {
	hours := 24
	if raw := strings.TrimSpace(r.URL.Query().Get("hours")); raw != "" {
		n, err := strconv.Atoi(raw)
		if err != nil || (n != 24 && n != 168 && n != 720) {
			writeError(w, http.StatusBadRequest, "invalid_request", "hours must be one of 24, 168, 720")
			return
		}
		hours = n
	}
	tunnel := strings.TrimSpace(r.URL.Query().Get("tunnel"))
	dataDir := ""
	if s.cfg != nil {
		dataDir = s.cfg.DataDir
	}
	h := statshistory.Read(dataDir, time.Now(), hours, tunnel)

	convert := func(in []statshistory.HourBucket) []statsHistoryBucket {
		out := make([]statsHistoryBucket, 0, len(in))
		for _, b := range in {
			out = append(out, statsHistoryBucket{
				Hour:     b.Hour.UTC().Format(time.RFC3339),
				Rx:       b.Rx,
				Tx:       b.Tx,
				Requests: b.Requests,
				Errors:   b.Errors,
				Busy:     b.Busy,
			})
		}
		return out
	}
	out := struct {
		Buckets []statsHistoryBucket            `json:"buckets"`
		Tunnels map[string][]statsHistoryBucket `json:"tunnels"`
	}{
		Buckets: convert(h.Buckets),
		Tunnels: make(map[string][]statsHistoryBucket, len(h.Tunnels)),
	}
	for name, series := range h.Tunnels {
		out.Tunnels[name] = convert(series)
	}
	writeJSON(w, http.StatusOK, out)
}
