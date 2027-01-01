package api

import (
	"net/http"

	"pierce/pierced/internal/supervisor"
)

// overviewEntries resolves Overview.server.entry. While the data plane is
// connected its snapshot wins (it knows which addresses actually bound); when
// it is offline the configured lists are reported with listening=false.
func (s *Server) overviewEntries(state supervisor.State) []EntryDTO {
	if state.Connected && len(state.Stats.Entry) > 0 {
		entries := make([]EntryDTO, 0, len(state.Stats.Entry))
		for _, e := range state.Stats.Entry {
			entries = append(entries, EntryDTO{Addr: e.Addr, Role: e.Role, Listening: e.Listening, Error: e.Error})
		}
		return entries
	}
	return s.configuredEntries()
}

// applyDTO renders the last apply outcome. port_errors is always an object so
// clients never have to null-check it.
func applyDTO(st supervisor.ApplyStatus) ApplyDTO {
	portErrors := make(map[string]string, len(st.PortErrors))
	for name, msg := range st.PortErrors {
		portErrors[name] = msg
	}
	return ApplyDTO{
		Ok:         st.Ok,
		Pending:    st.Pending,
		Error:      st.Error,
		PortErrors: portErrors,
		At:         st.At,
	}
}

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

	series := state.Series
	if series == nil {
		series = make([]supervisor.SeriesPoint, 0)
	}

	return Overview{
		Server: ServerOverview{
			UptimeSec: stats.UptimeSec,
			Entry:     s.overviewEntries(state),
			Relay: RelayDTO{
				SpliceEnabled: stats.Relay.SpliceEnabled,
				PipeCapacity:  stats.Relay.PipeCapacity,
				SpliceConns:   stats.Relay.SpliceConns,
				CopyConns:     stats.Relay.CopyConns,
			},
			Apply:          applyDTO(state.Apply),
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
