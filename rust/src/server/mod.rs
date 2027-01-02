//! The pierce-server: public gateway, tunnel listener and unix control port.

pub mod control;
pub mod gateway;
pub mod pool;
pub mod ports;
pub mod routing;
pub mod stats;
pub mod tls;
pub mod tunnel;

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::config::{
    reserved_ports, Backend, EntryRole, EntrySnapshot, RelaySnapshot, ServerConfig, Side,
    StatsSnapshot, TunnelCfg,
};
use crate::error::PierceError;
use crate::proto::{ConfigPayload, ConfigTunnel, Frame, FrameType, NeedWorkPayload};
use crate::server::pool::{Borrowed, Pool};
use crate::server::ports::PortListener;
use crate::server::routing::RouteTable;
use crate::server::stats::StatsStore;
use crate::server::tls::CertStore;
use crate::util::{now_ms, now_unix};

#[derive(Debug, Clone)]
pub struct ApplyError {
    pub code: String,
    pub message: String,
}

impl ApplyError {
    pub fn new(code: &str, message: impl Into<String>) -> ApplyError {
        ApplyError {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

/// Everything derived from one `apply`, swapped atomically.
pub struct ActiveConfig {
    pub cfg: ServerConfig,
    pub routes: RouteTable,
    pub certs: CertStore,
    pub tokens: HashMap<String, String>,
    pub tunnels: Vec<TunnelCfg>,
    pub client_ids: Vec<String>,
    pub pool_target: u32,
    pub pool_max: u32,
    pub reuse_max: u32,
    pub heartbeat_sec: u64,
    /// v1 plaintext-token compatibility (`ServerConfig.allow_plain_token`).
    pub allow_plain_token: bool,
}

impl ActiveConfig {
    pub fn tunnel(&self, name: &str) -> Option<&TunnelCfg> {
        self.tunnels.iter().find(|t| t.name == name)
    }

    /// Effective idle pool target for a client (per-client override or global).
    pub fn pool_target_for(&self, client_id: &str) -> u32 {
        self.cfg
            .clients
            .iter()
            .find(|c| c.id == client_id)
            .and_then(|c| c.pool_target)
            .unwrap_or(self.pool_target)
            .max(1)
    }

    /// Effective pool upper bound for a client (per-client override or global).
    pub fn pool_max_for(&self, client_id: &str) -> u32 {
        self.cfg
            .clients
            .iter()
            .find(|c| c.id == client_id)
            .and_then(|c| c.pool_max)
            .unwrap_or(self.pool_max)
            .max(1)
    }

    /// The complete client-managed config pushed over `CONFIG`: tunnels plus
    /// the effective pool settings and the forced-direct override.
    pub fn config_payload_for(&self, client_id: &str) -> ConfigPayload {
        let tunnels = self
            .tunnels
            .iter()
            .filter(|t| t.client_id == client_id && t.enabled)
            .map(|t| ConfigTunnel {
                name: t.name.clone(),
                // The client only distinguishes the UDP port relay; every
                // other line dials `local` / the ATTACH `upstream`.
                mode: if t.is_port() {
                    "port".to_string()
                } else {
                    "site".to_string()
                },
                local: t.local.clone(),
                proto: if t.is_udp_port() {
                    "udp".to_string()
                } else {
                    String::new()
                },
            })
            .collect();
        let direct = self
            .cfg
            .clients
            .iter()
            .find(|c| c.id == client_id)
            .and_then(|c| c.direct);
        // A push directive is part of the same snapshot: the client applies it
        // right away (no manifest poll) and reports back over `STATS`.
        let update = self
            .cfg
            .clients
            .iter()
            .find(|c| c.id == client_id)
            .and_then(|c| c.update.clone());
        ConfigPayload {
            tunnels,
            pool_target: Some(self.pool_target_for(client_id)),
            pool_max: Some(self.pool_max_for(client_id)),
            direct,
            update,
        }
    }

    pub fn tunnel_online(&self, pool: &Pool, name: &str) -> bool {
        self.tunnel(name)
            .map(|t| t.enabled && pool.is_online(&t.client_id))
            .unwrap_or(false)
    }
}

/// Accept loops serving one entry address in one role (tunnel or public).
struct EntryListener {
    cancel: CancellationToken,
    handles: Vec<JoinHandle<()>>,
}

#[derive(Default)]
struct Listeners {
    /// Tunnel-only entry listeners keyed by their listen address.
    tunnels: HashMap<String, EntryListener>,
    /// Public-only entry listeners keyed by their listen address. One address
    /// serves both HTTP and HTTPS (protocol is sniffed per connection).
    publics: HashMap<String, EntryListener>,
    /// `mode=port` exclusive listeners keyed by tunnel name.
    ports: HashMap<String, PortListener>,
}

/// Trim, sort and dedupe a configured address list.
fn normalize_addrs(list: &[String]) -> Vec<String> {
    let mut out: Vec<String> = list
        .iter()
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Lines that may enter routing, plus per-line errors.
///
/// `side=https backend=plain` requires a managed certificate for every domain
/// (spec v3 §2.1); without one the TLS side stays out of the routing table and
/// the line reports an error. Legacy v2 lines keep the old default-certificate
/// tolerance.
fn routable_tunnels(cfg: &ServerConfig, certs: &CertStore) -> RoutableLines {
    let mut out = RoutableLines {
        routable: Vec::new(),
        unavailable_https: Vec::new(),
        errors: BTreeMap::new(),
    };
    for t in &cfg.tunnels {
        if t.is_site() && t.side() == Some(Side::Https) && !t.backend_tls() && !t.legacy {
            if let Some(d) = t.domains.iter().find(|d| !certs.has_managed(d)) {
                out.errors.insert(
                    t.name.clone(),
                    format!("cert_missing: no certificate for {d}"),
                );
                // Keep the line as a routing marker: TLS for this host must
                // fail closed instead of falling back to `default_cert` +
                // plaintext Host routing.
                out.unavailable_https.push(t.clone());
                continue;
            }
        }
        out.routable.push(t.clone());
    }
    out
}

/// Output of [`routable_tunnels`].
struct RoutableLines {
    /// Lines that may serve traffic.
    routable: Vec<TunnelCfg>,
    /// Declared `https` sides that cannot be served (kept as TLS fail markers).
    unavailable_https: Vec<TunnelCfg>,
    /// Per-line error reported in `port_errors`.
    errors: BTreeMap<String, String>,
}

/// Number of accept loops (SO_REUSEPORT fans connections out across them).
fn accept_loops() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, crate::tuning::ACCEPT_LOOPS_MAX)
}

/// Bind `n` listeners on the same address with a large backlog; when `n > 1`
/// `SO_REUSEPORT` is set so each loop has its own accept queue.
fn bind_listeners(addr: &str, n: usize) -> std::io::Result<Vec<TcpListener>> {
    let mut out = Vec::new();
    for _ in 0..n {
        match crate::util::bind_listener_socket(addr, 4096, n > 1) {
            Ok(l) => out.push(l),
            Err(e) => {
                if out.is_empty() {
                    return Err(e);
                }
                break;
            }
        }
    }
    Ok(out)
}

/// Decrements the per-client borrow waiter count on every exit path,
/// including cancellation/drop of the acquire future.
struct WaitGuard<'a> {
    state: &'a ServerState,
    client_id: &'a str,
}

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        self.state.pool.end_borrow_wait(self.client_id);
    }
}

