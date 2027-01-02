// Package supervisor supervises the rust data plane process and talks to it
// over the unix-socket NDJSON control protocol (docs/contracts.md §3).
package supervisor

// ServerConfig is the full configuration pushed with the `apply` op.
//
// TunnelListen only accepts Pierce clients (plaintext frames or TLS with ALPN
// pierce/1); PublicListen is the single browser/public entry list. Each public
// entry accepts both HTTP and HTTPS by first-byte sniff, so there is no typed
// plaintext/TLS split.
type ServerConfig struct {
	TunnelListen []string `json:"tunnel_listen"`
	PublicListen []string `json:"public_listen"`
	PoolTarget   int      `json:"pool_target"`
	PoolMax      int      `json:"pool_max"`
	ReuseMax     int      `json:"reuse_max"`
	PortRange    string   `json:"port_range"`
	HeartbeatSec int      `json:"heartbeat_sec"`
	// AllowPlainToken tells the data plane whether to keep accepting the v1
	// HELLO shape (clear-text token). Default true for old clients.
	AllowPlainToken bool         `json:"allow_plain_token"`
	Clients         []ClientCred `json:"clients"`
	Tunnels         []TunnelCfg  `json:"tunnels"`
}

// ClientUpdateDirective is the server-pushed client update instruction sent in
// ServerConfig.clients[].update (contracts.md §3).
type ClientUpdateDirective struct {
	Version    string `json:"version"`
	URL        string `json:"url"`
	SHA256     string `json:"sha256"`
	Size       int64  `json:"size"`
	TimeoutSec int    `json:"timeout_sec"`
}

// ClientUpdateReport is the client self-update state reported via STATS and
// surfaced in StatsSnapshot.clients[].update (contracts.md §1.1).
type ClientUpdateReport struct {
	State         string `json:"state"`
	TargetVersion string `json:"target_version,omitempty"`
	Error         string `json:"error,omitempty"`
}

// ClientUpdateStatus is the control-plane update state exposed in
// GET /api/clients as Client.update (contracts.md §4).
type ClientUpdateStatus struct {
	State         string `json:"state"`
	TargetVersion string `json:"target_version"`
	Error         string `json:"error"`
	RequestedAt   int64  `json:"requested_at"`
	UpdatedAt     int64  `json:"updated_at"`
}

// ClientCred is a tunnel client credential.
type ClientCred struct {
	ID         string                 `json:"id"`
	Token      string                 `json:"token"`
	PoolTarget *int                   `json:"pool_target,omitempty"`
	PoolMax    *int                   `json:"pool_max,omitempty"`
	Direct     *bool                  `json:"direct,omitempty"`
	Update     *ClientUpdateDirective `json:"update,omitempty"`
}

// TunnelCfg is one routing entry pushed to the data plane. kind=domain carries
// the routed host names, the plaintext upstream (with optional path routes) and
// the optional TLS passthrough upstream; kind=port is a single exclusive port
// mapping. The data plane never decrypts business TLS.
type TunnelCfg struct {
	Kind string `json:"kind"`
	Name string `json:"name"`
	// Tunnel is the legacy line-route name (same value as Name).
	Tunnel   string `json:"tunnel,omitempty"`
	ClientID string `json:"client_id"`

	Domains []string `json:"domains,omitempty"`
	// Local is the plaintext upstream (domain) or the passthrough target (port).
	Local string `json:"local"`
	// TLSUpstream, when set on a domain, is where matching SNI traffic is passed
	// through without decryption.
	TLSUpstream string `json:"tls_upstream,omitempty"`
	// UpstreamMax optionally overrides the per-tunnel L7 upstream concurrency
	// quota. Zero/absent means the data plane uses its global default.
	UpstreamMax *int `json:"upstream_max,omitempty"`

	BindPort *int   `json:"bind_port,omitempty"`
	BindAddr string `json:"bind_addr,omitempty"`
	Proto    string `json:"proto,omitempty"`
}

