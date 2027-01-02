//! Configuration and stats types shared with the Go control plane (§3).

use std::collections::{BTreeMap, HashMap};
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

/// Transport protocol of a `kind=port` tunnel. TCP by default; `udp` makes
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

/// One route record in `ServerConfig.tunnels`.
///
/// Two primitives only:
/// * `kind=domain`: plaintext HTTP routes by `Host` (and longest-prefix
///   `paths`) to `upstream`; TLS routes by SNI and passes bytes through
///   untouched to `tls_upstream` when configured (absent = drop TLS).
/// * `kind=port`: exclusive public port (`bind_port`/`bind_addr`/`proto`)
///   relayed 1:1 to `upstream`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TunnelCfg {
    pub name: String,
    #[serde(default)]
    pub client_id: String,
    /// `domain` | `port`.
    #[serde(default)]
    pub kind: Option<TunnelKind>,
    /// Domain only: exact names or wildcards (`*.example.com`).
    #[serde(default)]
    pub domains: Vec<String>,
    /// Local target: `host:port` or `unix:/path` (relative paths resolve
    /// against the client's config directory).
    #[serde(default)]
    pub upstream: String,
    /// Domain only: TLS passthrough target; absent = no TLS route (drop).
    #[serde(default)]
    pub tls_upstream: Option<String>,
    /// Domain plaintext longest-prefix split; empty = all paths to `upstream`.
    #[serde(default)]
    pub paths: Vec<PathCfg>,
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
}

/// `domain` = domain route, `port` = exclusive port mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TunnelKind {
    Domain,
    Port,
}

/// One `paths[]` entry: longest matching `prefix` routes to `upstream`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PathCfg {
    #[serde(default)]
    pub prefix: String,
    pub upstream: String,
    /// Precomputed reuse-pool key (`tunnel\0upstream`) filled by the routing
    /// build; never part of the wire/config shape.
    #[serde(skip)]
    pub reuse_key: Arc<str>,
}

impl TunnelCfg {
    pub fn is_port(&self) -> bool {
        matches!(self.kind, Some(TunnelKind::Port))
    }

    pub fn is_domain(&self) -> bool {
        matches!(self.kind, Some(TunnelKind::Domain))
    }

