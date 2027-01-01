//! Configuration and stats types shared with the Go control plane (§3).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub fn default_gateway_listen() -> String {
    "0.0.0.0:8443".to_string()
}

pub fn default_tunnel_listen() -> String {
    "0.0.0.0:7000".to_string()
}

/// Ingress entry for plain HTTP (domain routing by Host). Empty disables it.
pub fn default_ingress_http_listen() -> String {
    "0.0.0.0:80".to_string()
}

/// Ingress entry for HTTPS (domain routing by SNI). Empty disables it.
pub fn default_ingress_https_listen() -> String {
    "0.0.0.0:443".to_string()
}

pub fn default_heartbeat_sec() -> u64 {
    15
}

fn default_true() -> bool {
    true
}

/// `{"cert_file":"...","key_file":"..."}`
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CertFiles {
    pub cert_file: String,
    pub key_file: String,
}

/// `{"domain":"app.example.com","cert_file":"...","key_file":"..."}`
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CertEntry {
    pub domain: String,
    pub cert_file: String,
    pub key_file: String,
}

/// `{"id":"home","token":"..."}`
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientCfg {
    pub id: String,
    #[serde(default)]
    pub token: String,
    /// Per-client override of the idle pool target (None = global).
    #[serde(default)]
    pub pool_target: Option<u32>,
    /// Per-client override of the pool upper bound (None = global).
    #[serde(default)]
    pub pool_max: Option<u32>,
    /// Per-client forced bound-direct mode (None = auto).
    #[serde(default)]
    pub direct: Option<bool>,
    /// Release the console wants this client to run (None = no order).
    #[serde(default)]
    pub update: Option<crate::proto::ClientUpdateDirective>,
}

/// One tunnel in `ServerConfig.tunnels`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TunnelCfg {
    pub name: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default = "default_https")]
    pub mode: String,
    #[serde(default)]
    pub domains: Vec<String>,
    #[serde(default)]
    pub path_prefix: String,
    #[serde(default)]
    pub local: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// `mode=port`: the exclusive public port to bind.
    #[serde(default)]
    pub bind_port: Option<u16>,
    /// `mode=port`: listen address (defaults to 0.0.0.0).
    #[serde(default)]
    pub bind_addr: Option<String>,
}

/// `https` is the default tunnel mode: terminate TLS at the edge (ALPN
/// `http/1.1` only) and pass the decrypted bytes straight through.
fn default_https() -> String {
    "https".to_string()
}

impl TunnelCfg {
    pub fn is_http(&self) -> bool {
        self.mode.eq_ignore_ascii_case("http")
    }

    /// Terminate TLS at the edge, then raw byte passthrough (no HTTP parsing).
    pub fn is_https(&self) -> bool {
        self.mode.eq_ignore_ascii_case("https")
    }

    /// SNI passthrough, end-to-end TLS.
    pub fn is_tcp(&self) -> bool {
        self.mode.eq_ignore_ascii_case("tcp")
    }

    /// Exclusive public port, 1:1 raw forwarding (`bind_port`).
    pub fn is_port(&self) -> bool {
        self.mode.eq_ignore_ascii_case("port")
    }

    pub fn is_valid_mode(&self) -> bool {
        self.is_http() || self.is_https() || self.is_tcp() || self.is_port()
    }

    /// `bind_addr:bind_port` for `mode=port` tunnels.
    pub fn port_addr(&self) -> Option<String> {
        let port = self.bind_port?;
        let addr = self
            .bind_addr
            .clone()
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| "0.0.0.0".to_string());
        Some(format!("{addr}:{port}"))
    }
}

pub fn default_pool_target() -> u32 {
    32
}

pub fn default_pool_low() -> u32 {
    8
}

pub fn default_pool_max() -> u32 {
    128
}

pub fn default_http_idle_per_tunnel() -> u32 {
    32
}