// EntryStatus is one entry listener's runtime state. Role is "tunnel" or
// "public" and tells which contract the address follows.
type EntryStatus struct {
	Addr      string `json:"addr"`
	Role      string `json:"role"`
	Listening bool   `json:"listening"`
	Error     string `json:"error"`
}

// StatsSnapshot matches the control-protocol stats payload.
type StatsSnapshot struct {
	Ts            int64         `json:"ts"`
	UptimeSec     int64         `json:"uptime_sec"`
	Entry         []EntryStatus `json:"entry"`
	Relay         RelayStats    `json:"relay"`
	ActiveStreams int64         `json:"active_streams"`
	// Rejected counts downstream public connections refused because
	// max_public_conns was exhausted (Rust StatsSnapshot.rejected).
	Rejected int64                  `json:"rejected"`
	Clients  map[string]ClientStats `json:"clients"`
	Tunnels  map[string]TunnelStats `json:"tunnels"`
}

// RelayStats is the data-plane relay/splice runtime state.
type RelayStats struct {
	SpliceEnabled bool  `json:"splice_enabled"`
	PipeCapacity  int   `json:"pipe_capacity"`
	SpliceConns   int64 `json:"splice_conns"`
	CopyConns     int64 `json:"copy_conns"`
}

// ClientStats is per-client runtime information.
type ClientStats struct {
	Online         bool    `json:"online"`
	RemoteAddr     string  `json:"remote_addr"`
	ConnectedAt    int64   `json:"connected_at"`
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
	// Deploy is the client's deployment shape: "container" or "bare" (empty
	// when an older client does not report it).
	Deploy string `json:"deploy"`
	// Target is the client's own release target id (e.g. linux-x86_64); empty
	// when an older client does not report it.
	Target string              `json:"target"`
	Update *ClientUpdateReport `json:"update,omitempty"`
}

// TunnelStats is per-tunnel runtime information.
type TunnelStats struct {
	RxBytes  int64 `json:"rx_bytes"`
	TxBytes  int64 `json:"tx_bytes"`
	Requests int64 `json:"requests"`
	Errors   int64 `json:"errors"`
	// Busy counts requests answered with 503 because the per-tunnel upstream
	// quota stayed exhausted (Rust TunnelSnapshot.busy); separate from Errors.
	Busy          int64  `json:"busy"`
	ActiveStreams int64  `json:"active_streams"`
	Online        bool   `json:"online"`
	Error         string `json:"error"`
	ReuseHits     int64  `json:"reuse_hits"`
	ReuseMisses   int64  `json:"reuse_misses"`
	SpliceConns   int64  `json:"splice_conns"`
	CopyConns     int64  `json:"copy_conns"`
	// Connection-pool starvation detection (older data planes omit them).
	Waiters      int64   `json:"waiters"`
	WaitMsMax    float64 `json:"wait_ms_max"`
	WaitTimeouts int64   `json:"wait_timeouts"`
	StarveEvents int64   `json:"starve_events"`
	Starved      bool    `json:"starved"`
}

// SeriesPoint is one 2-second sample for the overview chart.
type SeriesPoint struct {
	T     int64 `json:"t"`
	RxBps int64 `json:"rx_bps"`
	TxBps int64 `json:"tx_bps"`
	Reqs  int64 `json:"reqs"`
}

// ApplyStatus is the last apply outcome surfaced as Overview.server.apply
// (contracts.md §4).
type ApplyStatus struct {
	// Ok is true when the last apply was acknowledged (or none happened yet).
	Ok bool
	// Pending is true while the persisted config has not been acknowledged by
	// the data plane; the next connection replays it.
	Pending bool
	// Error is empty when the last apply succeeded.
	Error string
	// PortErrors maps tunnel name -> bind failure reported by the data plane.
	PortErrors map[string]string
	// At is the unix time of the last apply attempt (0 = never).
	At int64
}

// State is an immutable view of supervisor runtime data.
type State struct {
	Stats     StatsSnapshot
	RxBps     int64
	TxBps     int64
	Series    []SeriesPoint
	Connected bool
	Apply     ApplyStatus
}

// ConfigProvider builds the complete ServerConfig from persisted state.
type ConfigProvider func() (ServerConfig, error)
