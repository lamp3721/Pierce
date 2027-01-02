//! Configuration and stats types shared with the Go control plane (§3).

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Default client entry address: the tunnel listener accepts only pierce
/// clients (plaintext `0x01` frames or TLS with ALPN `pierce/1`). A single
/// entry by default; the list still allows several tunnel addresses.
pub fn default_tunnel_listen() -> Vec<String> {
    vec!["0.0.0.0:5000".to_string()]
}

/// Default public entry addresses: browser traffic only (both HTTP and HTTPS
/// share these ports; the protocol is sniffed per connection).
pub fn default_public_listen() -> Vec<String> {
    vec!["0.0.0.0:80".to_string(), "0.0.0.0:443".to_string()]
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

/// Transport protocol of a `mode=port` tunnel. TCP by default; `udp` makes
/// the server bind a `UdpSocket` and relay datagrams without connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PortProto {
    #[default]
    Tcp,
    Udp,
}

impl PortProto {
    pub fn as_str(self) -> &'static str {
        match self {
            PortProto::Tcp => "tcp",
            PortProto::Udp => "udp",
        }
    }
}

/// Parse `proto`: optional, case-insensitive `tcp` | `udp`, normalized lower.
fn deserialize_port_proto<'de, D>(deserializer: D) -> Result<Option<PortProto>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    match raw {
        None => Ok(None),
        Some(s) => match s.trim().to_ascii_lowercase().as_str() {
            "tcp" => Ok(Some(PortProto::Tcp)),
            "udp" => Ok(Some(PortProto::Udp)),
            "" => Ok(None),
            other => Err(serde::de::Error::custom(format!(
                "invalid proto {other:?}: expected tcp or udp"
            ))),
        },
    }
}

/// One line-level route entry in `ServerConfig.tunnels` (spec v3 §8.1).
///
/// The control plane expands one console "site" into its 80-side line
/// (`side=http`) and/or 443-side line (`side=https`, named `<site>#https`), so
/// the data plane never has to guess a mode. `kind=port` keeps the v2 exclusive
/// port mapping.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TunnelCfg {
    pub name: String,
    #[serde(default)]
    pub client_id: String,
    /// `site` | `port`. Absent only for legacy (v2 `mode`) input, which
    /// [`ServerConfig::expand_legacy_tunnels`] converts before routing.
    #[serde(default)]
    pub kind: Option<TunnelKind>,
    #[serde(default)]
    pub domains: Vec<String>,
    /// Site only: which public side this line serves.
    #[serde(default)]
    pub side: Option<Side>,
    /// Site `side=https`: `plain` = terminate at the Server side, `tls` = passthrough.
    #[serde(default)]
    pub backend: Option<Backend>,
    /// Local target: `host:port` or `unix:/path` (relative paths resolve
    /// against the client's config directory).
    #[serde(default)]
    pub local: String,
    /// Site `side=http`: longest-prefix L7 split; empty = raw passthrough.
    #[serde(default)]
    pub paths: Vec<PathCfg>,
    /// `side=http backend=tls`: verify the intranet certificate (default true;
    /// `false` accepts any certificate, for lab/self-signed upstreams).
    #[serde(default)]
    pub tls_verify: Option<bool>,
    /// `side=http backend=tls`: SNI override (defaults to the upstream host).
    #[serde(default)]
    pub tls_sni: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// `kind=port`: the exclusive public port to bind.
    #[serde(default)]
    pub bind_port: Option<u16>,
    /// `kind=port`: listen address (defaults to 0.0.0.0).
    #[serde(default)]
    pub bind_addr: Option<String>,
    /// `kind=port` transport: `tcp` (default) or `udp`.
    #[serde(default, deserialize_with = "deserialize_port_proto")]
    pub proto: Option<PortProto>,

    // --- legacy v2 input (expanded before routing; never sent by v3). ---
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mode: String,
    /// Set on lines produced from a legacy v2 `mode`: such a TLS side may use
    /// the default certificate, like v2 did (v3 native requires a managed cert).
    #[serde(skip)]
    pub legacy: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path_prefix: String,
}

/// `site` = domain route (80/443 sides), `port` = exclusive port mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TunnelKind {
    Site,
    Port,
}

/// Which public entry side a site line serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Http,
    Https,
}

/// How the Server side reaches the internal service on the TLS side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    /// Terminate TLS at the Server side with the managed certificate, then plaintext.
    Plain,
    /// Pass the TLS stream through untouched (certificate lives inside).
    Tls,
}

/// One `paths[]` entry: longest matching `prefix` routes to `local`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PathCfg {
    #[serde(default)]
    pub prefix: String,
    pub local: String,
    /// Precomputed reuse-pool key (`tunnel\0local`) filled by the routing
    /// build; never part of the wire/config shape.
    #[serde(skip)]
    pub reuse_key: Arc<str>,
}