/// The full `ServerConfig` sent by the control plane.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerConfig {
    #[serde(default = "default_gateway_listen")]
    pub gateway_listen: String,
    #[serde(default = "default_tunnel_listen")]
    pub tunnel_listen: String,
    /// Ingress entry for plain HTTP (`:80`). Empty = not bound.
    #[serde(default = "default_ingress_http_listen")]
    pub ingress_http_listen: String,
    /// Ingress entry for HTTPS (`:443`). Empty = not bound.
    #[serde(default = "default_ingress_https_listen")]
    pub ingress_https_listen: String,
    /// Idle work connections a client pre-builds and keeps warm.
    #[serde(default = "default_pool_target")]
    pub pool_target: u32,
    /// Ask for more work connections when the idle pool drops below this.
    #[serde(default = "default_pool_low")]
    pub pool_low: u32,
    /// Upper bound for the client's idle pool.
    #[serde(default = "default_pool_max")]
    pub pool_max: u32,
    /// Attached, keep-alive work connections a http tunnel may keep for reuse.
    #[serde(default = "default_http_idle_per_tunnel")]
    pub http_idle_per_tunnel: u32,
    #[serde(default = "default_heartbeat_sec")]
    pub heartbeat_sec: u64,
    #[serde(default)]
    pub default_cert: Option<CertFiles>,
    #[serde(default)]
    pub certs: Vec<CertEntry>,
    #[serde(default)]
    pub clients: Vec<ClientCfg>,
    #[serde(default)]
    pub tunnels: Vec<TunnelCfg>,
    /// Optional `"10000-20000"` restriction for `mode=port` tunnels.
    #[serde(default)]
    pub port_range: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            gateway_listen: default_gateway_listen(),
            tunnel_listen: default_tunnel_listen(),
            ingress_http_listen: default_ingress_http_listen(),
            ingress_https_listen: default_ingress_https_listen(),
            pool_target: default_pool_target(),
            pool_low: default_pool_low(),
            pool_max: default_pool_max(),
            http_idle_per_tunnel: default_http_idle_per_tunnel(),
            heartbeat_sec: default_heartbeat_sec(),
            default_cert: None,
            certs: Vec::new(),
            clients: Vec::new(),
            tunnels: Vec::new(),
            port_range: None,
        }
    }
}

/// Per-client entry of `StatsSnapshot.clients`.
///
/// The `borrow_*` / `wait_ms_*` fields exist to make pool starvation
/// falsifiable from the API instead of from `strace` (§12 C5).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ClientSnapshot {
    pub online: bool,
    pub remote_addr: String,
    pub connected_at: u64,
    pub work_conns: u32,
    pub idle_conns: u32,
    /// Bound-direct connections already dialed to `local`, waiting to be taken.
    #[serde(default)]
    pub ready_conns: u32,
    /// Attached `mode=http` connections parked for keep-alive reuse.
    #[serde(default)]
    pub reuse_conns: u32,
    /// Borrows that were satisfied without waiting.
    #[serde(default)]
    pub borrow_hits: u64,
    /// Borrows that had to wait for the pool to refill.
    #[serde(default)]
    pub borrow_waits: u64,
    /// Waits that gave up (the caller then fails the browser connection).
    #[serde(default)]
    pub borrow_timeouts: u64,
    #[serde(default)]
    pub wait_ms_avg: f64,
    #[serde(default)]
    pub wait_ms_max: f64,
    pub version: String,
    /// Last self-update report the client pushed over `STATS` (absent when the
    /// client never mentioned one, so the JSON shape is unchanged).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<crate::proto::ClientUpdateReport>,
}

/// Per-tunnel entry of `StatsSnapshot.tunnels`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TunnelSnapshot {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub requests: u64,
    pub errors: u64,
    pub active_streams: u32,
    pub online: bool,
    /// Empty when healthy; e.g. `"bind_failed: address in use"`.
    pub error: String,
    /// `mode=http` upstream connections taken from the reuse pool.
    #[serde(default)]
    pub reuse_hits: u64,
    /// `mode=http` requests that had to borrow a fresh work connection.
    #[serde(default)]
    pub reuse_misses: u64,
    /// Relays on this tunnel that used `splice(2)` / the userspace copy loop.
    #[serde(default)]
    pub splice_conns: u64,
    #[serde(default)]
    pub copy_conns: u64,
}

/// `StatsSnapshot.relay`: which byte-moving primitive the process uses.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelaySnapshot {
    /// True when the kernel gave us a pipe large enough for zero copy.
    pub splice_enabled: bool,
    /// Capacity of a freshly created pipe (`F_GETPIPE_SZ`).
    pub pipe_capacity: u64,
    pub splice_conns: u64,
    pub copy_conns: u64,
}

