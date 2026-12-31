package api

import (
	"net/http"

	"pierce/pierced/internal/supervisor"
)

func (s *Server) buildOverview() (Overview, error) {
	state := s.supervisorState()
	stats := state.Stats
	rs, rsErr := s.effectiveSettings()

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
		if rsErr == nil {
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

	ingressEnabled := true
	if rsErr == nil {
		ingressEnabled = rs.IngressEnabled
	} else if s.cfg != nil {
		ingressEnabled = s.cfg.IngressEnabled
	}
	ingress := IngressDTO{
		Enabled: ingressEnabled,
		HTTP: IngressListenerDTO{
			Addr:      stats.Ingress.HTTP.Addr,
			Listening: stats.Ingress.HTTP.Listening,
			Error:     stats.Ingress.HTTP.Error,
		},
		HTTPS: IngressListenerDTO{
			Addr:      stats.Ingress.HTTPS.Addr,
			Listening: stats.Ingress.HTTPS.Listening,
			Error:     stats.Ingress.HTTPS.Error,
		},
	}

	series := state.Series
	if series == nil {
		series = make([]supervisor.SeriesPoint, 0)
	}

	return Overview{
		Server: ServerOverview{
			UptimeSec:     stats.UptimeSec,
			GatewayListen: gatewayListen,
			TunnelListen:  tunnelListen,
			Relay: RelayDTO{
				SpliceEnabled: stats.Relay.SpliceEnabled,
				PipeCapacity:  stats.Relay.PipeCapacity,
				SpliceConns:   stats.Relay.SpliceConns,
				CopyConns:     stats.Relay.CopyConns,
			},
			Ingress:        ingress,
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