impl TunnelCfg {
    pub fn is_port(&self) -> bool {
        matches!(self.kind, Some(TunnelKind::Port))
    }

    pub fn is_site(&self) -> bool {
        matches!(self.kind, Some(TunnelKind::Site))
    }

    pub fn side(&self) -> Option<Side> {
        self.side
    }

    /// TLS-side passthrough (`side=https backend=tls`): never terminate, never
    /// parse HTTP. `side=http backend=tls` is *not* passthrough: it stays an
    /// L7 line that opens a TLS connection to the intranet.
    pub fn backend_tls(&self) -> bool {
        self.side == Some(Side::Https) && matches!(self.backend, Some(Backend::Tls))
    }

    /// `side=http backend=tls`: L7 forwarding re-encrypted to the intranet.
    pub fn outbound_tls(&self) -> bool {
        self.is_site()
            && self.side == Some(Side::Http)
            && matches!(self.backend, Some(Backend::Tls))
    }

    /// Effective `kind=port` transport protocol (`tcp` when unset).
    pub fn port_proto(&self) -> PortProto {
        self.proto.unwrap_or_default()
    }

    /// `kind=port` on UDP (connectionless datagram relay).
    pub fn is_udp_port(&self) -> bool {
        self.is_port() && self.port_proto() == PortProto::Udp
    }

    /// `bind_addr:bind_port` for `kind=port` tunnels.
    pub fn port_addr(&self) -> Option<String> {
        let port = self.bind_port?;
        let addr = self
            .bind_addr
            .clone()
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| "0.0.0.0".to_string());
        Some(format!("{addr}:{port}"))
    }

    /// Target for one request: the longest matching `paths[].local`, else the
    /// entry's own `local`.
    pub fn upstream_for(&self, path: &str) -> String {
        let mut best: Option<&PathCfg> = None;
        for p in &self.paths {
            if !path_matches_prefix(&p.prefix, path) {
                continue;
            }
            if best
                .map(|b| p.prefix.len() > b.prefix.len())
                .unwrap_or(true)
            {
                best = Some(p);
            }
        }
        best.map(|p| p.local.clone())
            .unwrap_or_else(|| self.local.clone())
    }
}

/// `prefix` match on segment boundaries: `/api` matches `/api` and `/api/x`,
/// not `/apifoo`. Empty or `/` matches everything.
fn path_matches_prefix(prefix: &str, path: &str) -> bool {
    if prefix.is_empty() || prefix == "/" {
        return true;
    }
    let p = prefix.trim_end_matches('/');
    path == p || (path.starts_with(p) && path.as_bytes().get(p.len()) == Some(&b'/'))
}

impl ServerConfig {
    /// Convert legacy v2 `mode` tunnels into v3 line entries.
    ///
    /// This is a **transitional input-compatibility shim**, not part of the v3
    /// model:
    /// 1. only old `client.toml`-style configs and the old integration drills
    ///    reach it;
    /// 2. the v3 production path (the control plane expands a site into
    ///    `kind/side/backend` line entries before `apply`) never goes through
    ///    it — for native v3 input this function is a no-op;
    /// 3. it is scheduled for removal in v3.1.
    ///
    /// Idempotent: configs that already carry `kind` are returned unchanged.
    pub fn expand_legacy_tunnels(&mut self) {
        if !self.tunnels.iter().any(|t| t.kind.is_none()) {
            return;
        }
        let mut out: Vec<TunnelCfg> = Vec::with_capacity(self.tunnels.len() * 2);
        for t in std::mem::take(&mut self.tunnels) {
            if t.kind.is_some() {
                out.push(t);
                continue;
            }
            let mode = t.mode.to_ascii_lowercase();
            match mode.as_str() {
                "port" => {
                    let mut n = t;
                    n.kind = Some(TunnelKind::Port);
                    out.push(n);
                }
                // SNI passthrough: one TLS line, no plaintext side.
                "tcp" => {
                    let mut n = t;
                    n.kind = Some(TunnelKind::Site);
                    n.side = Some(Side::Https);
                    n.backend = Some(Backend::Tls);
                    n.paths.clear();
                    out.push(n);
                }
                // v2 `https`/`http` served both plaintext and TLS on the same
                // local: emit both sides. `http` was L7, so it carries a
                // catch-all path (or its path_prefix).
                _ => {
                    let l7 = mode == "http";
                    let prefix = if t.path_prefix.is_empty() {
                        "/".to_string()
                    } else {
                        t.path_prefix.clone()
                    };
                    let paths = if l7 {
                        vec![PathCfg {
                            prefix,
                            local: t.local.clone(),
                            reuse_key: Arc::from(""),
                        }]
                    } else {
                        Vec::new()
                    };
                    let mut http = t.clone();
                    http.kind = Some(TunnelKind::Site);
                    http.side = Some(Side::Http);
                    http.backend = Some(Backend::Plain);
                    http.paths = paths.clone();
                    http.legacy = true;
                    let mut https = t;
                    https.kind = Some(TunnelKind::Site);
                    https.side = Some(Side::Https);
                    https.backend = Some(Backend::Plain);
                    https.paths = paths;
                    https.legacy = true;
                    out.push(http);
                    out.push(https);
                }
            }
        }
        // Same domain with a tcp (passthrough) line and an https/plain line:
        // passthrough wins for the TLS side (spec §4 merge rule).
        let tls_domains: std::collections::HashSet<String> = out
            .iter()
            .filter(|t| t.is_site() && t.backend_tls())
            .flat_map(|t| t.domains.iter().map(|d| d.to_ascii_lowercase()))
            .collect();
        out.retain(|t| {
            !(t.is_site()
                && t.side() == Some(Side::Https)
                && !t.backend_tls()
                && t.domains
                    .iter()
                    .any(|d| tls_domains.contains(&d.to_ascii_lowercase())))
        });
        for t in &mut out {
            t.mode.clear();
            t.path_prefix.clear();
        }
        self.tunnels = out;
    }
}

