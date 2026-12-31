//! Configuration and stats types shared with the Go control plane (§3).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub fn default_gateway_listen() -> String {
    "0.0.0.0:8443".to_string()
}

pub fn default_tunnel_listen() -> String {
    "0.0.0.0:7000".to_string()
}

/// Vhost entry for plain HTTP (domain routing by Host). Empty disables it.
pub fn default_vhost_http_listen() -> String {
    "0.0.0.0:80".to_string()
}

/// Vhost entry for HTTPS (domain routing by SNI). Empty disables it.
pub fn default_vhost_https_listen() -> String {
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
    /// Domain-routing entry for plain HTTP (`:80`). Empty = disabled.
    #[serde(default = "default_vhost_http_listen")]
    pub vhost_http_listen: String,
    /// Domain-routing entry for HTTPS (`:443`). Empty = disabled.
    #[serde(default = "default_vhost_https_listen")]
    pub vhost_https_listen: String,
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
            vhost_http_listen: default_vhost_http_listen(),
            vhost_https_listen: default_vhost_https_listen(),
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
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientSnapshot {
    pub online: bool,
    pub remote_addr: String,
    pub connected_at: u64,
    pub work_conns: u32,
    pub idle_conns: u32,
    pub version: String,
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
}

/// `StatsSnapshot` exactly as defined in §3.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatsSnapshot {
    pub ts: u64,
    pub uptime_sec: u64,
    pub gateway_listen: String,
    pub tunnel_listen: String,
    pub active_streams: u32,
    pub clients: BTreeMap<String, ClientSnapshot>,
    pub tunnels: BTreeMap<String, TunnelSnapshot>,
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
                    version: "0.1.0".into(),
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
                },
            )]),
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
                "ts",
                "tunnel_listen",
                "tunnels",
                "uptime_sec"
            ]
        );
        let c = &v["clients"]["home"];
        assert_eq!(c["online"], true);
        assert_eq!(c["remote_addr"], "1.2.3.4:5555");
        assert_eq!(c["connected_at"], 1767225000u64);
        assert_eq!(c["work_conns"], 4);
        assert_eq!(c["idle_conns"], 3);
        assert_eq!(c["version"], "0.1.0");
        let t = &v["tunnels"]["web1"];
        assert_eq!(t["rx_bytes"], 1024);
        assert_eq!(t["tx_bytes"], 2048);
        assert_eq!(t["requests"], 12);
        assert_eq!(t["errors"], 0);
        assert_eq!(t["active_streams"], 1);
        assert_eq!(t["online"], true);
        assert_eq!(t["error"], "");
    }
}