    /// Trimmed non-empty `tls_upstream`, if configured.
    pub fn tls_upstream_target(&self) -> Option<&str> {
        self.tls_upstream
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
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

    /// Target for one request: the longest matching `paths[].upstream`, else
    /// the record's own `upstream`.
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
        best.map(|p| p.upstream.clone())
            .unwrap_or_else(|| self.upstream.clone())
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

// ---------------------------------------------------------------------------
// Wire compatibility + one-time migration of legacy site/line input.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
struct PathCfgRaw {
    #[serde(default)]
    prefix: String,
    #[serde(default)]
    upstream: Option<String>,
    #[serde(default)]
    local: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum LegacySide {
    Http,
    Https,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum LegacyBackend {
    Plain,
    Tls,
}

#[derive(Debug, Clone, Deserialize)]
struct TunnelCfgRaw {
    #[serde(default)]
    name: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    domains: Vec<String>,
    #[serde(default)]
    upstream: Option<String>,
    #[serde(default)]
    local: Option<String>,
    #[serde(default)]
    tls_upstream: Option<String>,
    #[serde(default)]
    paths: Vec<PathCfgRaw>,
    // --- legacy v3 line fields (migrated below; never kept) ---
    #[serde(default)]
    side: Option<LegacySide>,
    #[serde(default)]
    backend: Option<LegacyBackend>,
    #[serde(default)]
    tls_verify: Option<bool>,
    #[serde(default)]
    tls_sni: Option<String>,
    #[serde(default)]
    ports: Option<serde_json::Value>,
    // --- current fields ---
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    bind_port: Option<u16>,
    #[serde(default)]
    bind_addr: Option<String>,
    #[serde(default, deserialize_with = "deserialize_port_proto")]
    proto: Option<PortProto>,
    // --- legacy v2 mode fields ---
    #[serde(default)]
    mode: String,
    #[serde(default)]
    path_prefix: String,
}

impl TunnelCfgRaw {
    fn convert_paths(paths: Vec<PathCfgRaw>) -> Vec<PathCfg> {
        paths
            .into_iter()
            .map(|p| PathCfg {
                prefix: p.prefix,
                upstream: p.upstream.or(p.local).unwrap_or_default(),
                reuse_key: Arc::from(""),
            })
            .collect()
    }

    fn warn_removed_fields(&self, action: &str) {
        if self.tls_verify.is_some() || self.tls_sni.is_some() {
            tracing::warn!(
                tunnel = %self.name,
                action,
                "tls_verify/tls_sni were removed and are ignored"
            );
        }
        if self.ports.is_some() {
            tracing::warn!(
                tunnel = %self.name,
                action,
                "ports entry filtering was removed and is ignored"
            );
        }
    }
}

struct LegacyGroup {
    base: String,
    client_id: String,
    http: Option<TunnelCfgRaw>,
    https: Option<TunnelCfgRaw>,
}

fn merge_domains(primary: &[String], extra: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for d in primary.iter().chain(extra.iter()) {
        if !out.iter().any(|x: &String| x.eq_ignore_ascii_case(d)) {
            out.push(d.clone());
        }
    }
    out
}

fn finalize_legacy_group(g: &LegacyGroup) -> TunnelCfg {
    let base = g.base.clone();
    let client_id = g.client_id.clone();
    match (&g.http, &g.https) {
        (Some(h), Some(s)) => {
            h.warn_removed_fields("http");
            if h.backend == Some(LegacyBackend::Tls) {
                tracing::warn!(
                    tunnel = %base,
                    "outbound TLS re-encryption was removed; the plaintext route forwards to the configured upstream"
                );
            }
            let upstream = h.upstream.clone().or(h.local.clone()).unwrap_or_default();
            let paths = TunnelCfgRaw::convert_paths(h.paths.clone());
            let domains = merge_domains(&h.domains, &s.domains);
            let mut rec = TunnelCfg {
                name: base.clone(),
                client_id,
                kind: Some(TunnelKind::Domain),
                domains,
                upstream,
                tls_upstream: None,
                paths,
                enabled: h.enabled,
                bind_port: None,
                bind_addr: None,
                proto: None,
            };
            match s.backend.unwrap_or(LegacyBackend::Plain) {
                LegacyBackend::Tls => {
                    s.warn_removed_fields("https");
                    let tu = s.upstream.clone().or(s.local.clone()).unwrap_or_default();
                    rec.tls_upstream = Some(tu.clone()).filter(|t| !t.trim().is_empty());
                    tracing::warn!(
                        tunnel = %base,
                        tls_upstream = %tu,
                        "migrated legacy https backend=tls side to tls_upstream"
                    );
                }
                LegacyBackend::Plain => {
                    tracing::warn!(
                        tunnel = %base,
                        "dropped legacy https termination side (backend=plain); use tls_upstream or a port mapping for HTTPS"
                    );
                }
            }
            tracing::warn!(tunnel = %base, "migrated legacy http+https site to one domain record");
            rec
        }
        (Some(h), None) => {
            h.warn_removed_fields("http");
            if h.backend == Some(LegacyBackend::Tls) {
                tracing::warn!(
                    tunnel = %base,
                    "outbound TLS re-encryption was removed; the plaintext route forwards to the configured upstream"
                );
            }
            let upstream = h.upstream.clone().or(h.local.clone()).unwrap_or_default();
            let paths = TunnelCfgRaw::convert_paths(h.paths.clone());
            tracing::warn!(tunnel = %base, "migrated legacy http side to domain record");
            TunnelCfg {
                name: base,
                client_id,
                kind: Some(TunnelKind::Domain),
                domains: h.domains.clone(),
                upstream,
                tls_upstream: None,
                paths,
                enabled: h.enabled,
                bind_port: None,
                bind_addr: None,
                proto: None,
            }
        }
        (None, Some(s)) => match s.backend.unwrap_or(LegacyBackend::Plain) {
            LegacyBackend::Tls => {
                s.warn_removed_fields("https");
                let tu = s.upstream.clone().or(s.local.clone()).unwrap_or_default();
                tracing::warn!(
                    tunnel = %base,
                    tls_upstream = %tu,
                    "migrated legacy https backend=tls site to domain record with tls_upstream"
                );
                TunnelCfg {
                    name: base,
                    client_id,
                    kind: Some(TunnelKind::Domain),
                    domains: s.domains.clone(),
                    upstream: tu.clone(),
                    tls_upstream: Some(tu).filter(|t| !t.trim().is_empty()),
                    paths: Vec::new(),
                    enabled: s.enabled,
                    bind_port: None,
                    bind_addr: None,
                    proto: None,
                }
            }
            LegacyBackend::Plain => {
                tracing::warn!(
                    tunnel = %base,
                    "disabled legacy https-only site: TLS termination was removed; enable TLS in the intranet service and configure tls_upstream, or use a port mapping"
                );
                let upstream = s.upstream.clone().or(s.local.clone()).unwrap_or_default();
                TunnelCfg {
                    name: base,
                    client_id,
                    kind: Some(TunnelKind::Domain),
                    domains: s.domains.clone(),
                    upstream,
                    tls_upstream: None,
                    paths: TunnelCfgRaw::convert_paths(s.paths.clone()),
                    enabled: false,
                    bind_port: None,
                    bind_addr: None,
                    proto: None,
                }
            }
        },
        (None, None) => unreachable!("legacy group always has at least one side"),
    }
}

/// Convert legacy site lines / v2 `mode` records into the two primitives.
///
/// Idempotent: records already in the `kind=domain`/`kind=port` shape pass
/// through unchanged. Every legacy line logs what happened to it.
fn migrate_tunnels(raws: Vec<TunnelCfgRaw>) -> Vec<TunnelCfg> {
    enum Item {
        Direct(TunnelCfg),
        Group(usize),
    }
    let mut items: Vec<Item> = Vec::new();
    let mut groups: Vec<LegacyGroup> = Vec::new();
    let mut index: HashMap<(String, String), usize> = HashMap::new();

    for raw in raws {
        let kind = raw.kind.as_deref().map(|s| s.trim().to_ascii_lowercase());
        let mode = raw.mode.trim().to_ascii_lowercase();

        // Port mapping: unchanged primitive (accepts legacy `mode=port`).
        if kind.as_deref() == Some("port") || (kind.is_none() && mode == "port") {
            if !raw.mode.is_empty() {
                tracing::warn!(tunnel = %raw.name, "migrated legacy mode=port record to kind=port");
            }
            raw.warn_removed_fields("port");
            let upstream = raw
                .upstream
                .clone()
                .or(raw.local.clone())
                .unwrap_or_default();
            items.push(Item::Direct(TunnelCfg {
                name: raw.name.clone(),
                client_id: raw.client_id.clone(),
                kind: Some(TunnelKind::Port),
                domains: Vec::new(),
                upstream,
                tls_upstream: None,
                paths: Vec::new(),
                enabled: raw.enabled,
                bind_port: raw.bind_port,
                bind_addr: raw.bind_addr.clone(),
                proto: raw.proto,
            }));
            continue;
        }

        let legacy_site = kind.as_deref() == Some("site")
            || raw.side.is_some()
            || raw.backend.is_some()
            || (kind.is_none() && matches!(mode.as_str(), "http" | "https" | "tcp"));
        if !legacy_site {
            // New domain record (or invalid missing kind; validation reports it).
            if kind.as_deref() == Some("domain") {
                raw.warn_removed_fields("domain");
            }
            let upstream = raw
                .upstream
                .clone()
                .or(raw.local.clone())
                .unwrap_or_default();
            let paths = TunnelCfgRaw::convert_paths(raw.paths.clone());
            let tls_upstream = raw
                .tls_upstream
                .clone()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            items.push(Item::Direct(TunnelCfg {
                name: raw.name.clone(),
                client_id: raw.client_id.clone(),
                kind: if kind.as_deref() == Some("domain") {
                    Some(TunnelKind::Domain)
                } else {
                    None
                },
                domains: raw.domains.clone(),
                upstream,
                tls_upstream,
                paths,
                enabled: raw.enabled,
                bind_port: raw.bind_port,
                bind_addr: raw.bind_addr.clone(),
                proto: raw.proto,
            }));
            continue;
        }

        // Legacy site line: normalize v2 `mode` into side/backend first.
        let mut raw = raw;
        if raw.side.is_none() {
            match mode.as_str() {
                "http" => {
                    raw.side = Some(LegacySide::Http);
                    raw.backend = Some(LegacyBackend::Plain);
                    if raw.paths.is_empty() && !raw.path_prefix.is_empty() && raw.path_prefix != "/"
                    {
                        raw.paths.push(PathCfgRaw {
                            prefix: raw.path_prefix.clone(),
                            upstream: raw.local.clone(),
                            local: None,
                        });
                    }
                }
                "https" => {
                    // v2 https served plaintext + TLS termination; only the
                    // plaintext route survives (TLS termination is removed).
                    tracing::warn!(
                        tunnel = %raw.name,
                        "migrated legacy mode=https site to plaintext domain route; TLS termination removed"
                    );
                    raw.side = Some(LegacySide::Http);
                    raw.backend = Some(LegacyBackend::Plain);
                    if raw.paths.is_empty() && !raw.path_prefix.is_empty() && raw.path_prefix != "/"
                    {
                        raw.paths.push(PathCfgRaw {
                            prefix: raw.path_prefix.clone(),
                            upstream: raw.local.clone(),
                            local: None,
                        });
                    }
                }
                "tcp" => {
                    raw.side = Some(LegacySide::Https);
                    raw.backend = Some(LegacyBackend::Tls);
                }
                _ => {}
            }
        }
        let Some(side) = raw.side else {
            tracing::warn!(tunnel = %raw.name, "legacy site line has no side; leaving it invalid");
            items.push(Item::Direct(TunnelCfg {
                name: raw.name.clone(),
                client_id: raw.client_id.clone(),
                kind: None,
                domains: raw.domains.clone(),
                upstream: raw
                    .upstream
                    .clone()
                    .or(raw.local.clone())
                    .unwrap_or_default(),
                tls_upstream: None,
                paths: TunnelCfgRaw::convert_paths(raw.paths.clone()),
                enabled: raw.enabled,
                bind_port: None,
                bind_addr: None,
                proto: None,
            }));
            continue;
        };
        let base = if side == LegacySide::Https {
            raw.name
                .strip_suffix("#https")
                .unwrap_or(&raw.name)
                .to_string()
        } else {
            raw.name.clone()
        };
        let key = (raw.client_id.clone(), base.clone());
        let gi = match index.get(&key) {
            Some(&i) => i,
            None => {
                let i = groups.len();
                groups.push(LegacyGroup {
                    base,
                    client_id: raw.client_id.clone(),
                    http: None,
                    https: None,
                });
                index.insert(key, i);
                items.push(Item::Group(i));
                i
            }
        };
        let group = &mut groups[gi];
        match side {
            LegacySide::Http => {
                if group.http.is_none() {
                    group.http = Some(raw);
                } else {
                    tracing::warn!(
                        tunnel = %group.base,
                        "duplicate legacy http side; dropping extra line"
                    );
                }
            }
            LegacySide::Https => {
                if group.https.is_none() {
                    group.https = Some(raw);
                } else {
                    tracing::warn!(
                        tunnel = %group.base,
                        "duplicate legacy https side; dropping extra line"
                    );
                }
            }
        }
    }

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Item::Direct(t) => out.push(t),
            Item::Group(gi) => out.push(finalize_legacy_group(&groups[gi])),
        }
    }
    out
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
    pub clients: Vec<ClientCfg>,
    #[serde(default)]
    pub tunnels: Vec<TunnelCfg>,
    /// Optional `"10000-20000"` restriction for `kind=port` tunnels.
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
            clients: Vec::new(),
            tunnels: Vec::new(),
            port_range: None,
        }
    }
}