pub struct ServerState {
    pub started_at: u64,
    active: RwLock<Arc<ActiveConfig>>,
    pub pool: Arc<Pool>,
    pub stats: Arc<StatsStore>,
    listeners: Mutex<Listeners>,
    port_errors: Mutex<HashMap<String, String>>,
    /// Last known state of every entry address, published in `stats`.
    entry_state: Mutex<Vec<EntrySnapshot>>,
    /// Last self-update report each client pushed over `STATS`, merged into
    /// that client's snapshot so the console can show it.
    client_updates: Mutex<HashMap<String, crate::proto::ClientUpdateReport>>,
    control_conns: Mutex<Vec<mpsc::UnboundedSender<String>>>,
    pub shutdown: CancellationToken,
    log_seq: AtomicU64,
    /// Downstream (public) connection budget (C2). One permit is acquired
    /// before accepting and held for the connection lifetime.
    pub(crate) public_conns: Arc<Semaphore>,
    /// Downstream connections rejected because `public_conns` was exhausted.
    pub(crate) public_rejected: AtomicU64,
}

impl ServerState {
    pub fn new() -> Arc<ServerState> {
        tls::init_crypto_provider();
        crate::tuning::init_stats_enabled();
        // One line so operators can tell which relay path is active: splice is
        // only worth it when the kernel actually granted a >=64 KiB pipe after
        // the startup F_SETPIPE_SZ attempt (containers usually deny it).
        let splice = crate::splice::diagnostics();
        tracing::info!(
            requested = splice.requested,
            effective = splice.effective,
            enabled = splice.enabled,
            "data plane relay path"
        );
        let public_max = crate::tuning::public_max_conns();
        let public_idle_sec = crate::tuning::public_idle_timeout()
            .map(|d| d.as_secs())
            .unwrap_or(0);
        tracing::info!(
            public_max,
            public_idle_sec,
            upstream_max = crate::tuning::upstream_max_per_tunnel(),
            "connection budgets"
        );
        let public_conns = Arc::new(Semaphore::new(public_max));
        Arc::new(ServerState {
            started_at: now_unix(),
            active: RwLock::new(Arc::new(ActiveConfig {
                cfg: ServerConfig::default(),
                routes: RouteTable::default(),
                certs: CertStore::default(),
                tokens: HashMap::new(),
                tunnels: Vec::new(),
                client_ids: Vec::new(),
                pool_target: crate::config::default_pool_target(),
                pool_max: crate::config::default_pool_max(),
                reuse_max: crate::config::default_reuse_max(),
                heartbeat_sec: crate::config::default_heartbeat_sec(),
                allow_plain_token: true,
            })),
            pool: Arc::new(Pool::default()),
            stats: Arc::new(StatsStore::default()),
            listeners: Mutex::new(Listeners::default()),
            port_errors: Mutex::new(HashMap::new()),
            entry_state: Mutex::new(Vec::new()),
            client_updates: Mutex::new(HashMap::new()),
            control_conns: Mutex::new(Vec::new()),
            shutdown: CancellationToken::new(),
            log_seq: AtomicU64::new(0),
            public_conns,
            public_rejected: AtomicU64::new(0),
        })
    }