/// One ingress entry (`:80` plain HTTP / `:443` TLS) as reported in stats.
///
/// `addr` is the address actually in use; empty means the entry is switched
/// off (the control plane turns it off by sending an empty address).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct IngressEntry {
    pub addr: String,
    pub listening: bool,
    pub error: String,
}

/// `StatsSnapshot.ingress`: always present, both entries always serialized.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct IngressSnapshot {
    pub http: IngressEntry,
    pub https: IngressEntry,
}

/// Port part of a `host:port` listen address (`None` when empty/invalid).
pub fn listen_port(addr: &str) -> Option<u16> {
    let addr = addr.trim();
    if addr.is_empty() {
        return None;
    }
    addr.rsplit_once(':')?
        .1
        .parse::<u16>()
        .ok()
        .filter(|p| *p != 0)
}

/// Ports a `mode=port` tunnel may never claim: the gateway port plus every
/// ingress address that is actually switched on. An empty ingress address
/// means "no listener", so its port stays available.
pub fn reserved_ports(cfg: &ServerConfig) -> std::collections::BTreeSet<u16> {
    let mut out = std::collections::BTreeSet::new();
    for addr in [
        cfg.gateway_listen.as_str(),
        cfg.ingress_http_listen.as_str(),
        cfg.ingress_https_listen.as_str(),
    ] {
        if let Some(p) = listen_port(addr) {
            out.insert(p);
        }
    }
    out
}

