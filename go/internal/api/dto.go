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
	RxBytes       int64  `json:"rx_bytes"`
	TxBytes       int64  `json:"tx_bytes"`
	Requests      int64  `json:"requests"`
	Errors        int64  `json:"errors"`
	ActiveStreams int64  `json:"active_streams"`
	Online        bool   `json:"online"`
	Error         string `json:"error"`
	ReuseHits     int64  `json:"reuse_hits"`
	ReuseMisses   int64  `json:"reuse_misses"`
	SpliceConns   int64  `json:"splice_conns"`
	CopyConns     int64  `json:"copy_conns"`
}

// TunnelDTO matches the contract Tunnel type.
type TunnelDTO struct {
	ID         string          `json:"id"`
	Name       string          `json:"name"`
	ClientID   string          `json:"client_id"`
	Mode       string          `json:"mode"`
	Proto      string          `json:"proto,omitempty"`
	BindPort   *int            `json:"bind_port"`
	BindAddr   string          `json:"bind_addr,omitempty"`
	Domains    []string        `json:"domains"`
	PathPrefix string          `json:"path_prefix"`
	Local      string          `json:"local"`
	Enabled    bool            `json:"enabled"`
	CreatedAt  int64           `json:"created_at"`
	UpdatedAt  int64           `json:"updated_at"`
	Stats      *TunnelStatsDTO `json:"stats,omitempty"`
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
	CreatedAt      int64   `json:"created_at"`
	// Server-managed overrides pushed to the client (null = inherit / auto).
	PoolTarget *int  `json:"pool_target"`
	PoolMax    *int  `json:"pool_max"`
	Direct     *bool `json:"direct"`
	// Server-pushed update directive lifecycle (omitted when no record).
	Update *supervisor.ClientUpdateStatus `json:"update,omitempty"`
}

// CertDTO matches the contract Cert type (PEMs are never returned).
type CertDTO struct {
	ID        string `json:"id"`
	Domain    string `json:"domain"`
	NotAfter  *int64 `json:"not_after"`
	CreatedAt int64  `json:"created_at"`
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
	RxBps          int64      `json:"rx_bps"`
	TxBps          int64      `json:"tx_bps"`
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
// "tunnel" (Pierce clients only) or "public" (browser/public traffic only).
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

func tunnelDTO(t store.Tunnel, stats map[string]supervisor.TunnelStats) TunnelDTO {
	domains := make([]string, len(t.Domains))
	copy(domains, t.Domains)
	st, ok := stats[t.Name]
	if !ok {
		st = supervisor.TunnelStats{}
	}
	var bindPort *int
	if t.BindPort != nil {
		v := *t.BindPort
		bindPort = &v
	}
	return TunnelDTO{
		ID:         t.ID,
		Name:       t.Name,
		ClientID:   t.ClientID,
		Mode:       t.Mode,
		Proto:      effectiveProto(t),
		BindPort:   bindPort,
		BindAddr:   t.BindAddr,
		Domains:    domains,
		PathPrefix: t.PathPrefix,
		Local:      t.Local,
		Enabled:    t.Enabled,
		CreatedAt:  t.CreatedAt,
		UpdatedAt:  t.UpdatedAt,
		Stats: &TunnelStatsDTO{
			RxBytes:       st.RxBytes,
			TxBytes:       st.TxBytes,
			Requests:      st.Requests,
			Errors:        st.Errors,
			ActiveStreams: st.ActiveStreams,
			Online:        st.Online && t.Enabled,
			Error:         st.Error,
			ReuseHits:     st.ReuseHits,
			ReuseMisses:   st.ReuseMisses,
			SpliceConns:   st.SpliceConns,
			CopyConns:     st.CopyConns,
		},
	}
}

// effectiveProto reports the tunnel's transport protocol. Only mode=port is
// protocol-aware; an unset proto means tcp (backward compatible).
func effectiveProto(t store.Tunnel) string {
	if t.Mode != "port" {
		return ""
	}
	if strings.TrimSpace(t.Proto) == "" {
		return "tcp"
	}
	return t.Proto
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
		if st.ConnectedAt > 0 {
			v := st.ConnectedAt
			dto.ConnectedAt = &v
		}
	}
	return dto
}

func certDTO(c store.Cert) CertDTO {
	return CertDTO{ID: c.ID, Domain: c.Domain, NotAfter: c.NotAfter, CreatedAt: c.CreatedAt}
}