    pub fn active(&self) -> Arc<ActiveConfig> {
        self.active
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Bind the default entry addresses (tunnel 5000, public 80/443). Failures
    /// are non-fatal: the control plane's `apply` will bind the real addresses.
    pub async fn start(self: &Arc<Self>) {
        if let Err(e) = self.apply(ServerConfig::default()).await {
            tracing::warn!(code = %e.code, message = %e.message, "initial listener bind failed");
        }
    }

    /// Hot-apply a full configuration (§3). Returns per-tunnel port binding
    /// errors (`mode=port`); everything else still applies.
    pub async fn apply(
        self: &Arc<Self>,
        mut cfg: ServerConfig,
    ) -> Result<BTreeMap<String, String>, ApplyError> {
        // Legacy v2 `mode` input is expanded into v3 line entries first; the
        // routing engine below only ever sees `kind/side/backend`.
        cfg.expand_legacy_tunnels();
        // --- validate + derive -------------------------------------------
        for t in &cfg.tunnels {
            if t.name.is_empty() {
                return Err(ApplyError::new("invalid_config", "tunnel with empty name"));
            }
            if t.is_site() {
                if t.domains.is_empty() {
                    return Err(ApplyError::new(
                        "invalid_config",
                        format!("site {}: no domains", t.name),
                    ));
                }
                let Some(side) = t.side() else {
                    return Err(ApplyError::new(
                        "invalid_config",
                        format!("site {}: missing side", t.name),
                    ));
                };
                if side == Side::Https && t.backend.is_none() {
                    return Err(ApplyError::new(
                        "invalid_config",
                        format!("site {}: https side needs backend", t.name),
                    ));
                }
                if side == Side::Https
                    && matches!(t.backend, Some(Backend::Tls))
                    && (t.tls_verify.is_some() || t.tls_sni.is_some())
                {
                    return Err(ApplyError::new(
                        "invalid_config",
                        format!(
                            "site {}: https passthrough does not accept tls_verify/tls_sni",
                            t.name
                        ),
                    ));
                }
            } else if !t.is_port() {
                return Err(ApplyError::new(
                    "invalid_config",
                    format!("tunnel {}: unknown kind", t.name),
                ));
            }
        }
        let certs =
            CertStore::build(&cfg).map_err(|e| ApplyError::new("cert_error", format!("{e:#}")))?;
        let RoutableLines {
            routable,
            unavailable_https,
            errors: mut port_errors,
        } = routable_tunnels(&cfg, &certs);
        let routes = RouteTable::build_full(&routable, &unavailable_https);
        let tokens: HashMap<String, String> = cfg
            .clients
            .iter()
            .map(|c| (c.id.clone(), c.token.clone()))
            .collect();
        let client_ids: Vec<String> = cfg.clients.iter().map(|c| c.id.clone()).collect();

        let port_range = ports::parse_port_range(&cfg.port_range)
            .map_err(|e| ApplyError::new("invalid_config", e))?;

        // Ports a `mode=port` tunnel may never claim: every entry address.
        let reserved = reserved_ports(&cfg);

        let active = Arc::new(ActiveConfig {
            pool_target: cfg.pool_target.max(1),
            pool_max: cfg.pool_max.max(1),
            reuse_max: cfg.reuse_max.max(1),
            heartbeat_sec: cfg.heartbeat_sec.max(1),
            allow_plain_token: cfg.allow_plain_token,
            cfg: cfg.clone(),
            routes,
            certs,
            tokens,
            tunnels: cfg.tunnels.clone(),
            client_ids: client_ids.clone(),
        });

        // --- stats + pools ------------------------------------------------
        let names: Vec<String> = cfg.tunnels.iter().map(|t| t.name.clone()).collect();
        self.stats.sync(&names);
        // Mark `proto=udp` port tunnels in the snapshot so the console does not
        // treat them as TCP pool tunnels.
        for t in &cfg.tunnels {
            let proto = if t.is_udp_port() { "udp" } else { "" };
            self.stats.get_or_create(&t.name).set_proto(proto);
        }

        // --- kind=port exclusive listeners ---------------------------------
        // name, addr, client_id, udp
        let mut desired_ports: Vec<(String, String, String, bool)> = Vec::new();
        for t in &cfg.tunnels {
            if !t.is_port() {
                continue;
            }
            if !t.enabled {
                continue;
            }
            let (addr, port) = match (t.port_addr(), t.bind_port) {
                (Some(a), Some(p)) => (a, p),
                _ => {
                    port_errors.insert(
                        t.name.clone(),
                        "bind_failed: missing or invalid bind_port".to_string(),
                    );
                    continue;
                }
            };
            if port == 0 {
                port_errors.insert(
                    t.name.clone(),
                    "bind_failed: missing or invalid bind_port".to_string(),
                );
                continue;
            }
            if reserved.contains(&port) {
                port_errors.insert(
                    t.name.clone(),
                    format!(
                        "port_reserved: {port} 是入口（entry）地址占用的端口，port 模式不能占用"
                    ),
                );
                continue;
            }
            if let Some((lo, hi)) = port_range {
                if port < lo || port > hi {
                    port_errors.insert(t.name.clone(), "port_not_allowed".to_string());
                    continue;
                }
            }
            desired_ports.push((t.name.clone(), addr, t.client_id.clone(), t.is_udp_port()));
        }
        {
            let mut old = {
                let mut l = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::take(&mut l.ports)
            };
            let mut kept: HashMap<String, PortListener> = HashMap::new();
            // (name, addr, client_id, udp, listener this tunnel ran before)
            let mut pending: Vec<(String, String, String, bool, Option<PortListener>)> = Vec::new();
            for (name, addr, client_id, udp) in desired_ports {
                let proto = if udp { "udp" } else { "tcp" };
                match old.remove(&name) {
                    // Same address and protocol: keep the running listener.
                    Some(pl) if pl.addr == addr && pl.proto == proto => {
                        kept.insert(name, pl);
                    }
                    old_pl => pending.push((name, addr, client_id, udp, old_pl)),
                }
            }
            // Bind the new address FIRST. Only once it is bound is the old
            // listener of that tunnel stopped, so a failed bind leaves the
            // previous listener (and its port) serving instead of leaving the
            // tunnel with no listener at all.
            let mut failed: Vec<(
                String,
                String,
                String,
                bool,
                Option<PortListener>,
                std::io::Error,
            )> = Vec::new();
            for (name, addr, client_id, udp, old_pl) in pending {
                match ports::bind_port(&addr, udp) {
                    Ok(listener) => {
                        let spawned = self.spawn_port(name.clone(), addr, client_id, listener);
                        tracing::info!(tunnel = %name, addr = %spawned.addr, "port tunnel listening");
                        if let Some(pl) = old_pl {
                            // The replacement is up; retire the replaced one.
                            pl.cancel.cancel();
                            let _ = pl.handle.await;
                        }
                        kept.insert(name, spawned);
                    }
                    Err(e) => failed.push((name, addr, client_id, udp, old_pl, e)),
                }
            }
            // A bind can lose to one of *our own* listeners that is about to
            // be stopped (two port tunnels swapping ports in one apply): stop
            // that listener and retry once. Any other failure keeps the old
            // listener of the tunnel serving and records `bind_failed`.
            for (name, addr, client_id, udp, old_pl, err) in failed {
                let owner = old
                    .iter()
                    .find(|(_, pl)| pl.addr == addr)
                    .map(|(n, _)| n.clone());
                let attempt = match owner {
                    Some(owner) => {
                        if let Some(pl) = old.remove(&owner) {
                            pl.cancel.cancel();
                            let _ = pl.handle.await;
                        }
                        ports::bind_port(&addr, udp)
                    }
                    None => Err(err),
                };
                match attempt {
                    Ok(listener) => {
                        let spawned = self.spawn_port(name.clone(), addr, client_id, listener);
                        tracing::info!(tunnel = %name, addr = %spawned.addr, "port tunnel listening");
                        if let Some(pl) = old_pl {
                            pl.cancel.cancel();
                            let _ = pl.handle.await;
                        }
                        kept.insert(name, spawned);
                    }
                    Err(e) => {
                        port_errors.insert(name.clone(), format!("bind_failed: {e}"));
                        if let Some(pl) = old_pl {
                            // Still serving its previous port.
                            kept.insert(name, pl);
                        }
                    }
                }
            }
            // Tunnels that vanished (removed, disabled or no longer port mode).
            for (_, pl) in old {
                pl.cancel.cancel();
                let _ = pl.handle.await;
            }
            let mut l = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
            l.ports = kept;
        }
        {
            let mut pe = self.port_errors.lock().unwrap_or_else(|e| e.into_inner());
            pe.clear();
            for (k, v) in &port_errors {
                pe.insert(k.clone(), v.clone());
            }
        }

        // --- swap config --------------------------------------------------
        // After the ports section: a failed apply must not swap a configuration
        // that has no listener behind it into `active`.
        *self.active.write().unwrap_or_else(|e| e.into_inner()) = active.clone();

        // --- entry listeners (best-effort, per address, per role) ----------
        // Tunnel and public addresses are separate protocol boundaries. Each
        // group does its own "bind new before stopping old" diff; one address
        // failing to bind only lands in the snapshot, the rest still applies.
        let tunnel_addrs = normalize_addrs(&cfg.tunnel_listen);
        let mut public_addrs = normalize_addrs(&cfg.public_listen);
        // Same address in both lists: the tunnel group (declared first) wins.
        let tunnel_set: std::collections::HashSet<&String> = tunnel_addrs.iter().collect();
        let mut duplicates = Vec::new();
        public_addrs.retain(|addr| {
            if tunnel_set.contains(addr) {
                duplicates.push(addr.clone());
                false
            } else {
                true
            }
        });
        for addr in duplicates {
            tracing::warn!(
                listen = %addr,
                "address appears in both tunnel_listen and public_listen; using tunnel role"
            );
            self.log_event(
                "warn",
                &format!("entry {addr} listed in both roles; using tunnel"),
            );
        }

        let (old_tunnels, old_publics) = {
            let mut l = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
            (
                std::mem::take(&mut l.tunnels),
                std::mem::take(&mut l.publics),
            )
        };
        let (tunnels, mut entry_snapshot) = self
            .sync_entry_group(EntryRole::Tunnel, old_tunnels, &tunnel_addrs)
            .await;
        let (publics, public_snapshot) = self
            .sync_entry_group(EntryRole::Public, old_publics, &public_addrs)
            .await;
        entry_snapshot.extend(public_snapshot);
        // Snapshot ordering contract: by role, then by address.
        entry_snapshot.sort_by(|a, b| {
            (a.role.as_str(), a.addr.as_str()).cmp(&(b.role.as_str(), b.addr.as_str()))
        });
        {
            let mut l = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
            l.tunnels = tunnels;
            l.publics = publics;
        }
        *self.entry_state.lock().unwrap_or_else(|e| e.into_inner()) = entry_snapshot;

        // --- nudge clients to rebuild their idle pools --------------------
        for id in &client_ids {
            self.maybe_replenish(id, true);
        }

        // --- push CONFIG to connected clients -----------------------------
        for c in &cfg.clients {
            if let Some(tx) = self.pool.control_tx(&c.id) {
                if let Ok(frame) =
                    Frame::json(FrameType::Config, 0, &active.config_payload_for(&c.id))
                {
                    let _ = tx.send(frame);
                }
            }
        }
        Ok(port_errors)
    }

    /// Spawn the accept/recv loop for one `mode=port` listener and wrap it.
    fn spawn_port(
        self: &Arc<Self>,
        name: String,
        addr: String,
        client_id: String,
        bind: ports::PortBind,
    ) -> PortListener {
        let cancel = CancellationToken::new();
        ports::spawn_port_listener(addr, bind, self.clone(), name, client_id, cancel)
    }

    /// Diff one role's entry listeners: bind new addresses first, then stop
    /// addresses that are no longer wanted. A bind failure is recorded in the
    /// returned snapshot and does not prevent the group from applying.
    async fn sync_entry_group(
        self: &Arc<Self>,
        role: EntryRole,
        old: HashMap<String, EntryListener>,
        wanted: &[String],
    ) -> (HashMap<String, EntryListener>, Vec<EntrySnapshot>) {
        let mut current = old;
        let mut errors: HashMap<String, String> = HashMap::new();
        for addr in wanted {
            if current.contains_key(addr) {
                continue;
            }
            match bind_listeners(addr, accept_loops()) {
                Ok(listeners) => {
                    current.insert(addr.clone(), self.spawn_entry(listeners, role));
                    tracing::info!(listen = %addr, role = role.as_str(), "entry listening");
                    self.log_event(
                        "info",
                        &format!("entry listening on {addr} ({})", role.as_str()),
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        listen = %addr,
                        role = role.as_str(),
                        error = %e,
                        "entry listener bind failed"
                    );
                    self.log_event("warn", &format!("entry {addr}: {e}"));
                    errors.insert(addr.clone(), format!("bind_failed: {e}"));
                }
            }
        }
        // Addresses dropped from this role stop only after new ones are up.
        let stale: Vec<String> = current
            .keys()
            .filter(|addr| !wanted.contains(addr))
            .cloned()
            .collect();
        for addr in stale {
            if let Some(old) = current.remove(&addr) {
                old.cancel.cancel();
                for h in old.handles {
                    let _ = h.await;
                }
                tracing::info!(listen = %addr, role = role.as_str(), "entry stopped");
                self.log_event("info", &format!("entry stopped {addr} ({})", role.as_str()));
            }
        }
        let snapshots = wanted
            .iter()
            .map(|addr| match errors.get(addr) {
                Some(err) => EntrySnapshot {
                    addr: addr.clone(),
                    role,
                    listening: false,
                    error: err.clone(),
                },
                None => EntrySnapshot {
                    addr: addr.clone(),
                    role,
                    listening: current.contains_key(addr),
                    error: String::new(),
                },
            })
            .collect();
        (current, snapshots)
    }

    /// Spawn the accept loops for one entry address in the given role.
    fn spawn_entry(
        self: &Arc<Self>,
        listeners: Vec<TcpListener>,
        role: EntryRole,
    ) -> EntryListener {
        let cancel = CancellationToken::new();
        let mut handles = Vec::new();
        for listener in listeners {
            let st = self.clone();
            let c = cancel.clone();
            handles.push(tokio::spawn(async move {
                match role {
                    EntryRole::Tunnel => gateway::run_tunnel_entry(listener, st, c).await,
                    EntryRole::Public => gateway::run_public_entry(listener, st, c).await,
                }
            }));
        }
        EntryListener { cancel, handles }
    }

    /// Borrow one work connection, waiting for the client to supply a fresh
    /// one when the pool is momentarily empty (frp-style pool wait).
    ///
    /// The first miss registers a waiter, immediately sends `NEED_WORK`
    /// (forced past the 100 ms debounce), and waits on the pool's refill
    /// notification for at most [`crate::tuning::BORROW_WAIT_TIMEOUT`]. Every
    /// new waiter increases the requested count so a burst asks for one fresh
    /// work connection per concurrent request, capped by `pool_max`.
    pub async fn acquire(
        &self,
        client_id: &str,
        tunnel: &str,
        mode: &str,
        proto: &str,
        upstream: Option<&str>,
    ) -> Result<Borrowed, PierceError> {
        let pool_max = self.active().pool_max_for(client_id);
        let notify = self.pool.refill_waiter(client_id);
        let session_cancel = self.pool.session_token(client_id);
        let mut wait_started: Option<Instant> = None;
        let mut wait_guard: Option<WaitGuard<'_>> = None;

        loop {
            // Arm the wakeup *before* checking the pool. `notify_waiters()`
            // leaves no permit, so a work connection registered between a
            // failed borrow and the wait must still wake this waiter.
            let notified = notify.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();

            match self
                .pool
                .borrow(client_id, tunnel, mode, proto, upstream)
                .await
            {
                Ok(b) => {
                    drop(wait_guard.take());
                    if let Some(t0) = wait_started {
                        let us = t0.elapsed().as_micros() as u64;
                        self.pool.note_borrow_wait(client_id, us);
                    } else {
                        self.pool.note_borrow_hit(client_id);
                    }
                    return Ok(b);
                }
                Err(e) => {
                    if wait_started.is_none() {
                        match self.pool.begin_borrow_wait(client_id, pool_max) {
                            Ok(()) => {
                                wait_guard = Some(WaitGuard {
                                    state: self,
                                    client_id,
                                });
                                wait_started = Some(Instant::now());
                            }
                            Err(crate::server::pool::WaitReject::TooManyWaiters) => {
                                tracing::warn!(
                                    client_id,
                                    "borrow waiter limit reached; failing fast"
                                );
                                return Err(PierceError::Busy);
                            }
                            Err(crate::server::pool::WaitReject::AtCapacity) => {
                                tracing::debug!(
                                    client_id,
                                    pool_max,
                                    "pool at capacity; not waiting for a work connection"
                                );
                                return Err(PierceError::Busy);
                            }
                        }
                    }
                    // Reconcile on every failed pass: new waiters and
                    // consumed pending counts both change the shortfall.
                    self.maybe_replenish(client_id, true);

                    let start = wait_started.expect("wait started above");
                    let deadline = start + crate::tuning::BORROW_WAIT_TIMEOUT;
                    let now = Instant::now();
                    if now >= deadline {
                        let us = start.elapsed().as_micros() as u64;
                        drop(wait_guard.take());
                        self.pool.note_borrow_wait(client_id, us);
                        self.pool.note_borrow_timeout(client_id);
                        tracing::debug!(
                            client_id,
                            waited_ms = us / 1000,
                            "borrow wait timed out; pool still empty"
                        );
                        return Err(e);
                    }

                    let remaining = deadline.saturating_duration_since(now);
                    let woke = match &session_cancel {
                        Some(tok) => {
                            tokio::select! {
                                _ = &mut notified => true,
                                _ = tokio::time::sleep(remaining) => false,
                                _ = tok.cancelled() => {
                                    let us = start.elapsed().as_micros() as u64;
                                    drop(wait_guard.take());
                                    self.pool.note_borrow_wait(client_id, us);
                                    tracing::debug!(
                                        client_id,
                                        "borrow wait cancelled: client session ended"
                                    );
                                    return Err(PierceError::NoIdle);
                                }
                            }
                        }
                        None => {
                            tokio::select! {
                                _ = &mut notified => true,
                                _ = tokio::time::sleep(remaining) => false,
                            }
                        }
                    };
                    if !woke {
                        let us = start.elapsed().as_micros() as u64;
                        drop(wait_guard.take());
                        self.pool.note_borrow_wait(client_id, us);
                        self.pool.note_borrow_timeout(client_id);
                        tracing::debug!(
                            client_id,
                            waited_ms = us / 1000,
                            "borrow wait timed out; pool still empty"
                        );
                        return Err(e);
                    }
                    // 1 ms floor: notifications arrive one per registered work
                    // connection; avoid a tight retry storm while still waking
                    // well before any polling interval.
                    let floor = Duration::from_millis(1);
                    let since = now.elapsed();
                    if since < floor {
                        let left = deadline.saturating_duration_since(Instant::now());
                        if !left.is_zero() {
                            tokio::time::sleep((floor - since).min(left)).await;
                        }
                    }
                }
            }
        }
    }

    /// Borrow a work connection and make sure it is still alive before the
    /// request is written to it (§12 C7).
    ///
    /// A ready-pool connection whose backend closed it while it idled is
    /// readable-EOF; dropping it and borrowing once more turns that failure
    /// into a success. Anything the backend sent first (an SSH banner, a TLS
    /// alert) is kept as the stream prefix so it is not lost.
    pub async fn acquire_live(
        &self,
        client_id: &str,
        tunnel: &str,
        mode: &str,
        proto: &str,
        upstream: Option<&str>,
    ) -> Result<Borrowed, PierceError> {
        for attempt in 0..2 {
            let Borrowed { io, lease, cancel } = self
                .acquire(client_id, tunnel, mode, proto, upstream)
                .await?;
            let (early, dead, raw) = crate::relay::probe_now(io).await;
            if dead {
                drop(lease);
                if attempt == 0 {
                    continue;
                }
                // The second connection is dead too: the caller counts it as
                // an error rather than retrying forever.
                return Err(PierceError::NoIdle);
            }
            return Ok(Borrowed {
                io: crate::io::PrefixedStream::new(early, raw),
                lease,
                cancel,
            });
        }
        Err(PierceError::NoIdle)
    }

    /// Top the client's idle pool back up to `pool_target` (§1.2.4).
    ///
    /// Reconciliation instead of a low-water trigger: each borrow removes one
    /// connection, so the shortfall is measured against `pool_target` (the old
    /// advisory watermark never fired at its 8/32 ratio).
    ///
    /// Periodic repair for lost `NEED_WORK` batches (F2).
    ///
    /// A client dial failure has no reply; after `REFILL_REPAIR_AFTER` (one
    /// local dial timeout) the still-missing amount is re-sent once per repair
    /// window, capped per batch. The amount is recomputed from the normal
    /// reconcile balance and replaces `pending_refill` (never doubles it).
    pub fn repair_pending_refills(&self) {
        self.repair_pending_refills_at(now_ms());
    }

    fn repair_pending_refills_at(&self, now: u64) {
        let active = self.active();
        let after_ms = crate::tuning::REFILL_REPAIR_AFTER.as_millis() as u64;
        for client_id in self.pool.clients_with_pending() {
            let target = active.pool_target_for(&client_id);
            let pool_max = active.pool_max_for(&client_id);
            let Some(tx) = self.pool.control_tx(&client_id) else {
                continue;
            };
            let Some(count) = self.pool.repair_refill(
                &client_id,
                target,
                pool_max,
                now,
                after_ms,
                crate::tuning::REFILL_MAX_REPAIRS,
            ) else {
                continue;
            };
            if let Ok(f) = Frame::json(FrameType::NeedWork, 0, &NeedWorkPayload { count }) {
                let _ = tx.send(f);
            }
        }
    }

    pub fn maybe_replenish(&self, client_id: &str, force: bool) {
        let active = self.active();
        let pool_target = active.pool_target_for(client_id);
        let pool_max = active.pool_max_for(client_id);
        let now = now_ms();
        // 100 ms debounce: the pool must be able to refill faster than requests
        // drain it, otherwise every burst ends in timeouts.
        if !force && !self.pool.allow_need_work(client_id, now, 100) {
            return;
        }
        let Some(count) = self
            .pool
            .reconcile_refill(client_id, pool_target, pool_max, now)
        else {
            return;
        };
        if let Some(tx) = self.pool.control_tx(client_id) {
            if let Ok(f) = Frame::json(FrameType::NeedWork, 0, &NeedWorkPayload { count }) {
                let _ = tx.send(f);
            }
        }
    }

    /// `StatsSnapshot` (§3) with fields in contract order.
    pub fn snapshot(&self) -> StatsSnapshot {
        let active = self.active();
        let mut clients = self.pool.snapshot(&active.client_ids);
        // Attach the last self-update report each client pushed (if any).
        {
            let updates = self
                .client_updates
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (id, c) in clients.iter_mut() {
                if let Some(r) = updates.get(id) {
                    c.update = Some(r.clone());
                }
            }
        }
        // The pool keys the reuse state by tunnel; the per-client number is the
        // sum over the tunnels that client owns (C5).
        for t in &active.tunnels {
            if let Some(c) = clients.get_mut(&t.client_id) {
                c.reuse_conns += self.pool.reuse_count(&t.name);
            }
        }
        let mut active_streams: u32 = active
            .client_ids
            .iter()
            .map(|c| self.pool.active_streams(c))
            .sum();
        for id in clients.keys() {
            if !active.client_ids.contains(id) {
                active_streams += self.pool.active_streams(id);
            }
        }
        let pool = self.pool.clone();
        let active2 = active.clone();
        let port_errors = self
            .port_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let tunnels = self.stats.snapshot(&|name| {
            let err = port_errors.get(name).cloned().unwrap_or_default();
            let online = match active2.tunnel(name) {
                Some(t) if !t.enabled => false,
                Some(t) if t.is_port() => err.is_empty() && pool.is_online(&t.client_id),
                Some(t) => pool.is_online(&t.client_id),
                None => false,
            };
            (online, err)
        });
        let (splice_conns, copy_conns) = self.stats.path_totals();
        let relay = RelaySnapshot {
            splice_enabled: crate::relay::splice_usable(),
            pipe_capacity: crate::splice::pipe_capacity() as u64,
            splice_conns,
            copy_conns,
        };
        let now = now_unix();
        StatsSnapshot {
            ts: now,
            uptime_sec: now.saturating_sub(self.started_at),
            entry: self
                .entry_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            active_streams,
            relay,
            rejected: self.public_rejected.load(Ordering::Relaxed),
            clients,
            tunnels,
        }
    }

    // ---- control-port push helpers ---------------------------------------

    pub fn register_control_conn(&self, tx: mpsc::UnboundedSender<String>) {
        self.control_conns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tx);
    }

