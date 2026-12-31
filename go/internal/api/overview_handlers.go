package api

import (
	"net/http"

	"pierce/pierced/internal/supervisor"
)

func (s *Server) buildOverview() (Overview, error) {
	state := s.supervisorState()
	stats := state.Stats

	clients, err := s.store.ListClients()
	if err != nil {
		return Overview{}, err
	}
	tunnels, err := s.store.ListTunnels()
	if err != nil {
		return Overview{}, err
	}

	var totals Totals
	for _, ts := range stats.Tunnels {
		totals.RxBytes += ts.RxBytes
		totals.TxBytes += ts.TxBytes
		totals.Requests += ts.Requests
		totals.Errors += ts.Errors
	}

	clientsOnline := 0
	for _, c := range clients {
		if cs, ok := stats.Clients[c.ID]; ok && cs.Online {
			clientsOnline++
		}
	}

	tunnelDTOs := make([]TunnelDTO, 0, len(tunnels))
	tunnelsEnabled := 0
	for _, t := range tunnels {
		if t.Enabled {
			tunnelsEnabled++
		}
		tunnelDTOs = append(tunnelDTOs, tunnelDTO(t, stats.Tunnels))
	}

	gatewayListen := stats.GatewayListen
	tunnelListen := stats.TunnelListen
	if !state.Connected || gatewayListen == "" || tunnelListen == "" {
		if rs, err := s.effectiveSettings(); err == nil {
			if !state.Connected || gatewayListen == "" {
				gatewayListen = rs.GatewayListen
			}
			if !state.Connected || tunnelListen == "" {
				tunnelListen = rs.TunnelListen
			}
		} else if s.cfg != nil {
			if gatewayListen == "" {
				gatewayListen = s.cfg.GatewayListen
			}
			if tunnelListen == "" {
				tunnelListen = s.cfg.TunnelListen
			}
		}
	}

	series := state.Series
	if series == nil {
		series = make([]supervisor.SeriesPoint, 0)
	}

	return Overview{
		Server: ServerOverview{
			UptimeSec:      stats.UptimeSec,
			GatewayListen:  gatewayListen,
			TunnelListen:   tunnelListen,
			ClientsOnline:  clientsOnline,
			ClientsTotal:   len(clients),
			TunnelsTotal:   len(tunnels),
			TunnelsEnabled: tunnelsEnabled,
			ActiveStreams:  stats.ActiveStreams,
			RxBps:          state.RxBps,
			TxBps:          state.TxBps,
		},
		Totals:  totals,
		Series:  series,
		Tunnels: tunnelDTOs,
	}, nil
}

func (s *Server) handleOverview(w http.ResponseWriter, _ *http.Request) {
	ov, err := s.buildOverview()
	if err != nil {
		s.log.Error("build overview failed", "err", err)
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to build overview")
		return
	}
	writeJSON(w, http.StatusOK, ov)
}