pub fn default_pool_target() -> u32 {
    32
}

pub fn default_pool_max() -> u32 {
    128
}

pub fn default_reuse_max() -> u32 {
    32
}

/// The full `ServerConfig` sent by the control plane.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ServerConfig {
    /// Client-only entry addresses: accept plaintext `0x01` tunnel frames or
    /// TLS with ALPN `pierce/1`; everything else is disconnected.
    #[serde(default = "default_tunnel_listen")]
    pub tunnel_listen: Vec<String>,
    /// Public entry addresses: browser traffic (both HTTP and HTTPS). The
    /// protocol is sniffed per connection, so one port serves both.
    #[serde(default = "default_public_listen")]
    pub public_listen: Vec<String>,
    /// Idle work connections a client pre-builds and keeps warm.
    #[serde(default = "default_pool_target")]
    pub pool_target: u32,
    /// Upper bound for the client's idle pool.
    #[serde(default = "default_pool_max")]
    pub pool_max: u32,
    /// Attached, keep-alive work connections a http tunnel may keep for reuse.
    #[serde(default = "default_reuse_max")]
    pub reuse_max: u32,
    #[serde(default = "default_heartbeat_sec")]
    pub heartbeat_sec: u64,
    /// Accept v1 `HELLO.token` (plaintext) in addition to v2 HMAC. Default
    /// true for compatibility; a hardened console can turn it off.
    #[serde(default = "default_true")]
    pub allow_plain_token: bool,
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
            tunnel_listen: default_tunnel_listen(),
            public_listen: default_public_listen(),
            pool_target: default_pool_target(),
            pool_max: default_pool_max(),
            reuse_max: default_reuse_max(),
            heartbeat_sec: default_heartbeat_sec(),
            allow_plain_token: true,
            default_cert: None,
            certs: Vec::new(),
            clients: Vec::new(),
            tunnels: Vec::new(),
            port_range: None,
        }
    }
}

/// Wire form of [`ServerConfig`] that still accepts the v3.2 typed entry
/// groups. `public_http_listen` / `public_https_listen` are merged into
/// `public_listen` (union, dedupe, configured order) with one warning.
#[derive(Deserialize)]
struct ServerConfigRaw {
    #[serde(default = "default_tunnel_listen")]
    tunnel_listen: Vec<String>,
    #[serde(default)]
    public_http_listen: Option<Vec<String>>,
    #[serde(default)]
    public_https_listen: Option<Vec<String>>,
    #[serde(default)]
    public_listen: Option<Vec<String>>,
    #[serde(default = "default_pool_target")]
    pool_target: u32,
    #[serde(default = "default_pool_max")]
    pool_max: u32,
    #[serde(default)]
    reuse_max: Option<u32>,
    /// Legacy name accepted for one release; `reuse_max` wins when both exist.
    #[serde(default)]
    http_idle_per_tunnel: Option<u32>,
    #[serde(default = "default_heartbeat_sec")]
    heartbeat_sec: u64,
    #[serde(default = "default_true")]
    allow_plain_token: bool,
    #[serde(default)]
    default_cert: Option<CertFiles>,
    #[serde(default)]
    certs: Vec<CertEntry>,
    #[serde(default)]
    clients: Vec<ClientCfg>,
    #[serde(default)]
    tunnels: Vec<TunnelCfg>,
    #[serde(default)]
    port_range: Option<String>,
}