/// `StatsSnapshot` exactly as defined in §3.
///
/// `Eq` is intentionally not derived: the borrow-wait statistics carry
/// fractional milliseconds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StatsSnapshot {
    pub ts: u64,
    pub uptime_sec: u64,
    pub gateway_listen: String,
    pub tunnel_listen: String,
    pub active_streams: u32,
    pub relay: RelaySnapshot,
    pub clients: BTreeMap<String, ClientSnapshot>,
    pub tunnels: BTreeMap<String, TunnelSnapshot>,
    pub ingress: IngressSnapshot,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_contract_server_config() {
        let raw = r#"{
          "gateway_listen": "0.0.0.0:8443",
          "tunnel_listen": "0.0.0.0:7000",
          "heartbeat_sec": 15,
          "default_cert": {"cert_file":"/abs/a.crt","key_file":"/abs/a.key"},
          "certs": [{"domain":"app.example.com","cert_file":"/abs/a.crt","key_file":"/abs/a.key"}],
          "clients": [{"id":"home","token":"ab12"}],
          "tunnels": [
            {"name":"web1","client_id":"home","mode":"http","domains":["app.example.com"],
             "path_prefix":"/","local":"127.0.0.1:8080","enabled":true},
            {"name":"ssh","client_id":"home","mode":"tcp","domains":["ssh.example.com"],
             "path_prefix":"","local":"127.0.0.1:22","enabled":true}
          ]
        }"#;
        let cfg: ServerConfig = serde_json::from_str(raw).unwrap();
        assert_eq!(cfg.gateway_listen, "0.0.0.0:8443");
        assert_eq!(cfg.tunnels.len(), 2);
        assert!(cfg.tunnels[0].is_http());
        assert!(cfg.tunnels[1].is_tcp());
        assert!(cfg.default_cert.is_some());
        assert_eq!(cfg.certs[0].domain, "app.example.com");
    }

    #[test]
    fn mode_defaults_to_https() {
        let t: TunnelCfg = serde_json::from_str(
            r#"{"name":"web","client_id":"home","domains":["a.example.com"],"local":"127.0.0.1:80"}"#,
        )
        .unwrap();
        assert_eq!(t.mode, "https");
        assert!(t.is_https());
        assert!(t.enabled);
        assert!(t.path_prefix.is_empty());
        assert!(t.is_valid_mode());
    }

    #[test]
    fn port_mode_tunnels() {
        let t: TunnelCfg = serde_json::from_str(
            r#"{"name":"nas-ssh","client_id":"home","mode":"port","bind_port":2222,"local":"127.0.0.1:22"}"#,
        )
        .unwrap();
        assert!(t.is_port());
        assert_eq!(t.port_addr().as_deref(), Some("0.0.0.0:2222"));
        let t2: TunnelCfg = serde_json::from_str(
            r#"{"name":"x","mode":"port","bind_port":8443,"bind_addr":"127.0.0.1","local":"127.0.0.1:22"}"#,
        )
        .unwrap();
        assert_eq!(t2.port_addr().as_deref(), Some("127.0.0.1:8443"));
        let cfg: ServerConfig = serde_json::from_str(r#"{"port_range":"10000-20000"}"#).unwrap();
        assert_eq!(cfg.port_range.as_deref(), Some("10000-20000"));
    }

    #[test]
    fn missing_optional_fields_use_defaults() {
        let cfg: ServerConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.gateway_listen, "0.0.0.0:8443");
        assert_eq!(cfg.tunnel_listen, "0.0.0.0:7000");
        assert_eq!(cfg.ingress_http_listen, "0.0.0.0:80");
        assert_eq!(cfg.ingress_https_listen, "0.0.0.0:443");
        assert_eq!(cfg.pool_target, 32);
        assert_eq!(cfg.pool_low, 8);
        assert_eq!(cfg.pool_max, 128);
        assert_eq!(cfg.http_idle_per_tunnel, 32);
        assert_eq!(cfg.heartbeat_sec, 15);
        assert!(cfg.default_cert.is_none());
        assert!(cfg.certs.is_empty());
        assert!(cfg.clients.is_empty());
        assert!(cfg.tunnels.is_empty());
    }

    #[test]
    fn ingress_keys_parse_and_default_independently() {
        let cfg: ServerConfig = serde_json::from_str(
            r#"{"ingress_http_listen":"0.0.0.0:8080","ingress_https_listen":""}"#,
        )
        .unwrap();
        assert_eq!(cfg.ingress_http_listen, "0.0.0.0:8080");
        assert_eq!(cfg.ingress_https_listen, "");
    }

    #[test]
    fn reserved_ports_follow_enabled_ingress_addresses() {
        // Both ingress entries switched off: neither 80 nor 443 is reserved.
        let cfg = ServerConfig {
            ingress_http_listen: String::new(),
            ingress_https_listen: String::new(),
            ..ServerConfig::default()
        };
        let ports = reserved_ports(&cfg);
        assert!(!ports.contains(&80), "{ports:?}");
        assert!(!ports.contains(&443), "{ports:?}");
        assert!(
            ports.contains(&8443),
            "gateway port must stay reserved: {ports:?}"
        );

        // Default config: 80 + 443 + 8443 are all reserved.
        let ports = reserved_ports(&ServerConfig::default());
        assert!(ports.contains(&80), "{ports:?}");
        assert!(ports.contains(&443), "{ports:?}");
        assert!(ports.contains(&8443), "{ports:?}");

        // Only the https ingress switched off: 80 stays, 443 frees up.
        let cfg = ServerConfig {
            ingress_https_listen: String::new(),
            ..ServerConfig::default()
        };
        let ports = reserved_ports(&cfg);
        assert!(ports.contains(&80), "{ports:?}");
        assert!(!ports.contains(&443), "{ports:?}");
    }

    #[test]
    fn listen_port_ignores_empty_and_invalid_addresses() {
        assert_eq!(listen_port("0.0.0.0:80"), Some(80));
        assert_eq!(listen_port(" 127.0.0.1:8443 "), Some(8443));
        assert_eq!(listen_port("[::1]:443"), Some(443));
        assert_eq!(listen_port(""), None);
        assert_eq!(listen_port("   "), None);
        assert_eq!(listen_port("0.0.0.0:0"), None);
        assert_eq!(listen_port("nonsense"), None);
    }

    #[test]
    fn c5_fields_default_when_absent() {
        let raw = r#"{
          "online": true, "remote_addr": "", "connected_at": 0,
          "work_conns": 1, "idle_conns": 0, "version": "0.1.0"
        }"#;
        let c: ClientSnapshot = serde_json::from_str(raw).unwrap();
        assert_eq!(c.borrow_hits, 0);
        assert_eq!(c.wait_ms_max, 0.0);
        let raw = r#"{
          "rx_bytes": 1, "tx_bytes": 2, "requests": 3, "errors": 4,
          "active_streams": 5, "online": true, "error": ""
        }"#;
        let t: TunnelSnapshot = serde_json::from_str(raw).unwrap();
        assert_eq!(t.reuse_hits, 0);
        assert_eq!(t.copy_conns, 0);
    }

    #[test]
    fn stats_snapshot_serializes_with_contract_field_names() {
        let snap = StatsSnapshot {
            ts: 1767225600,
            uptime_sec: 1234,
            gateway_listen: "0.0.0.0:8443".into(),
            tunnel_listen: "0.0.0.0:7000".into(),
            active_streams: 3,
            clients: BTreeMap::from([(
                "home".to_string(),
                ClientSnapshot {
                    online: true,
                    remote_addr: "1.2.3.4:5555".into(),
                    connected_at: 1767225000,
                    work_conns: 4,
                    idle_conns: 3,
                    ready_conns: 2,
                    reuse_conns: 1,
                    borrow_hits: 1280,
                    borrow_waits: 3,
                    borrow_timeouts: 0,
                    wait_ms_avg: 0.8,
                    wait_ms_max: 4.2,
                    version: crate::VERSION.into(),
                    update: None,
                },
            )]),
            tunnels: BTreeMap::from([(
                "web1".to_string(),
                TunnelSnapshot {
                    rx_bytes: 1024,
                    tx_bytes: 2048,
                    requests: 12,
                    errors: 0,
                    active_streams: 1,
                    online: true,
                    error: String::new(),
                    reuse_hits: 199,
                    reuse_misses: 1,
                    splice_conns: 0,
                    copy_conns: 12,
                },
            )]),
            relay: RelaySnapshot {
                splice_enabled: false,
                pipe_capacity: 8192,
                splice_conns: 0,
                copy_conns: 1234,
            },
            ingress: IngressSnapshot {
                http: IngressEntry {
                    addr: "0.0.0.0:80".into(),
                    listening: true,
                    error: String::new(),
                },
                https: IngressEntry {
                    addr: String::new(),
                    listening: false,
                    error: "bind_failed: address in use".into(),
                },
            },
        };
        let v = serde_json::to_value(&snap).unwrap();
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(|s| s.as_str()).collect();
        let mut keys = keys.clone();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "active_streams",
                "clients",
                "gateway_listen",
                "ingress",
                "relay",
                "ts",
                "tunnel_listen",
                "tunnels",
                "uptime_sec"
            ]
        );
        // Shape mirror: ingress.http.addr / listening / error, always present.
        assert_eq!(v["ingress"]["http"]["addr"], "0.0.0.0:80");
        assert_eq!(v["ingress"]["http"]["listening"], true);
        assert_eq!(v["ingress"]["http"]["error"], "");
        assert_eq!(v["ingress"]["https"]["addr"], "");
        assert_eq!(v["ingress"]["https"]["listening"], false);
        assert_eq!(
            v["ingress"]["https"]["error"],
            "bind_failed: address in use"
        );
        assert_eq!(v["ingress"]["http"].as_object().unwrap().len(), 3);
        let c = &v["clients"]["home"];
        assert_eq!(c["online"], true);
        assert_eq!(c["remote_addr"], "1.2.3.4:5555");
        assert_eq!(c["connected_at"], 1767225000u64);
        assert_eq!(c["work_conns"], 4);
        assert_eq!(c["idle_conns"], 3);
        assert_eq!(c["version"], crate::VERSION);
        assert_eq!(c["ready_conns"], 2);
        assert_eq!(c["reuse_conns"], 1);
        assert_eq!(c["borrow_hits"], 1280);
        assert_eq!(c["borrow_waits"], 3);
        assert_eq!(c["borrow_timeouts"], 0);
        assert_eq!(c["wait_ms_avg"], 0.8);
        assert_eq!(c["wait_ms_max"], 4.2);
        assert_eq!(c.as_object().unwrap().len(), 13);
        let r = &v["relay"];
        assert_eq!(r["splice_enabled"], false);
        assert_eq!(r["pipe_capacity"], 8192);
        assert_eq!(r["splice_conns"], 0);
        assert_eq!(r["copy_conns"], 1234);
        assert_eq!(r.as_object().unwrap().len(), 4);
        let t = &v["tunnels"]["web1"];
        assert_eq!(t["rx_bytes"], 1024);
        assert_eq!(t["tx_bytes"], 2048);
        assert_eq!(t["requests"], 12);
        assert_eq!(t["errors"], 0);
        assert_eq!(t["active_streams"], 1);
        assert_eq!(t["online"], true);
        assert_eq!(t["error"], "");
        assert_eq!(t["reuse_hits"], 199);
        assert_eq!(t["reuse_misses"], 1);
        assert_eq!(t["splice_conns"], 0);
        assert_eq!(t["copy_conns"], 12);
        assert_eq!(t.as_object().unwrap().len(), 11);
    }
}
