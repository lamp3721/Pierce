package api

import (
	"strings"

	"pierce/pierced/internal/store"
	"pierce/pierced/internal/supervisor"
)

// UserDTO is the authenticated user representation.
type UserDTO struct {
	Username string `json:"username"`
}

// TunnelStatsDTO is the runtime part of a Tunnel.
type TunnelStatsDTO struct {
	RxBytes       int64   `json:"rx_bytes"`
	TxBytes       int64   `json:"tx_bytes"`
	Requests      int64   `json:"requests"`
	Errors        int64   `json:"errors"`
	Busy          int64   `json:"busy"`
	ActiveStreams int64   `json:"active_streams"`
	Online        bool    `json:"online"`
	Error         string  `json:"error"`
	ReuseHits     int64   `json:"reuse_hits"`
	ReuseMisses   int64   `json:"reuse_misses"`
	SpliceConns   int64   `json:"splice_conns"`
	CopyConns     int64   `json:"copy_conns"`
	Waiters       int64   `json:"waiters"`
	WaitMsMax     float64 `json:"wait_ms_max"`
	WaitTimeouts  int64   `json:"wait_timeouts"`
	StarveEvents  int64   `json:"starve_events"`
	Starved       bool    `json:"starved"`
}

// TunnelDTO matches the contract Tunnel type: one record per row, either a
// domain route (domains + upstream + optional tls_upstream) or a port
// mapping. There is no side/backend/cert concept.
type TunnelDTO struct {
	ID          string   `json:"id"`
	Name        string   `json:"name"`
	ClientID    string   `json:"client_id"`
	Kind        string   `json:"kind"`
	Domains     []string `json:"domains"`
	Upstream    string   `json:"upstream,omitempty"`
	TLSUpstream string   `json:"tls_upstream,omitempty"`
	// UpstreamMax is the optional per-tunnel L7 upstream concurrency quota;
	// omitted means the data plane global default.
	UpstreamMax *int            `json:"upstream_max,omitempty"`
	BindPort    *int            `json:"bind_port,omitempty"`
	BindAddr    string          `json:"bind_addr,omitempty"`
	Proto       string          `json:"proto,omitempty"`
	CreatedAt   int64           `json:"created_at"`
	UpdatedAt   int64           `json:"updated_at"`
	Stats       *TunnelStatsDTO `json:"stats,omitempty"`
	// PortErrors is set on tunnel write responses only when the data plane
	// reported bind failures in the apply ack (tunnel name -> reason).
	PortErrors map[string]string `json:"port_errors,omitempty"`
}

// ClientDTO matches the contract Client type. The token is never included.
type ClientDTO struct {
	ID             string  `json:"id"`
	Name           string  `json:"name"`
	Online         bool    `json:"online"`
	RemoteAddr     string  `json:"remote_addr"`
	ConnectedAt    *int64  `json:"connected_at"`
	WorkConns      int     `json:"work_conns"`
	IdleConns      int     `json:"idle_conns"`
	ReadyConns     int     `json:"ready_conns"`
	ReuseConns     int     `json:"reuse_conns"`
	BorrowHits     int64   `json:"borrow_hits"`
	BorrowWaits    int64   `json:"borrow_waits"`
	BorrowTimeouts int64   `json:"borrow_timeouts"`
	WaitMsAvg      float64 `json:"wait_ms_avg"`
	WaitMsMax      float64 `json:"wait_ms_max"`
	Version        string  `json:"version"`
	// Deploy/Target are what the client reported about itself; empty for older
	// clients or before the first stats snapshot.
	Deploy    string `json:"deploy"`
	Target    string `json:"target"`
	CreatedAt int64  `json:"created_at"`
	// Server-managed overrides pushed to the client (null = inherit / auto).
	PoolTarget *int  `json:"pool_target"`
	PoolMax    *int  `json:"pool_max"`
	Direct     *bool `json:"direct"`
	// Server-pushed update directive lifecycle (omitted when no record).
	Update *supervisor.ClientUpdateStatus `json:"update,omitempty"`
}

// ServerOverview is the Overview.server object.
type ServerOverview struct {
	UptimeSec      int64      `json:"uptime_sec"`
	Entry          []EntryDTO `json:"entry"`
	Relay          RelayDTO   `json:"relay"`
	Apply          ApplyDTO   `json:"apply"`
	ClientsOnline  int        `json:"clients_online"`
	ClientsTotal   int        `json:"clients_total"`
	TunnelsTotal   int        `json:"tunnels_total"`
	TunnelsEnabled int        `json:"tunnels_enabled"`
	ActiveStreams  int64      `json:"active_streams"`
	// Rejected is the cumulative count of downstream public connections
	// refused because max_public_conns was exhausted (data-plane snapshot).
	Rejected int64 `json:"rejected"`
	RxBps    int64 `json:"rx_bps"`
	TxBps    int64 `json:"tx_bps"`
}

// ApplyDTO is Overview.server.apply: whether the last config push was
// acknowledged by the data plane, plus its trouble spots.
type ApplyDTO struct {
	Ok      bool   `json:"ok"`
	Pending bool   `json:"pending"`
	Error   string `json:"error"`
	// PortErrors maps tunnel name -> bind failure reason; empty when none.
	PortErrors map[string]string `json:"port_errors"`
	At         int64             `json:"at"`
}