/// Resolve the single public entry list from current + v3.2 input.
///
/// The v3.2 groups are merged into `public_listen` (union, dedupe, configured
/// order) with one warning. Missing everything falls back to the defaults.
fn resolve_public_listen(
    public: Option<Vec<String>>,
    http: Option<Vec<String>>,
    https: Option<Vec<String>>,
) -> Vec<String> {
    if public.is_none() && http.is_none() && https.is_none() {
        return default_public_listen();
    }
    let merged_groups = http.is_some() || https.is_some();
    let mut out: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for list in [public, http, https].into_iter().flatten() {
        for addr in list {
            if seen.insert(addr.clone()) {
                out.push(addr);
            }
        }
    }
    if merged_groups {
        tracing::warn!(
            "v3.2 public_http_listen/public_https_listen merged into public_listen; please migrate"
        );
    }
    out
}

/// `reuse_max` with one-release compatibility for `http_idle_per_tunnel`.
fn resolve_reuse_max(new: Option<u32>, old: Option<u32>) -> u32 {
    if let Some(v) = new {
        if old.is_some() {
            static WARN_ONCE: std::sync::Once = std::sync::Once::new();
            WARN_ONCE.call_once(|| {
                tracing::warn!(
                    "both reuse_max and legacy http_idle_per_tunnel are set; reuse_max wins"
                );
            });
        }
        return v;
    }
    if let Some(v) = old {
        static WARN_ONCE: std::sync::Once = std::sync::Once::new();
        WARN_ONCE.call_once(|| {
            tracing::warn!(
                "http_idle_per_tunnel is deprecated and renamed to reuse_max; please migrate"
            );
        });
        return v;
    }
    default_reuse_max()
}

impl<'de> Deserialize<'de> for ServerConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = ServerConfigRaw::deserialize(deserializer)?;
        let public_listen = resolve_public_listen(
            raw.public_listen,
            raw.public_http_listen,
            raw.public_https_listen,
        );
        Ok(ServerConfig {
            tunnel_listen: raw.tunnel_listen,
            public_listen,
            pool_target: raw.pool_target,
            pool_max: raw.pool_max,
            reuse_max: resolve_reuse_max(raw.reuse_max, raw.http_idle_per_tunnel),
            heartbeat_sec: raw.heartbeat_sec,
            allow_plain_token: raw.allow_plain_token,
            default_cert: raw.default_cert,
            certs: raw.certs,
            clients: raw.clients,
            tunnels: raw.tunnels,
            port_range: raw.port_range,
        })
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
    /// Requests rejected with 503 because the per-tunnel upstream quota stayed
    /// exhausted for the whole wait budget (C3). Not counted in `errors` so
    /// "502 = 0" checks stay meaningful.
    #[serde(default)]
    pub busy: u64,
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
    /// `mode=port` transport marked when it is not plain TCP (`"udp"`); TCP
    /// tunnels omit the field so the snapshot shape is unchanged.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub proto: String,
}

/// `StatsSnapshot.relay`: which byte-moving primitive the process uses.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelaySnapshot {
    /// True when the kernel gave us a pipe large enough for zero copy.
    pub splice_enabled: bool,
    /// Effective pipe capacity this process could obtain: the startup probe
    /// asks for 1 MiB and reads back the actual value (default 8 KiB when the
    /// container denies `F_SETPIPE_SZ`).
    pub pipe_capacity: u64,
    pub splice_conns: u64,
    pub copy_conns: u64,
}

/// Which protocol boundary an entry address enforces.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum EntryRole {
    #[default]
    Tunnel,
    Public,
}

impl EntryRole {
    pub fn as_str(self) -> &'static str {
        match self {
            EntryRole::Tunnel => "tunnel",
            EntryRole::Public => "public",
        }
    }
}

/// One entry address as reported in `StatsSnapshot.entry`.
///
/// `listening` is false when the bind failed and `error` then carries
/// `bind_failed: …`; a healthy entry has `error: ""`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EntrySnapshot {
    pub addr: String,
    pub role: EntryRole,
    pub listening: bool,
    pub error: String,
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

