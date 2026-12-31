// Package supervisor supervises the rust data plane process and talks to it
// over the unix-socket NDJSON control protocol (docs/contracts.md §3).
package supervisor

// ServerConfig is the full configuration pushed with the `apply` op.
type ServerConfig struct {
	GatewayListen      string       `json:"gateway_listen"`
	TunnelListen       string       `json:"tunnel_listen"`
	IngressHTTPListen  string       `json:"ingress_http_listen"`
	IngressHTTPSListen string       `json:"ingress_https_listen"`
	PoolTarget         int          `json:"pool_target"`
	PoolLow            int          `json:"pool_low"`
	PoolMax            int          `json:"pool_max"`
	HTTPIdlePerTunnel  int          `json:"http_idle_per_tunnel"`
	PortRange          string       `json:"port_range"`
	HeartbeatSec       int          `json:"heartbeat_sec"`
	DefaultCert        *CertConfig  `json:"default_cert"`
	Certs              []CertConfig `json:"certs"`
	Clients            []ClientCred `json:"clients"`
	Tunnels            []TunnelCfg  `json:"tunnels"`
}

// CertConfig points at PEM files on disk.
type CertConfig struct {
	Domain   string `json:"domain,omitempty"`
	CertFile string `json:"cert_file"`
	KeyFile  string `json:"key_file"`
}

// ClientCred is a tunnel client credential.
type ClientCred struct {
	ID         string `json:"id"`
	Token      string `json:"token"`
	PoolTarget *int   `json:"pool_target,omitempty"`
	PoolMax    *int   `json:"pool_max,omitempty"`
	Direct     *bool  `json:"direct,omitempty"`
}

// TunnelCfg describes a tunnel forwarded to the data plane.
type TunnelCfg struct {
	Name       string   `json:"name"`
	ClientID   string   `json:"client_id"`
	Mode       string   `json:"mode"`
	BindPort   *int     `json:"bind_port,omitempty"`
	BindAddr   string   `json:"bind_addr,omitempty"`
	Domains    []string `json:"domains"`
	PathPrefix string   `json:"path_prefix"`
	Local      string   `json:"local"`
	Enabled    bool     `json:"enabled"`
}

// StatsSnapshot matches the control-protocol stats payload.
type StatsSnapshot struct {
	Ts            int64                  `json:"ts"`
	UptimeSec     int64                  `json:"uptime_sec"`
	GatewayListen string                 `json:"gateway_listen"`
	TunnelListen  string                 `json:"tunnel_listen"`
	Relay         RelayStats             `json:"relay"`
	Ingress       IngressStats           `json:"ingress"`
	ActiveStreams int64                  `json:"active_streams"`
	Clients       map[string]ClientStats `json:"clients"`
	Tunnels       map[string]TunnelStats `json:"tunnels"`
}

// RelayStats is the data-plane relay/splice runtime state.
type RelayStats struct {
	SpliceEnabled bool  `json:"splice_enabled"`
	PipeCapacity  int   `json:"pipe_capacity"`
	SpliceConns   int64 `json:"splice_conns"`
	CopyConns     int64 `json:"copy_conns"`
}

// IngressStats is the data-plane ingress (80/443 domain routing) runtime state.
type IngressStats struct {
	HTTP  IngressListenerStats `json:"http"`
	HTTPS IngressListenerStats `json:"https"`
}

// IngressListenerStats is one ingress listener's runtime state.
type IngressListenerStats struct {
	Addr      string `json:"addr"`
	Listening bool   `json:"listening"`
	Error     string `json:"error"`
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
}

// TunnelStats is per-tunnel runtime information.
type TunnelStats struct {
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

// SeriesPoint is one 2-second sample for the overview chart.
type SeriesPoint struct {
	T     int64 `json:"t"`
	RxBps int64 `json:"rx_bps"`
	TxBps int64 `json:"tx_bps"`
	Reqs  int64 `json:"reqs"`
}

// State is an immutable view of supervisor runtime data.
type State struct {
	Stats     StatsSnapshot
	RxBps     int64
	TxBps     int64
	Series    []SeriesPoint
	Connected bool
}

// ConfigProvider builds the complete ServerConfig from persisted state.
type ConfigProvider func() (ServerConfig, error)