// RelayDTO is Overview.server.relay.
type RelayDTO struct {
	SpliceEnabled bool  `json:"splice_enabled"`
	PipeCapacity  int   `json:"pipe_capacity"`
	SpliceConns   int64 `json:"splice_conns"`
	CopyConns     int64 `json:"copy_conns"`
}

// EntryDTO is one entry listener state in Overview.server.entry. Role is
// "tunnel" (Pierce clients only) or "public" (browser/public traffic, both
// HTTP and HTTPS on the same port).
type EntryDTO struct {
	Addr      string `json:"addr"`
	Role      string `json:"role"`
	Listening bool   `json:"listening"`
	Error     string `json:"error"`
}

// Totals is the Overview.totals object.
type Totals struct {
	RxBytes  int64 `json:"rx_bytes"`
	TxBytes  int64 `json:"tx_bytes"`
	Requests int64 `json:"requests"`
	Errors   int64 `json:"errors"`
}

// Overview is the payload of GET /api/overview and the SSE stats event.
type Overview struct {
	Server  ServerOverview           `json:"server"`
	Totals  Totals                   `json:"totals"`
	Series  []supervisor.SeriesPoint `json:"series"`
	Tunnels []TunnelDTO              `json:"tunnels"`
}

func (s *Server) tunnelDTO(t store.Tunnel, stats map[string]supervisor.TunnelStats) TunnelDTO {
	domains := []string{}
	if t.Domain != nil {
		domains = append(domains, t.Domain.Domains...)
	}
	st := mergedTunnelStats(t, stats)
	dto := TunnelDTO{
		ID:        t.ID,
		Name:      t.Name,
		ClientID:  t.ClientID,
		Kind:      t.Kind,
		Domains:   domains,
		CreatedAt: t.CreatedAt,
		UpdatedAt: t.UpdatedAt,
		Stats: &TunnelStatsDTO{
			RxBytes:       st.RxBytes,
			TxBytes:       st.TxBytes,
			Requests:      st.Requests,
			Errors:        st.Errors,
			Busy:          st.Busy,
			ActiveStreams: st.ActiveStreams,
			Online:        st.Online,
			Error:         st.Error,
			ReuseHits:     st.ReuseHits,
			ReuseMisses:   st.ReuseMisses,
			SpliceConns:   st.SpliceConns,
			CopyConns:     st.CopyConns,
			Waiters:       st.Waiters,
			WaitMsMax:     st.WaitMsMax,
			WaitTimeouts:  st.WaitTimeouts,
			StarveEvents:  st.StarveEvents,
			Starved:       st.Starved,
		},
	}
	if t.IsPort() {
		if t.BindPort != nil {
			v := *t.BindPort
			dto.BindPort = &v
		}
		dto.BindAddr = t.BindAddr
		dto.Proto = effectiveProto(t)
		dto.Upstream = t.Upstream
		return dto
	}
	if t.Domain != nil {
		dto.Upstream = t.Domain.Upstream
		dto.TLSUpstream = t.Domain.TLSUpstream
		dto.UpstreamMax = t.Domain.UpstreamMax
	}
	return dto
}

// mergedTunnelStats returns the data-plane stats for the tunnel. There is one
// line entry per domain route now, named exactly like the tunnel.
func mergedTunnelStats(t store.Tunnel, stats map[string]supervisor.TunnelStats) supervisor.TunnelStats {
	return stats[t.Name]
}

// effectiveProto reports the tunnel's transport protocol. Only kind=port is
// protocol-aware; an unset proto means tcp.
func effectiveProto(t store.Tunnel) string {
	if !t.IsPort() {
		return ""
	}
	if strings.TrimSpace(t.Proto) == "" {
		return "tcp"
	}
	return t.Proto
}

// mergePortErrorNames returns a copy of the apply's port error map. Line entry
// names are now the tunnel names themselves, so no suffix folding is needed.
func mergePortErrorNames(in map[string]string) map[string]string {
	out := make(map[string]string, len(in))
	for name, msg := range in {
		out[name] = msg
	}
	return out
}

func clientDTO(c store.Client, stats map[string]supervisor.ClientStats, update *supervisor.ClientUpdateStatus) ClientDTO {
	st, ok := stats[c.ID]
	dto := ClientDTO{
		ID:         c.ID,
		Name:       c.Name,
		Online:     ok && st.Online,
		CreatedAt:  c.CreatedAt,
		PoolTarget: c.PoolTarget,
		PoolMax:    c.PoolMax,
		Direct:     c.Direct,
		Update:     update,
	}
	if dto.Online {
		dto.RemoteAddr = st.RemoteAddr
		dto.WorkConns = st.WorkConns
		dto.IdleConns = st.IdleConns
		dto.ReadyConns = st.ReadyConns
		dto.ReuseConns = st.ReuseConns
		dto.BorrowHits = st.BorrowHits
		dto.BorrowWaits = st.BorrowWaits
		dto.BorrowTimeouts = st.BorrowTimeouts
		dto.WaitMsAvg = st.WaitMsAvg
		dto.WaitMsMax = st.WaitMsMax
		dto.Version = st.Version
		dto.Deploy = st.Deploy
		dto.Target = st.Target
		if st.ConnectedAt > 0 {
			v := st.ConnectedAt
			dto.ConnectedAt = &v
		}
	}
	return dto
}
