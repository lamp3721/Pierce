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
	Busy          int64  `json:"busy"`
	ActiveStreams int64  `json:"active_streams"`
	Online        bool   `json:"online"`
	Error         string `json:"error"`
	ReuseHits     int64  `json:"reuse_hits"`
	ReuseMisses   int64  `json:"reuse_misses"`
	SpliceConns   int64  `json:"splice_conns"`
	CopyConns     int64  `json:"copy_conns"`
}

// TunnelPathDTO is one L7 path route of a site (spec-v3 §2.1).
type TunnelPathDTO struct {
	Prefix   string `json:"prefix"`
	Upstream string `json:"upstream"`
}

// SiteHTTPDTO is a site's plaintext entry.
type SiteHTTPDTO struct {
	Upstream string          `json:"upstream"`
	Ports    []int           `json:"ports,omitempty"`
	Paths    []TunnelPathDTO `json:"paths,omitempty"`
	// Backend is the outbound protocol: plain (default) or tls.
	Backend   string `json:"backend"`
	TLSVerify *bool  `json:"tls_verify,omitempty"`
	TLSSNI    string `json:"tls_sni,omitempty"`
}

// SiteHTTPSDTO is a site's TLS entry.
type SiteHTTPSDTO struct {
	Upstream string          `json:"upstream"`
	Backend  string          `json:"backend"`
	Ports    []int           `json:"ports,omitempty"`
	Paths    []TunnelPathDTO `json:"paths,omitempty"`
}

// TunnelDTO matches the contract Tunnel type: one exposed unit per row, either
// a site (domains + http/https blocks) or a port mapping. Line entries such as
// "<name>#https" are merged back into the site before rendering.
type TunnelDTO struct {
	ID        string          `json:"id"`
	Name      string          `json:"name"`
	ClientID  string          `json:"client_id"`
	Kind      string          `json:"kind"`
	Enabled   bool            `json:"enabled"`
	Domains   []string        `json:"domains"`
	HTTP      *SiteHTTPDTO    `json:"http,omitempty"`
	HTTPS     *SiteHTTPSDTO   `json:"https,omitempty"`
	BindPort  *int            `json:"bind_port,omitempty"`
	BindAddr  string          `json:"bind_addr,omitempty"`
	Proto     string          `json:"proto,omitempty"`
	Upstream  string          `json:"upstream,omitempty"`
	CreatedAt int64           `json:"created_at"`
	UpdatedAt int64           `json:"updated_at"`
	Stats     *TunnelStatsDTO `json:"stats,omitempty"`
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
	domains := make([]string, len(t.Domains))
	copy(domains, t.Domains)
	st := mergedTunnelStats(t, stats)
	if t.IsSite() && t.HTTPS != nil && t.HTTPS.Backend == store.HTTPSBackendPlain && st.Error == "" {
		if missing := s.missingCertDomain(t); missing != "" {
			st.Error = "缺少 " + missing + " 的托管证书（https.backend=plain），TLS 入口未生效"
		}
	}
	dto := TunnelDTO{
		ID:        t.ID,
		Name:      t.Name,
		ClientID:  t.ClientID,
		Kind:      t.Kind,
		Enabled:   t.Enabled,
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
			Online:        st.Online && t.Enabled,
			Error:         st.Error,
			ReuseHits:     st.ReuseHits,
			ReuseMisses:   st.ReuseMisses,
			SpliceConns:   st.SpliceConns,
			CopyConns:     st.CopyConns,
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
	if t.HTTP != nil {
		verify := t.HTTP.VerifyOutboundTLS()
		h := &SiteHTTPDTO{
			Upstream:  t.HTTP.Upstream,
			Ports:     copyInts(t.HTTP.Ports),
			Backend:   t.HTTP.EffectiveBackend(),
			TLSVerify: &verify,
			TLSSNI:    t.HTTP.TLSSNI,
		}
		for _, p := range t.HTTP.Paths {
			h.Paths = append(h.Paths, TunnelPathDTO{Prefix: p.Prefix, Upstream: p.Upstream})
		}
		dto.HTTP = h
	}
	if t.HTTPS != nil {
		h := &SiteHTTPSDTO{
			Upstream: t.HTTPS.Upstream,
			Backend:  t.HTTPS.EffectiveBackend(),
			Ports:    copyInts(t.HTTPS.Ports),
		}
		for _, p := range t.HTTPS.Paths {
			h.Paths = append(h.Paths, TunnelPathDTO{Prefix: p.Prefix, Upstream: p.Upstream})
		}
		dto.HTTPS = h
	}
	return dto
}

// mergedTunnelStats folds the site's line-route stats back into one site row.
// The data plane reports "<name>" (plaintext side) and "<name>#https" (TLS
// side); the console must never see the suffix.
func mergedTunnelStats(t store.Tunnel, stats map[string]supervisor.TunnelStats) supervisor.TunnelStats {
	out := stats[t.Name]
	if !t.IsSite() {
		return out
	}
	https := stats[t.Name+store.TunnelHTTPSSuffix]
	out.RxBytes += https.RxBytes
	out.TxBytes += https.TxBytes
	out.Requests += https.Requests
	out.Errors += https.Errors
	out.Busy += https.Busy
	out.ActiveStreams += https.ActiveStreams
	out.ReuseHits += https.ReuseHits
	out.ReuseMisses += https.ReuseMisses
	out.SpliceConns += https.SpliceConns
	out.CopyConns += https.CopyConns
	out.Online = out.Online || https.Online
	switch {
	case out.Error == "":
		out.Error = https.Error
	case https.Error != "" && https.Error != out.Error:
		out.Error += "; " + https.Error
	}
	return out
}

// missingCertDomain returns the first site domain (or wildcard form) that has
// no managed certificate, when https.backend=plain needs one. Empty means every
// domain is covered (or a "*" default certificate exists).
func (s *Server) missingCertDomain(t store.Tunnel) string {
	if s.store == nil {
		return ""
	}
	certs, err := s.store.ListCerts()
	if err != nil {
		return ""
	}
	covered := make(map[string]struct{}, len(certs))
	for _, c := range certs {
		if norm := store.NormalizeTunnelDomain(c.Domain); norm != "" {
			covered[norm] = struct{}{}
		}
	}
	if _, ok := covered["*"]; ok {
		return ""
	}
	for _, d := range t.Domains {
		host := store.NormalizeTunnelDomain(d)
		if host == "" {
			continue
		}
		if _, ok := covered[host]; ok {
			continue
		}
		if i := strings.Index(host, "."); i > 0 {
			if _, ok := covered["*"+host[i:]]; ok {
				continue
			}
		}
		return host
	}
	return ""
}

func copyInts(in []int) []int {
	if len(in) == 0 {
		return nil
	}
	out := make([]int, len(in))
	copy(out, in)
	return out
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

// mergePortErrorNames folds "<name>#https" port errors into the site name so
// apply status never leaks the line-entry suffix.
func mergePortErrorNames(in map[string]string) map[string]string {
	if len(in) == 0 {
		return map[string]string{}
	}
	out := make(map[string]string, len(in))
	for name, msg := range in {
		base := strings.TrimSuffix(name, store.TunnelHTTPSSuffix)
		if prev, ok := out[base]; ok && prev != "" {
			continue
		}
		out[base] = msg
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