/// Wire form of [`ServerConfig`] that still accepts legacy fields:
/// * v3.2 typed entry groups (`public_http_listen`/`public_https_listen`),
/// * legacy `http_idle_per_tunnel`,
/// * legacy `certs` / `default_cert` (ignored; certificate files stay on disk),
/// * legacy site lines (`side`/`backend`/`local`/`mode`), migrated in
///   [`migrate_tunnels`].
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
    /// Removed: accepted only to warn and ignore.
    #[serde(default)]
    default_cert: Option<serde_json::Value>,
    /// Removed: accepted only to warn and ignore.
    #[serde(default)]
    certs: Option<serde_json::Value>,
    #[serde(default)]
    clients: Vec<ClientCfg>,
    #[serde(default)]
    tunnels: Vec<TunnelCfgRaw>,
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
        if raw.default_cert.is_some() || raw.certs.is_some() {
            tracing::warn!(
                "certs/default_cert are no longer used; certificate files are left untouched on disk"
            );
        }
        let public_listen = resolve_public_listen(
            raw.public_listen,
            raw.public_http_listen,
            raw.public_https_listen,
        );
        let tunnels = migrate_tunnels(raw.tunnels);
        Ok(ServerConfig {
            tunnel_listen: raw.tunnel_listen,
            public_listen,
            pool_target: raw.pool_target,
            pool_max: raw.pool_max,
            reuse_max: resolve_reuse_max(raw.reuse_max, raw.http_idle_per_tunnel),
            heartbeat_sec: raw.heartbeat_sec,
            allow_plain_token: raw.allow_plain_token,
            clients: raw.clients,
            tunnels,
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
    /// Attached domain (L7) connections parked for keep-alive reuse.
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
    /// Domain L7 upstream connections taken from the reuse pool.
    #[serde(default)]
    pub reuse_hits: u64,
    /// Domain L7 requests that had to borrow a fresh work connection.
    #[serde(default)]
    pub reuse_misses: u64,
    /// Relays on this tunnel that used `splice(2)` / the userspace copy loop.
    #[serde(default)]
    pub splice_conns: u64,
    #[serde(default)]
    pub copy_conns: u64,
    /// `kind=port` transport marked when it is not plain TCP (`"udp"`); TCP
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

/// Ports a `kind=port` tunnel may never claim: every configured entry address,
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
          "clients": [{"id":"home","token":"ab12"}],
          "tunnels": [
            {"kind":"domain","name":"web1","client_id":"home",
             "domains":["app.example.com"],"upstream":"127.0.0.1:8080",
             "tls_upstream":"127.0.0.1:8443",
             "paths":[{"prefix":"/api","upstream":"127.0.0.1:8081"}],"enabled":true},
            {"kind":"port","name":"ssh","client_id":"home","bind_port":2222,
             "bind_addr":"127.0.0.1","upstream":"127.0.0.1:22","enabled":true}
          ]
        }"#;
        let cfg: ServerConfig = serde_json::from_str(raw).unwrap();
        assert_eq!(cfg.tunnel_listen, vec!["0.0.0.0:5000"]);
        assert_eq!(cfg.public_listen, vec!["0.0.0.0:80", "0.0.0.0:443"]);
        assert_eq!(cfg.tunnels.len(), 2);
        assert!(cfg.tunnels[0].is_domain());
        assert_eq!(cfg.tunnels[0].tls_upstream_target(), Some("127.0.0.1:8443"));
        assert_eq!(cfg.tunnels[0].upstream_for("/x"), "127.0.0.1:8080");
        assert_eq!(cfg.tunnels[0].upstream_for("/api/x"), "127.0.0.1:8081");
        assert!(cfg.tunnels[1].is_port());
        assert_eq!(cfg.tunnels[1].upstream, "127.0.0.1:22");
    }

    #[test]
    fn domain_entries_parse_and_default_enabled() {
        let t: TunnelCfg = serde_json::from_str(
            r#"{"kind":"domain","name":"web","client_id":"home","domains":["a.example.com"],"upstream":"127.0.0.1:8080","tls_upstream":"127.0.0.1:8443"}"#,
        )
        .unwrap();
        assert!(t.is_domain());
        assert_eq!(t.tls_upstream_target(), Some("127.0.0.1:8443"));
        assert!(t.enabled);
        assert!(t.paths.is_empty());
    }

    #[test]
    fn port_entries_parse_and_resolve_bind_addr() {
        let t: TunnelCfg = serde_json::from_str(
            r#"{"kind":"port","name":"nas-ssh","client_id":"home","bind_port":2222,"upstream":"127.0.0.1:22"}"#,
        )
        .unwrap();
        assert!(t.is_port());
        assert_eq!(t.port_addr().as_deref(), Some("0.0.0.0:2222"));
        let t2: TunnelCfg = serde_json::from_str(
            r#"{"kind":"port","name":"x","bind_port":8443,"bind_addr":"127.0.0.1","upstream":"127.0.0.1:22"}"#,
        )
        .unwrap();
        assert_eq!(t2.port_addr().as_deref(), Some("127.0.0.1:8443"));
        let cfg: ServerConfig = serde_json::from_str(r#"{"port_range":"10000-20000"}"#).unwrap();
        assert_eq!(cfg.port_range.as_deref(), Some("10000-20000"));
    }

    #[test]
    fn legacy_site_lines_migrate_to_domain_records() {
        // Old v3 wire format: one site expanded into http + `<site>#https`
        // lines. http+https(tls) merge into one domain record; https(plain)
        // is dropped; an https-only(plain) site becomes disabled; ports stay.
        let raw = r#"{
          "certs": [{"domain":"web.example.com","cert_file":"/keep/me.crt","key_file":"/keep/me.key"}],
          "default_cert": {"cert_file":"/keep/default.crt","key_file":"/keep/default.key"},
          "tunnels": [
            {"kind":"site","name":"web","client_id":"home","side":"http","backend":"plain",
             "domains":["web.example.com"],"local":"127.0.0.1:80","ports":[80],
             "paths":[{"prefix":"/api","local":"127.0.0.1:8080"}]},
            {"kind":"site","name":"web#https","client_id":"home","side":"https","backend":"tls",
             "domains":["web.example.com"],"local":"127.0.0.1:8443","ports":[443]},
            {"kind":"site","name":"term","client_id":"home","side":"http","backend":"plain",
             "domains":["term.example.com"],"local":"127.0.0.1:80"},
            {"kind":"site","name":"term#https","client_id":"home","side":"https","backend":"plain",
             "domains":["term.example.com"],"local":"127.0.0.1:80"},
            {"kind":"site","name":"oldterm","client_id":"home","side":"https","backend":"plain",
             "domains":["oldterm.example.com"],"local":"127.0.0.1:80"},
            {"kind":"port","name":"ssh","client_id":"home","bind_port":2222,
             "bind_addr":"127.0.0.1","local":"127.0.0.1:22"}
          ]
        }"#;
        let cfg: ServerConfig = serde_json::from_str(raw).unwrap();
        let find = |name: &str| cfg.tunnels.iter().find(|t| t.name == name);
        let web = find("web").expect("merged web record");
        assert!(web.is_domain());
        assert_eq!(web.upstream, "127.0.0.1:80");
        assert_eq!(web.tls_upstream_target(), Some("127.0.0.1:8443"));
        assert_eq!(web.upstream_for("/api/x"), "127.0.0.1:8080");
        assert!(
            find("web#https").is_none(),
            "https line must be merged away"
        );
        assert_eq!(cfg.tunnels.len(), 4);

        let term = find("term").expect("term plaintext route survives");
        assert!(term.is_domain());
        assert!(term.tls_upstream.is_none());
        assert!(term.enabled);

        let oldterm = find("oldterm").expect("https-only site kept disabled");
        assert!(oldterm.is_domain());
        assert!(!oldterm.enabled, "https-only(plain) site must be disabled");
        assert!(oldterm.tls_upstream.is_none());

        let ssh = find("ssh").expect("port unchanged");
        assert!(ssh.is_port());
        assert_eq!(ssh.upstream, "127.0.0.1:22");

        // Migration is idempotent: serializing the migrated config produces
        // new-format records that parse back unchanged.
        let encoded = serde_json::to_string(&cfg).unwrap();
        let again: ServerConfig = serde_json::from_str(&encoded).unwrap();
        assert_eq!(again.tunnels, cfg.tunnels);
        assert_eq!(again, cfg);
    }

    #[test]
    fn legacy_v2_modes_migrate_to_the_two_primitives() {
        let cfg: ServerConfig = serde_json::from_str(
            r#"{"tunnels":[
                {"name":"web","client_id":"home","mode":"https","domains":["app.example.com"],"local":"127.0.0.1:80"},
                {"name":"raw","client_id":"home","mode":"tcp","domains":["raw.example.com"],"local":"127.0.0.1:443"},
                {"name":"api","client_id":"home","mode":"http","domains":["api.example.com"],"path_prefix":"/api","local":"127.0.0.1:8080"},
                {"name":"ssh","client_id":"home","mode":"port","bind_port":2222,"local":"127.0.0.1:22"}
            ]}"#,
        )
        .unwrap();
        let web = cfg.tunnels.iter().find(|t| t.name == "web").unwrap();
        assert!(web.is_domain());
        assert_eq!(web.upstream, "127.0.0.1:80");
        assert!(web.tls_upstream.is_none(), "https termination is dropped");
        let raw = cfg.tunnels.iter().find(|t| t.name == "raw").unwrap();
        assert!(raw.is_domain());
        assert_eq!(raw.tls_upstream_target(), Some("127.0.0.1:443"));
        assert_eq!(raw.upstream, "127.0.0.1:443");
        let api = cfg.tunnels.iter().find(|t| t.name == "api").unwrap();
        assert_eq!(api.upstream_for("/api/x"), "127.0.0.1:8080");
        assert!(cfg.tunnels.iter().any(|t| t.name == "ssh" && t.is_port()));
    }

    #[test]
    fn proto_defaults_to_tcp_and_udp_parses_normalized() {
        let t: TunnelCfg = serde_json::from_str(
            r#"{"kind":"port","name":"p","bind_port":5353,"upstream":"127.0.0.1:53"}"#,
        )
        .unwrap();
        assert_eq!(t.proto, None, "absent proto means tcp");
        assert_eq!(t.port_proto(), PortProto::Tcp);
        assert!(!t.is_udp_port());

        let u: TunnelCfg = serde_json::from_str(
            r#"{"kind":"port","name":"p","proto":" UDP ","bind_port":5353,"upstream":"127.0.0.1:53"}"#,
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
    fn unix_upstream_path_is_preserved_verbatim() {
        let t: TunnelCfg = serde_json::from_str(
            r#"{"kind":"domain","name":"s","domains":["s.example.com"],"upstream":"unix:/run/app.sock"}"#,
        )
        .unwrap();
        assert_eq!(t.upstream, "unix:/run/app.sock");
        let cfg: ServerConfig = serde_json::from_str(
            r#"{"tunnels":[{"kind":"domain","name":"s","domains":["s.example.com"],"upstream":"unix:relative/app.sock"}]}"#,
        )
        .unwrap();
        assert_eq!(cfg.tunnels[0].upstream, "unix:relative/app.sock");
    }

    #[test]
    fn new_domain_input_is_stable_and_ignores_removed_fields() {
        let cfg: ServerConfig = serde_json::from_str(
            r#"{"tunnels":[
                {"kind":"domain","name":"nas","client_id":"home",
                 "domains":["nas.example.com"],"upstream":"127.0.0.1:80",
                 "tls_upstream":"127.0.0.1:443","ports":[80,443],
                 "tls_verify":false,"tls_sni":"old.internal",
                 "paths":[{"prefix":"/api","upstream":"127.0.0.1:8080"}]},
                {"kind":"port","name":"ssh","client_id":"home","bind_port":2222,
                 "upstream":"127.0.0.1:22"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(cfg.tunnels.len(), 2);
        let nas = &cfg.tunnels[0];
        assert!(nas.is_domain());
        assert_eq!(nas.tls_upstream_target(), Some("127.0.0.1:443"));
        assert_eq!(nas.upstream_for("/api/x"), "127.0.0.1:8080");
        let encoded = serde_json::to_string(&cfg).unwrap();
        let again: ServerConfig = serde_json::from_str(&encoded).unwrap();
        assert_eq!(again.tunnels, cfg.tunnels);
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
    fn removed_cert_and_outbound_fields_are_tolerated() {
        let cfg: ServerConfig = serde_json::from_str(
            r#"{
              "default_cert": {"cert_file":"/nonexistent/a.crt","key_file":"/nonexistent/a.key"},
              "certs": [{"domain":"app.example.com","cert_file":"/nonexistent/a.crt","key_file":"/nonexistent/a.key"}],
              "tunnels": [
                {"kind":"site","name":"app","side":"http","backend":"tls",
                 "domains":["app.example.com"],"local":"10.0.0.5:8443",
                 "tls_sni":"app.internal","tls_verify":false},
                {"kind":"domain","name":"new","domains":["new.example.com"],
                 "upstream":"127.0.0.1:8080","tls_verify":false,"tls_sni":"x","ports":[80]}
              ]
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.tunnels.len(), 2);
        let app = cfg.tunnels.iter().find(|t| t.name == "app").unwrap();
        assert!(app.is_domain());
        assert_eq!(app.upstream, "10.0.0.5:8443");
        let new = cfg.tunnels.iter().find(|t| t.name == "new").unwrap();
        assert_eq!(new.upstream, "127.0.0.1:8080");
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