/// Ports a `mode=port` tunnel may never claim: every configured entry address,
/// tunnel and public alike. An empty/invalid address contributes no port.
pub fn reserved_ports(cfg: &ServerConfig) -> std::collections::BTreeSet<u16> {
    let mut out = std::collections::BTreeSet::new();
    for addr in cfg.tunnel_listen.iter().chain(cfg.public_listen.iter()) {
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
    /// Entry addresses in sorted order with bound/error state.
    pub entry: Vec<EntrySnapshot>,
    pub active_streams: u32,
    pub relay: RelaySnapshot,
    /// Downstream public connections rejected because `max_public_conns` was
    /// exhausted (C2); kept out of relay/tunnel counters.
    #[serde(default)]
    pub rejected: u64,
    pub clients: BTreeMap<String, ClientSnapshot>,
    pub tunnels: BTreeMap<String, TunnelSnapshot>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_contract_server_config() {
        let raw = r#"{
          "tunnel_listen": ["0.0.0.0:5000"],
          "public_listen": ["0.0.0.0:80", "0.0.0.0:443"],
          "heartbeat_sec": 15,
          "default_cert": {"cert_file":"/abs/a.crt","key_file":"/abs/a.key"},
          "certs": [{"domain":"app.example.com","cert_file":"/abs/a.crt","key_file":"/abs/a.key"}],
          "clients": [{"id":"home","token":"ab12"}],
          "tunnels": [
            {"kind":"site","name":"web1","client_id":"home","side":"http","backend":"plain",
             "domains":["app.example.com"],"local":"127.0.0.1:8080",
             "paths":[{"prefix":"/","local":"127.0.0.1:8080"}],"enabled":true},
            {"kind":"port","name":"ssh","client_id":"home","bind_port":2222,
             "bind_addr":"127.0.0.1","local":"127.0.0.1:22","enabled":true}
          ]
        }"#;
        let cfg: ServerConfig = serde_json::from_str(raw).unwrap();
        assert_eq!(cfg.tunnel_listen, vec!["0.0.0.0:5000"]);
        assert_eq!(cfg.public_listen, vec!["0.0.0.0:80", "0.0.0.0:443"]);
        assert_eq!(cfg.tunnels.len(), 2);
        assert!(cfg.tunnels[0].is_site());
        assert_eq!(cfg.tunnels[0].side(), Some(Side::Http));
        assert_eq!(cfg.tunnels[0].upstream_for("/x"), "127.0.0.1:8080");
        assert!(cfg.tunnels[1].is_port());
        assert!(cfg.default_cert.is_some());
        assert_eq!(cfg.certs[0].domain, "app.example.com");
    }

    #[test]
    fn site_lines_require_side_and_default_enabled() {
        let t: TunnelCfg = serde_json::from_str(
            r#"{"kind":"site","name":"web","client_id":"home","side":"https","backend":"tls","domains":["a.example.com"],"local":"127.0.0.1:443"}"#,
        )
        .unwrap();
        assert!(t.is_site());
        assert_eq!(t.side(), Some(Side::Https));
        assert!(t.backend_tls());
        assert!(t.enabled);
        assert!(t.paths.is_empty());
    }

    #[test]
    fn port_entries_parse_and_resolve_bind_addr() {
        let t: TunnelCfg = serde_json::from_str(
            r#"{"kind":"port","name":"nas-ssh","client_id":"home","bind_port":2222,"local":"127.0.0.1:22"}"#,
        )
        .unwrap();
        assert!(t.is_port());
        assert_eq!(t.port_addr().as_deref(), Some("0.0.0.0:2222"));
        let t2: TunnelCfg = serde_json::from_str(
            r#"{"kind":"port","name":"x","bind_port":8443,"bind_addr":"127.0.0.1","local":"127.0.0.1:22"}"#,
        )
        .unwrap();
        assert_eq!(t2.port_addr().as_deref(), Some("127.0.0.1:8443"));
        let cfg: ServerConfig = serde_json::from_str(r#"{"port_range":"10000-20000"}"#).unwrap();
        assert_eq!(cfg.port_range.as_deref(), Some("10000-20000"));
    }

    #[test]
    fn legacy_v2_modes_expand_into_v3_lines() {
        // `https` becomes both sides (plaintext passthrough + terminate), a
        // `tcp` line for the same domain takes the TLS side over.
        let mut cfg: ServerConfig = serde_json::from_str(
            r#"{"tunnels":[
                {"name":"web","client_id":"home","mode":"https","domains":["app.example.com"],"local":"127.0.0.1:80"},
                {"name":"raw","client_id":"home","mode":"tcp","domains":["app.example.com"],"local":"127.0.0.1:443"},
                {"name":"api","client_id":"home","mode":"http","domains":["api.example.com"],"path_prefix":"/api","local":"127.0.0.1:8080"},
                {"name":"ssh","client_id":"home","mode":"port","bind_port":2222,"local":"127.0.0.1:22"}
            ]}"#,
        )
        .unwrap();
        cfg.expand_legacy_tunnels();
        let site = |name: &str, side: Side| {
            cfg.tunnels
                .iter()
                .find(|t| t.name == name && t.side() == Some(side))
                .cloned()
        };
        // web's plaintext side survives; its terminate TLS side loses to `raw`.
        assert!(site("web", Side::Http).is_some());
        assert!(
            site("web", Side::Https).is_none(),
            "tcp passthrough wins TLS"
        );
        let raw = site("raw", Side::Https).unwrap();
        assert!(raw.backend_tls());
        // v2 `http` became an L7 line with its path prefix.
        let api = site("api", Side::Http).unwrap();
        assert_eq!(api.upstream_for("/api/x"), "127.0.0.1:8080");
        // port line survives as kind=port.
        assert!(cfg.tunnels.iter().any(|t| t.name == "ssh" && t.is_port()));
        // Idempotent.
        let before = cfg.tunnels.clone();
        cfg.expand_legacy_tunnels();
        assert_eq!(cfg.tunnels, before);
    }

    #[test]
    fn proto_defaults_to_tcp_and_udp_parses_normalized() {
        let t: TunnelCfg = serde_json::from_str(
            r#"{"kind":"port","name":"p","bind_port":5353,"local":"127.0.0.1:53"}"#,
        )
        .unwrap();
        assert_eq!(t.proto, None, "absent proto means tcp");
        assert_eq!(t.port_proto(), PortProto::Tcp);
        assert!(!t.is_udp_port());

        let u: TunnelCfg = serde_json::from_str(
            r#"{"kind":"port","name":"p","proto":" UDP ","bind_port":5353,"local":"127.0.0.1:53"}"#,
        )
        .unwrap();
        assert_eq!(u.proto, Some(PortProto::Udp), "proto is normalized to udp");
        assert!(u.is_udp_port());
        assert_eq!(u.port_proto().as_str(), "udp");

        let bad = serde_json::from_str::<TunnelCfg>(
            r#"{"kind":"port","name":"p","proto":"icmp","bind_port":53}"#,
        );
        let msg = bad.expect_err("invalid proto must fail").to_string();
        assert!(
            msg.contains("invalid proto") && msg.contains("icmp"),
            "clear error expected, got: {msg}"
        );
    }

    #[test]
    fn unix_local_path_is_preserved_verbatim() {
        let t: TunnelCfg =
            serde_json::from_str(r#"{"kind":"site","name":"s","side":"https","backend":"plain","local":"unix:/run/app.sock"}"#)
                .unwrap();
        assert_eq!(t.local, "unix:/run/app.sock");
        let cfg: ServerConfig = serde_json::from_str(
            r#"{"tunnels":[{"kind":"site","name":"s","side":"https","backend":"plain","local":"unix:relative/app.sock"}]}"#,
        )
        .unwrap();
        assert_eq!(cfg.tunnels[0].local, "unix:relative/app.sock");
    }

    #[test]
    fn v3_native_input_is_never_rewritten_by_legacy_expansion() {
        // The control plane already expanded this into line entries; the
        // legacy shim must be a strict no-op (no name/side/backend/paths
        // changes, no legacy flag leakage).
        let mut cfg: ServerConfig = serde_json::from_str(
            r#"{"tunnels":[
                {"kind":"site","name":"nas","client_id":"home","side":"http","backend":"plain",
                 "domains":["nas.example.com"],"local":"127.0.0.1:80","ports":[80],
                 "paths":[{"prefix":"/api","local":"127.0.0.1:8080"}]},
                {"kind":"site","name":"nas#https","client_id":"home","side":"https","backend":"tls",
                 "domains":["nas.example.com"],"local":"127.0.0.1:443","ports":[443]},
                {"kind":"port","name":"ssh","client_id":"home","bind_port":2222,"local":"127.0.0.1:22"}
            ]}"#,
        )
        .unwrap();
        let before = cfg.tunnels.clone();
        cfg.expand_legacy_tunnels();
        assert_eq!(cfg.tunnels, before, "v3 input must pass through untouched");
        assert!(cfg.tunnels.iter().all(|t| !t.legacy));
        assert_eq!(cfg.tunnels[0].upstream_for("/api/x"), "127.0.0.1:8080");
        // `ports` is an integer array named `ports` (spec §8.1).
    }

    #[test]
    fn missing_optional_fields_use_defaults() {
        let cfg: ServerConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(
            cfg.tunnel_listen,
            vec!["0.0.0.0:5000"],
            "missing tunnel_listen falls back to the single default tunnel entry"
        );
        assert_eq!(
            cfg.public_listen,
            vec!["0.0.0.0:80", "0.0.0.0:443"],
            "missing public_listen falls back to the default public entries"
        );
        assert_eq!(cfg.pool_target, 32);
        assert_eq!(cfg.pool_max, 128);
        assert_eq!(cfg.reuse_max, 32);
        assert_eq!(cfg.heartbeat_sec, 15);
        assert!(
            cfg.allow_plain_token,
            "v1 plaintext token stays accepted by default"
        );
        assert!(cfg.default_cert.is_none());
        assert!(cfg.certs.is_empty());
        assert!(cfg.clients.is_empty());
        assert!(cfg.tunnels.is_empty());
    }

    #[test]
    fn reuse_max_accepts_new_and_legacy_keys() {
        let cfg: ServerConfig = serde_json::from_str(r#"{"reuse_max":7}"#).unwrap();
        assert_eq!(cfg.reuse_max, 7);

        // Old name is still accepted for one release.
        let legacy: ServerConfig = serde_json::from_str(r#"{"http_idle_per_tunnel":9}"#).unwrap();
        assert_eq!(legacy.reuse_max, 9);

        // If both are present the new key wins.
        let both: ServerConfig =
            serde_json::from_str(r#"{"reuse_max":5,"http_idle_per_tunnel":9}"#).unwrap();
        assert_eq!(both.reuse_max, 5);
    }

    #[test]
    fn removed_pool_low_key_is_ignored() {
        let cfg: ServerConfig =
            serde_json::from_str(r#"{"pool_target":6,"pool_low":99,"pool_max":12,"tunnels":[]}"#)
                .unwrap();
        assert_eq!(cfg.pool_target, 6);
        assert_eq!(cfg.pool_max, 12);
        assert!(cfg.tunnels.is_empty());
    }

    #[test]
    fn default_tunnel_listen_is_a_single_entry_on_5000() {
        let defaults = ServerConfig::default();
        assert_eq!(defaults.tunnel_listen, vec!["0.0.0.0:5000"]);
        assert_eq!(defaults.public_listen, vec!["0.0.0.0:80", "0.0.0.0:443"]);
        assert!(
            !defaults
                .tunnel_listen
                .iter()
                .any(|a| a.contains("8443") || a.contains("7000")),
            "8443/7000 must not appear in defaults: {:?}",
            defaults.tunnel_listen
        );
        assert!(
            !defaults
                .public_listen
                .iter()
                .any(|a| a.contains("8443") || a.contains("7000")),
            "8443/7000 must not appear in defaults: {:?}",
            defaults.public_listen
        );
    }

    #[test]
    fn tunnel_and_public_lists_parse_as_given() {
        let cfg: ServerConfig = serde_json::from_str(
            r#"{"tunnel_listen":["127.0.0.1:8080","0.0.0.0:9443"],"public_listen":["127.0.0.1:8081"]}"#,
        )
        .unwrap();
        assert_eq!(cfg.tunnel_listen, vec!["127.0.0.1:8080", "0.0.0.0:9443"]);
        assert_eq!(cfg.public_listen, vec!["127.0.0.1:8081"]);
    }

    #[test]
    fn reserved_ports_are_derived_from_both_lists() {
        // No entry addresses: nothing is reserved.
        let cfg = ServerConfig {
            tunnel_listen: Vec::new(),
            public_listen: Vec::new(),
            ..ServerConfig::default()
        };
        let ports = reserved_ports(&cfg);
        assert!(ports.is_empty(), "{ports:?}");

        // Default config: 5000 (tunnel) and 80/443 (public) are reserved.
        let ports = reserved_ports(&ServerConfig::default());
        assert_eq!(ports.into_iter().collect::<Vec<_>>(), vec![80, 443, 5000]);

        // Public-list ports count too, and empty/invalid ones add nothing.
        let cfg = ServerConfig {
            tunnel_listen: vec!["127.0.0.1:9000".into(), "".into(), "nonsense".into()],
            public_listen: vec!["0.0.0.0:8443".into(), "".into(), "0.0.0.0:9443".into()],
            ..ServerConfig::default()
        };
        let ports = reserved_ports(&cfg);
        assert_eq!(
            ports.into_iter().collect::<Vec<_>>(),
            vec![8443, 9000, 9443]
        );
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
    fn public_listen_merges_v32_typed_groups() {
        // v3.2 input only: both groups merge into the single list.
        let cfg: ServerConfig = serde_json::from_str(
            r#"{"public_http_listen":["0.0.0.0:8080"],"public_https_listen":["0.0.0.0:8443"]}"#,
        )
        .unwrap();
        assert_eq!(cfg.public_listen, vec!["0.0.0.0:8080", "0.0.0.0:8443"]);

        // Current + v3.2: union, dedupe, configured order.
        let cfg: ServerConfig = serde_json::from_str(
            r#"{"public_listen":["0.0.0.0:80"],"public_http_listen":["0.0.0.0:8080","0.0.0.0:80"],"public_https_listen":["0.0.0.0:443","0.0.0.0:8080"]}"#,
        )
        .unwrap();
        assert_eq!(
            cfg.public_listen,
            vec!["0.0.0.0:80", "0.0.0.0:8080", "0.0.0.0:443"]
        );

        // One v3.2 group only: no implicit default for the other.
        let cfg: ServerConfig =
            serde_json::from_str(r#"{"public_https_listen":["0.0.0.0:8443"]}"#).unwrap();
        assert_eq!(cfg.public_listen, vec!["0.0.0.0:8443"]);

        // Explicit empty list is preserved (tunnel-only public).
        let cfg: ServerConfig = serde_json::from_str(r#"{"public_listen":[]}"#).unwrap();
        assert!(cfg.public_listen.is_empty());
    }

    #[test]
    fn outbound_tls_fields_parse_and_defaults() {
        let t: TunnelCfg = serde_json::from_str(
            r#"{"kind":"site","name":"app","side":"http","backend":"tls","local":"10.0.0.5:8443","tls_sni":"app.internal","tls_verify":false}"#,
        )
        .unwrap();
        assert!(t.outbound_tls());
        assert!(!t.backend_tls(), "http side is never TLS passthrough");
        assert_eq!(t.tls_sni.as_deref(), Some("app.internal"));
        assert_eq!(t.tls_verify, Some(false));

        let plain: TunnelCfg = serde_json::from_str(
            r#"{"kind":"site","name":"app","side":"http","local":"127.0.0.1:8080"}"#,
        )
        .unwrap();
        assert!(!plain.outbound_tls());
        assert_eq!(plain.tls_verify, None);
        assert_eq!(plain.tls_sni, None);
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
            entry: vec![
                EntrySnapshot {
                    addr: "0.0.0.0:443".into(),
                    role: EntryRole::Public,
                    listening: true,
                    error: String::new(),
                },
                EntrySnapshot {
                    addr: "0.0.0.0:5000".into(),
                    role: EntryRole::Tunnel,
                    listening: false,
                    error: "bind_failed: address in use".into(),
                },
            ],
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
                    version: crate::CLIENT_VERSION.into(),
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
                    busy: 2,
                    active_streams: 1,
                    online: true,
                    error: String::new(),
                    reuse_hits: 199,
                    reuse_misses: 1,
                    splice_conns: 0,
                    copy_conns: 12,
                    proto: String::new(),
                },
            )]),
            relay: RelaySnapshot {
                splice_enabled: false,
                pipe_capacity: 8192,
                splice_conns: 0,
                copy_conns: 1234,
            },
            rejected: 7,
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
                "entry",
                "rejected",
                "relay",
                "ts",
                "tunnels",
                "uptime_sec"
            ]
        );
        // Shape mirror: entry[].addr / role / listening / error.
        assert_eq!(v["entry"][0]["addr"], "0.0.0.0:443");
        assert_eq!(v["entry"][0]["role"], "public");
        assert_eq!(v["entry"][0]["listening"], true);
        assert_eq!(v["entry"][0]["error"], "");
        assert_eq!(v["entry"][1]["addr"], "0.0.0.0:5000");
        assert_eq!(v["entry"][1]["role"], "tunnel");
        assert_eq!(v["entry"][1]["listening"], false);
        assert_eq!(v["entry"][1]["error"], "bind_failed: address in use");
        assert_eq!(v["entry"][0].as_object().unwrap().len(), 4);
        let c = &v["clients"]["home"];
        assert_eq!(c["online"], true);
        assert_eq!(c["remote_addr"], "1.2.3.4:5555");
        assert_eq!(c["connected_at"], 1767225000u64);
        assert_eq!(c["work_conns"], 4);
        assert_eq!(c["idle_conns"], 3);
        assert_eq!(c["version"], crate::CLIENT_VERSION);
        assert_eq!(c["ready_conns"], 2);
        assert_eq!(c["reuse_conns"], 1);
        assert_eq!(c["borrow_hits"], 1280);
        assert_eq!(c["borrow_waits"], 3);
        assert_eq!(c["borrow_timeouts"], 0);
        assert_eq!(c["wait_ms_avg"], 0.8);
        assert_eq!(c["wait_ms_max"], 4.2);
        assert_eq!(c.as_object().unwrap().len(), 13);
        assert_eq!(v["rejected"], 7);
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
        assert_eq!(t["busy"], 2);
        assert_eq!(t["active_streams"], 1);
        assert_eq!(t["online"], true);
        assert_eq!(t["error"], "");
        assert_eq!(t["reuse_hits"], 199);
        assert_eq!(t["reuse_misses"], 1);
        assert_eq!(t["splice_conns"], 0);
        assert_eq!(t["copy_conns"], 12);
        assert_eq!(t.as_object().unwrap().len(), 12);
    }
}