    pub fn unregister_control_conn(&self, tx: &mpsc::UnboundedSender<String>) {
        let mut conns = self.control_conns.lock().unwrap_or_else(|e| e.into_inner());
        conns.retain(|c| !c.same_channel(tx) && !c.is_closed());
    }

    pub fn push_control_line(&self, line: String) {
        let mut conns = self.control_conns.lock().unwrap_or_else(|e| e.into_inner());
        conns.retain(|c| !c.is_closed());
        for c in conns.iter() {
            let _ = c.send(line.clone());
        }
    }

    pub fn push_stats_event(&self) {
        let snap = self.snapshot();
        let line = json!({"event":"stats","stats":snap}).to_string();
        self.push_control_line(line);
    }

    /// Record the self-update report a client just pushed over `STATS`.
    /// An empty report clears the entry again (the shape stays optional).
    pub fn note_client_update(&self, client_id: &str, report: &crate::proto::ClientUpdateReport) {
        let mut map = self
            .client_updates
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if report.state.is_empty() && report.target_version.is_none() && report.error.is_empty() {
            map.remove(client_id);
        } else {
            map.insert(client_id.to_string(), report.clone());
        }
    }

    pub fn log_event(&self, level: &str, msg: &str) {
        self.log_seq.fetch_add(1, Ordering::Relaxed);
        let line = json!({"event":"log","level":level,"msg":msg}).to_string();
        self.push_control_line(line);
    }
}

/// Background pool maintenance: reap idle reused upstream connections (F1)
/// and repair lost `NEED_WORK` batches (F2). Exits with the server token.
pub fn spawn_pool_maintenance(state: Arc<ServerState>, cancel: CancellationToken) {
    tokio::spawn(async move {
        let mut reap = tokio::time::interval(crate::tuning::REUSE_REAP_INTERVAL);
        let mut repair = tokio::time::interval(crate::tuning::REFILL_CHECK_INTERVAL);
        reap.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        repair.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = reap.tick() => {
                    let n = state.pool.reap_reuse();
                    if n > 0 {
                        tracing::debug!(n, "reaped idle reused upstream connections");
                    }
                }
                _ = repair.tick() => state.repair_pending_refills(),
            }
        }
    });
}

/// Periodically push `{"event":"stats"}` to every control connection (every 2s).
pub fn spawn_stats_pusher(state: Arc<ServerState>, cancel: CancellationToken) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(2));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => state.push_stats_event(),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::pool::{RawWorkConn, WorkCmd};
    use bytes::Bytes;

    fn online_client(state: &Arc<ServerState>, client_id: &str) {
        let (tx, _rx) = mpsc::unbounded_channel();
        state
            .pool
            .register_control(client_id, "127.0.0.1:1", "test", tx);
    }

    async fn serve_work(state: &Arc<ServerState>, client_id: &str, dead: bool) {
        let (_id, mut rx) = state.pool.register_work(client_id, Some("web1".into()));
        tokio::spawn(async move {
            if let Some(WorkCmd::Take { reply }) = rx.recv().await {
                let (a, b) = tokio::io::duplex(4096);
                if dead {
                    drop(b);
                } else {
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        drop(b);
                    });
                }
                let _ = reply.send(RawWorkConn {
                    io: Box::new(a),
                    leftover: Bytes::new(),
                });
            }
        });
    }

    #[test]
    fn https_plain_without_managed_cert_stays_out_of_routing() {
        use crate::config::{Backend, Side, TunnelKind};
        let line = TunnelCfg {
            name: "nas#https".into(),
            client_id: "home".into(),
            kind: Some(TunnelKind::Site),
            domains: vec!["nas.example.com".into()],
            side: Some(Side::Https),
            backend: Some(Backend::Plain),
            local: "127.0.0.1:80".into(),
            paths: Vec::new(),
            tls_verify: None,
            tls_sni: None,
            enabled: true,
            bind_port: None,
            bind_addr: None,
            proto: None,
            mode: String::new(),
            path_prefix: String::new(),
            legacy: false,
        };
        let cfg = ServerConfig {
            tunnels: vec![line.clone()],
            ..ServerConfig::default()
        };
        // No managed certificate is configured for the domain (only the
        // process self-signed default), so the TLS side is not routable.
        let certs = CertStore::build(&cfg).expect("certs");
        assert!(!certs.has_managed("nas.example.com"));
        let lines = routable_tunnels(&cfg, &certs);
        assert!(
            lines.routable.is_empty(),
            "TLS side must stay out of routing"
        );
        assert!(
            lines.errors["nas#https"].starts_with("cert_missing"),
            "{:?}",
            lines.errors
        );
        assert_eq!(lines.unavailable_https.len(), 1);
        // The declared-but-unusable https side is a marker: TLS must fail
        // closed rather than fall back to `default_cert` + Host plaintext.
        let routes = crate::server::routing::RouteTable::build_full(
            &lines.routable,
            &lines.unavailable_https,
        );
        let marker = routes
            .lookup_tls("nas.example.com")
            .expect("declared https side must be a marker");
        assert!(marker.tls_unavailable);
        assert_eq!(marker.tunnel, "nas#https");

        // A legacy v2 line keeps the old default-certificate tolerance.
        let mut legacy = line;
        legacy.legacy = true;
        let cfg = ServerConfig {
            tunnels: vec![legacy],
            ..ServerConfig::default()
        };
        let certs = CertStore::build(&cfg).expect("certs");
        let lines = routable_tunnels(&cfg, &certs);
        assert_eq!(lines.routable.len(), 1);
        assert!(lines.unavailable_https.is_empty());
        assert!(lines.errors.is_empty());
    }

    #[tokio::test]
    async fn dead_ready_connection_is_retried_once() {
        let state = ServerState::new();
        online_client(&state, "home");
        serve_work(&state, "home", true).await;
        serve_work(&state, "home", false).await;

        let stats = state.stats.get_or_create("web1");
        let borrowed = state
            .acquire_live("home", "web1", "port", "", None)
            .await
            .expect("the dead connection must be dropped and the live one used");
        assert_eq!(
            stats.errors.load(Ordering::Relaxed),
            0,
            "a retried ready connection must not count as an error"
        );
        drop(borrowed);

        let snap = state.pool.snapshot(&[]);
        assert_eq!(snap["home"].borrow_hits, 2, "{:?}", snap["home"]);
        assert_eq!(snap["home"].borrow_waits, 0, "{:?}", snap["home"]);
    }

    #[tokio::test]
    async fn acquire_waits_then_times_out_when_the_pool_stays_empty() {
        let state = ServerState::new();
        online_client(&state, "home");

        let res = state.acquire("home", "web1", "port", "", None).await;
        assert!(res.is_err(), "an empty pool must eventually time out");

        let snap = state.pool.snapshot(&[]);
        assert_eq!(snap["home"].borrow_hits, 0, "{:?}", snap["home"]);
        assert_eq!(snap["home"].borrow_waits, 1, "{:?}", snap["home"]);
        assert_eq!(snap["home"].borrow_timeouts, 1, "{:?}", snap["home"]);
        assert!(snap["home"].wait_ms_max > 0.0, "{:?}", snap["home"]);
    }

    fn set_pool_limits(state: &Arc<ServerState>, target: u32, max: u32) {
        let cur = state.active();
        let mut cfg = cur.cfg.clone();
        cfg.pool_target = target;
        cfg.pool_max = max;
        *state.active.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(ActiveConfig {
            cfg,
            routes: cur.routes.clone(),
            certs: cur.certs.clone(),
            tokens: cur.tokens.clone(),
            tunnels: cur.tunnels.clone(),
            client_ids: cur.client_ids.clone(),
            pool_target: target,
            pool_max: max,
            reuse_max: cur.reuse_max,
            heartbeat_sec: cur.heartbeat_sec,
            allow_plain_token: cur.allow_plain_token,
        });
    }

    fn spawn_refill_client(
        state: &Arc<ServerState>,
        mut rx: mpsc::UnboundedReceiver<crate::proto::Frame>,
        client_id: &'static str,
    ) {
        let st = state.clone();
        tokio::spawn(async move {
            while let Some(frame) = rx.recv().await {
                if frame.typ != crate::proto::FrameType::NeedWork {
                    continue;
                }
                let count = frame
                    .json_payload::<NeedWorkPayload>()
                    .map(|p| p.count)
                    .unwrap_or(0);
                for _ in 0..count {
                    let (_id, mut wrx) = st.pool.register_work(client_id, Some("web1".into()));
                    tokio::spawn(async move {
                        if let Some(WorkCmd::Take { reply }) = wrx.recv().await {
                            let (a, b) = tokio::io::duplex(64);
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_secs(5)).await;
                                drop(b);
                            });
                            let _ = reply.send(RawWorkConn {
                                io: Box::new(a),
                                leftover: Bytes::new(),
                            });
                        }
                    });
                }
            }
        });
    }

    async fn serve_work_leftover(
        state: &Arc<ServerState>,
        client_id: &str,
        leftover: &'static [u8],
    ) {
        let (_id, mut rx) = state.pool.register_work(client_id, Some("web1".into()));
        tokio::spawn(async move {
            if let Some(WorkCmd::Take { reply }) = rx.recv().await {
                let (a, b) = tokio::io::duplex(4096);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    drop(b);
                });
                let _ = reply.send(RawWorkConn {
                    io: Box::new(a),
                    leftover: Bytes::copy_from_slice(leftover),
                });
            }
        });
    }

    #[tokio::test]
    async fn l7_acquire_live_retries_a_dead_ready_connection() {
        let state = ServerState::new();
        online_client(&state, "home");
        serve_work(&state, "home", true).await;
        serve_work(&state, "home", false).await;

        let borrowed = state
            .acquire_live("home", "web1", "http", "", Some("127.0.0.1:8080"))
            .await
            .expect("the dead connection must be dropped and the live one used");
        drop(borrowed);
        let snap = state.pool.snapshot(&[]);
        assert_eq!(snap["home"].borrow_hits, 2, "{:?}", snap["home"]);
        assert_eq!(snap["home"].borrow_waits, 0, "{:?}", snap["home"]);
    }

    #[tokio::test]
    async fn acquire_live_preserves_probe_prefix() {
        use tokio::io::AsyncReadExt;
        let state = ServerState::new();
        online_client(&state, "home");
        serve_work_leftover(&state, "home", b"EARLY").await;

        let mut borrowed = state
            .acquire_live("home", "web1", "http", "", Some("127.0.0.1:8080"))
            .await
            .expect("the live connection must be borrowed");
        let mut buf = [0u8; 5];
        borrowed.io.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"EARLY", "probe prefix must stay on the stream");
    }

    #[tokio::test]
    async fn lost_need_work_is_repaired_once_then_stops() {
        let state = ServerState::new();
        set_pool_limits(&state, 2, 8);
        let (tx, mut rx) = mpsc::unbounded_channel();
        state
            .pool
            .register_control("home", "127.0.0.1:1", "test", tx);

        // Simulate the original NEED_WORK{2} batch being sent at t=1000 ms.
        assert_eq!(state.pool.reconcile_refill("home", 2, 8, 1_000), Some(2));
        state.repair_pending_refills_at(5_999);
        assert!(rx.try_recv().is_err(), "not due before 5 s");
        state.repair_pending_refills_at(6_000);
        let frame = rx.try_recv().expect("repair frame");
        assert_eq!(frame.typ, FrameType::NeedWork);
        let p: NeedWorkPayload = frame.json_payload().expect("need_work payload");
        assert_eq!(p.count, 2, "repair resends only what is still owed");
        state.repair_pending_refills_at(6_500);
        assert!(rx.try_recv().is_err(), "one repair per repair window");

        // Client recovers: two registrations complete the batch.
        let (_id1, _rx1) = state.pool.register_work("home", Some("web1".into()));
        let (_id2, _rx2) = state.pool.register_work("home", Some("web1".into()));
        assert_eq!(state.pool.reconcile_refill("home", 2, 8, 12_000), None);
        state.repair_pending_refills_at(12_000);
        assert!(rx.try_recv().is_err(), "no repair after recovery");
        let snap = state.pool.snapshot(&[]);
        assert_eq!(snap["home"].work_conns, 2, "pool is back at target");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn many_concurrent_borrows_wake_on_refill() {
        let state = ServerState::new();
        set_pool_limits(&state, 32, 512);
        let (tx, rx) = mpsc::unbounded_channel();
        state
            .pool
            .register_control("home", "127.0.0.1:1", "test", tx);
        spawn_refill_client(&state, rx, "home");

        let mut set = tokio::task::JoinSet::new();
        for _ in 0..200 {
            let st = state.clone();
            set.spawn(async move { st.acquire("home", "web1", "port", "", None).await });
        }
        let mut held = Vec::new();
        while let Some(r) = set.join_next().await {
            if let Ok(Ok(b)) = r {
                held.push(b);
            }
        }
        assert_eq!(held.len(), 200, "all 200 concurrent borrows must be served");
        let snap = state.pool.snapshot(&[]);
        let wait_ms_max = snap["home"].wait_ms_max;
        println!(
            "200 concurrent borrows: wait_ms_max={wait_ms_max} waits={} timeouts={}",
            snap["home"].borrow_waits, snap["home"].borrow_timeouts
        );
        assert!(
            wait_ms_max < 1000.0,
            "event-driven refill must keep wait_ms_max below 1 s, got {wait_ms_max} ({:?})",
            snap["home"]
        );
        drop(held);
    }

    #[tokio::test]
    async fn acquire_gets_a_connection_that_arrives_while_waiting() {
        let state = ServerState::new();
        online_client(&state, "home");

        let st = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            serve_work(&st, "home", false).await;
        });

        let borrowed = state
            .acquire("home", "web1", "port", "", None)
            .await
            .expect("a refill during the wait must satisfy the borrow");
        drop(borrowed);

        let snap = state.pool.snapshot(&[]);
        assert_eq!(snap["home"].borrow_waits, 1, "{:?}", snap["home"]);
        assert_eq!(snap["home"].borrow_timeouts, 0, "{:?}", snap["home"]);
        assert!(snap["home"].wait_ms_avg > 0.0, "{:?}", snap["home"]);
    }
    #[tokio::test]
    async fn target_one_serves_four_concurrent_borrows_by_waiting_for_need_work() {
        let state = ServerState::new();
        set_pool_limits(&state, 1, 4);
        let (tx, rx) = mpsc::unbounded_channel();
        state
            .pool
            .register_control("home", "127.0.0.1:1", "test", tx);
        spawn_refill_client(&state, rx, "home");

        let mut set = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let st = state.clone();
            set.spawn(async move { st.acquire("home", "web1", "port", "", None).await });
        }
        let mut held = Vec::new();
        while let Some(r) = set.join_next().await {
            if let Ok(Ok(b)) = r {
                held.push(b);
            }
        }
        assert_eq!(held.len(), 4, "all four borrows must be served");
        let snap = state.pool.snapshot(&[]);
        assert_eq!(snap["home"].borrow_timeouts, 0, "{:?}", snap["home"]);
        assert!(snap["home"].work_conns <= 4, "{:?}", snap["home"]);
    }

    #[tokio::test]
    async fn acquire_fails_fast_when_pool_max_is_reached() {
        let state = ServerState::new();
        set_pool_limits(&state, 1, 1);
        online_client(&state, "home");
        serve_work(&state, "home", false).await;
        let first = state
            .acquire("home", "web1", "port", "", None)
            .await
            .expect("first borrow takes the only work connection");
        let t0 = Instant::now();
        let err = match state.acquire("home", "web1", "port", "", None).await {
            Ok(_) => panic!("second borrow must fail fast at pool_max"),
            Err(e) => e,
        };
        assert!(
            matches!(err, PierceError::Busy),
            "expected Busy, got {err:?}"
        );
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "at pool_max must not wait: {:?}",
            t0.elapsed()
        );
        drop(first);
    }
}
