//! The pierce-core server: public gateway, tunnel listener and unix control port.

pub mod control;
pub mod gateway;
pub mod ports;
pub mod registry;
pub mod routing;
pub mod stats;
pub mod tls;
pub mod tunnel;

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::config::{ServerConfig, StatsSnapshot, TunnelCfg};
use crate::proto::{ConfigPayload, ConfigTunnel, Frame, FrameType, NeedWorkPayload};
use crate::server::gateway::TunnelPool;
use crate::server::ports::PortListener;
use crate::server::registry::Registry;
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
    /// `pool` (default) or `mux`.
    pub transport: String,
    pub pool_target: u32,
    pub pool_low: u32,
    pub pool_max: u32,
    pub http_idle_per_tunnel: u32,
    pub stream_window: u32,
    pub heartbeat_sec: u64,
}

impl ActiveConfig {
    pub fn tunnel(&self, name: &str) -> Option<&TunnelCfg> {
        self.tunnels.iter().find(|t| t.name == name)
    }

    pub fn tunnel_online(&self, registry: &Registry, name: &str) -> bool {
        self.tunnel(name)
            .map(|t| t.enabled && registry.is_online(&t.client_id))
            .unwrap_or(false)
    }
}

struct ListenerTask {
    addr: String,
    cancel: CancellationToken,
    handles: Vec<JoinHandle<()>>,
}

#[derive(Default)]
struct Listeners {
    gateway: Option<ListenerTask>,
    tunnel: Option<ListenerTask>,
    ports: HashMap<String, PortListener>,
}

/// Number of accept loops (SO_REUSEPORT fans connections out across them).
fn accept_loops() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 4)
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListenerKind {
    Gateway,
    Tunnel,
}

pub struct ServerState {
    pub started_at: u64,
    active: RwLock<Arc<ActiveConfig>>,
    pub registry: Arc<Registry>,
    pub stats: Arc<StatsStore>,
    pools: Mutex<HashMap<String, Arc<TunnelPool>>>,
    listeners: Mutex<Listeners>,
    port_errors: Mutex<HashMap<String, String>>,
    control_conns: Mutex<Vec<mpsc::UnboundedSender<String>>>,
    pub shutdown: CancellationToken,
    log_seq: AtomicU64,
}

impl ServerState {
    pub fn new() -> Arc<ServerState> {
        tls::init_crypto_provider();
        Arc::new(ServerState {
            started_at: now_unix(),
            active: RwLock::new(Arc::new(ActiveConfig {
                cfg: ServerConfig::default(),
                routes: RouteTable::default(),
                certs: CertStore::default(),
                tokens: HashMap::new(),
                tunnels: Vec::new(),
                client_ids: Vec::new(),
                transport: crate::config::default_transport(),
                pool_target: crate::config::default_pool_target(),
                pool_low: crate::config::default_pool_low(),
                pool_max: crate::config::default_pool_max(),
                http_idle_per_tunnel: crate::config::default_http_idle_per_tunnel(),
                stream_window: crate::config::default_stream_window(),
                heartbeat_sec: crate::config::default_heartbeat_sec(),
            })),
            registry: Arc::new(Registry::default()),
            stats: Arc::new(StatsStore::default()),
            pools: Mutex::new(HashMap::new()),
            listeners: Mutex::new(Listeners::default()),
            port_errors: Mutex::new(HashMap::new()),
            control_conns: Mutex::new(Vec::new()),
            shutdown: CancellationToken::new(),
            log_seq: AtomicU64::new(0),
        })
    }

    pub fn active(&self) -> Arc<ActiveConfig> {
        self.active.read().unwrap().clone()
    }

    pub fn pool(&self, tunnel: &str) -> Option<Arc<TunnelPool>> {
        self.pools.lock().unwrap().get(tunnel).cloned()
    }

    /// Bind the default listeners (8443 / 7000). Failures are non-fatal: the
    /// control plane's `apply` will bind the real addresses.
    pub async fn start(self: &Arc<Self>) {
        if let Err(e) = self.apply(ServerConfig::default()).await {
            tracing::warn!(code = %e.code, message = %e.message, "initial listener bind failed");
        }
    }

    /// Hot-apply a full configuration (§3). Returns per-tunnel port binding
    /// errors (`mode=port`); everything else still applies.
    pub async fn apply(
        self: &Arc<Self>,
        cfg: ServerConfig,
    ) -> Result<BTreeMap<String, String>, ApplyError> {
        // --- validate + derive -------------------------------------------
        if !cfg.transport.eq_ignore_ascii_case("pool") && !cfg.transport.eq_ignore_ascii_case("mux") {
            return Err(ApplyError::new(
                "invalid_config",
                format!("unknown transport {:?}", cfg.transport),
            ));
        }
        for t in &cfg.tunnels {
            if !t.is_valid_mode() {
                return Err(ApplyError::new(
                    "invalid_config",
                    format!("tunnel {}: unknown mode {:?}", t.name, t.mode),
                ));
            }
            if t.name.is_empty() {
                return Err(ApplyError::new("invalid_config", "tunnel with empty name"));
            }
        }
        let routes = RouteTable::build(&cfg.tunnels);
        let certs = CertStore::build(&cfg)
            .map_err(|e| ApplyError::new("cert_error", format!("{e:#}")))?;
        let tokens: HashMap<String, String> = cfg
            .clients
            .iter()
            .map(|c| (c.id.clone(), c.token.clone()))
            .collect();
        let client_ids: Vec<String> = cfg.clients.iter().map(|c| c.id.clone()).collect();

        // --- bind changed listeners first (so failure leaves us untouched) --
        let (cur_gw, cur_tl) = {
            let l = self.listeners.lock().unwrap();
            (
                l.gateway.as_ref().map(|t| t.addr.clone()),
                l.tunnel.as_ref().map(|t| t.addr.clone()),
            )
        };
        let new_gw = if cur_gw.as_deref() != Some(cfg.gateway_listen.as_str()) {
            Some(bind_listeners(&cfg.gateway_listen, accept_loops()).map_err(|e| {
                ApplyError::new("bind_failed", format!("gateway {}: {e}", cfg.gateway_listen))
            })?)
        } else {
            None
        };
        let new_tl = if cur_tl.as_deref() != Some(cfg.tunnel_listen.as_str()) {
            Some(bind_listeners(&cfg.tunnel_listen, accept_loops()).map_err(|e| {
                ApplyError::new("bind_failed", format!("tunnel {}: {e}", cfg.tunnel_listen))
            })?)
        } else {
            None
        };
        let port_range = ports::parse_port_range(&cfg.port_range)
            .map_err(|e| ApplyError::new("invalid_config", e))?;

        let active = Arc::new(ActiveConfig {
            transport: cfg.transport.to_ascii_lowercase(),
            pool_target: cfg.pool_target.max(1),
            pool_low: cfg.pool_low,
            pool_max: cfg.pool_max.max(1),
            http_idle_per_tunnel: cfg.http_idle_per_tunnel.max(1),
            stream_window: cfg.stream_window.max(1),
            heartbeat_sec: cfg.heartbeat_sec.max(1),
            cfg: cfg.clone(),
            routes,
            certs,
            tokens,
            tunnels: cfg.tunnels.clone(),
            client_ids: client_ids.clone(),
        });

        // --- swap config --------------------------------------------------
        *self.active.write().unwrap() = active.clone();

        // --- stats + pools ------------------------------------------------
        let names: Vec<String> = cfg.tunnels.iter().map(|t| t.name.clone()).collect();
        self.stats.sync(&names);
        {
            let mut pools = self.pools.lock().unwrap();
            pools.retain(|k, _| names.iter().any(|n| n == k));
            for t in &cfg.tunnels {
                pools.entry(t.name.clone()).or_insert_with(|| {
                    Arc::new(TunnelPool::new(
                        &t.name,
                        self.stats.get_or_create(&t.name),
                        Arc::downgrade(self),
                        active.http_idle_per_tunnel as usize,
                    ))
                });
            }
        }

        // --- mode=port exclusive listeners ---------------------------------
        let mut desired_ports: Vec<(String, String, String)> = Vec::new(); // name, addr, client
        let mut port_errors: BTreeMap<String, String> = BTreeMap::new();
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
            if let Some((lo, hi)) = port_range {
                if port < lo || port > hi {
                    port_errors.insert(t.name.clone(), "port_not_allowed".to_string());
                    continue;
                }
            }
            desired_ports.push((t.name.clone(), addr, t.client_id.clone()));
        }
        {
            let old = {
                let mut l = self.listeners.lock().unwrap();
                std::mem::take(&mut l.ports)
            };
            let mut kept: HashMap<String, PortListener> = HashMap::new();
            let mut stopping: Vec<PortListener> = Vec::new();
            for (name, pl) in old {
                let same = desired_ports
                    .iter()
                    .any(|(n, a, _)| *n == name && *a == pl.addr);
                if same {
                    kept.insert(name, pl);
                } else {
                    stopping.push(pl);
                }
            }
            for pl in stopping {
                pl.cancel.cancel();
                let _ = pl.handle.await;
            }
            for (name, addr, client_id) in desired_ports {
                if kept.contains_key(&name) {
                    continue;
                }
                match ports::bind_port_listener(&addr) {
                    Ok(listener) => {
                        let cancel = CancellationToken::new();
                        let handle = ports::spawn_port_listener(
                            listener,
                            self.clone(),
                            name.clone(),
                            client_id,
                            cancel.clone(),
                        );
                        tracing::info!(tunnel = %name, %addr, "port tunnel listening");
                        kept.insert(
                            name,
                            PortListener {
                                addr,
                                cancel,
                                handle,
                            },
                        );
                    }
                    Err(e) => {
                        port_errors.insert(name, format!("bind_failed: {e}"));
                    }
                }
            }
            let mut l = self.listeners.lock().unwrap();
            l.ports = kept;
        }
        {
            let mut pe = self.port_errors.lock().unwrap();
            pe.clear();
            for (k, v) in &port_errors {
                pe.insert(k.clone(), v.clone());
            }
        }

        // --- listeners ----------------------------------------------------
        if let Some(l) = new_gw {
            self.replace_listener(ListenerKind::Gateway, l, cfg.gateway_listen.clone())
                .await;
            self.log_event("info", &format!("gateway listening on {}", cfg.gateway_listen));
        }
        if let Some(l) = new_tl {
            self.replace_listener(ListenerKind::Tunnel, l, cfg.tunnel_listen.clone())
                .await;
            self.log_event("info", &format!("tunnel listening on {}", cfg.tunnel_listen));
        }

        // --- nudge clients to rebuild their idle pools --------------------
        for id in &client_ids {
            self.maybe_replenish(id, true);
        }

        // --- push CONFIG to connected clients -----------------------------
        for c in &cfg.clients {
            let tunnels: Vec<ConfigTunnel> = cfg
                .tunnels
                .iter()
                .filter(|t| t.client_id == c.id && t.enabled)
                .map(|t| ConfigTunnel {
                    name: t.name.clone(),
                    mode: t.mode.clone(),
                    local: t.local.clone(),
                })
                .collect();
            if let Some(tx) = self.registry.control_tx(&c.id) {
                if let Ok(frame) = Frame::json(
                    FrameType::Config,
                    0,
                    &ConfigPayload {
                        tunnels: tunnels.clone(),
                    },
                ) {
                    let _ = tx.send(frame);
                }
            }
        }
        Ok(port_errors)
    }

    async fn replace_listener(
        self: &Arc<Self>,
        kind: ListenerKind,
        listeners: Vec<TcpListener>,
        addr: String,
    ) {
        let cancel = CancellationToken::new();
        let mut handles = Vec::new();
        for listener in listeners {
            let st = self.clone();
            let c2 = cancel.clone();
            let h = match kind {
                ListenerKind::Gateway => tokio::spawn(async move {
                    gateway::run_gateway(listener, st, c2).await;
                }),
                ListenerKind::Tunnel => tokio::spawn(async move {
                    tunnel::run_tunnel(listener, st, c2).await;
                }),
            };
            handles.push(h);
        }
        let old = {
            let mut l = self.listeners.lock().unwrap();
            let slot = match kind {
                ListenerKind::Gateway => &mut l.gateway,
                ListenerKind::Tunnel => &mut l.tunnel,
            };
            slot.replace(ListenerTask {
                addr,
                cancel,
                handles,
            })
        };
        if let Some(old) = old {
            old.cancel.cancel();
            for h in old.handles {
                let _ = h.await;
            }
        }
    }

    /// Ask a client to build more work connections when its idle pool is low
    /// (§1.2.4). With `force` the pool is topped up to `pool_target`.
    pub fn maybe_replenish(&self, client_id: &str, force: bool) {
        let active = self.active();
        if active.transport != "pool" {
            return;
        }
        let idle = self.registry.idle_count(client_id);
        if !force && idle >= active.pool_low {
            return;
        }
        if idle >= active.pool_target && !force {
            return;
        }
        let count = active.pool_target.saturating_sub(idle);
        if count == 0 {
            return;
        }
        // Debounce: at most one NEED_WORK per second per client (§10 ruling 7).
        if !self.registry.allow_need_work(client_id, now_ms(), 1000) {
            return;
        }
        if let Some(tx) = self.registry.control_tx(client_id) {
            if let Ok(f) = Frame::json(FrameType::NeedWork, 0, &NeedWorkPayload { count }) {
                let _ = tx.send(f);
            }
        }
    }

    /// `StatsSnapshot` (§3) with fields in contract order.
    pub fn snapshot(&self) -> StatsSnapshot {
        let active = self.active();
        let clients = self.registry.snapshot(&active.client_ids);
        let mut active_streams: u32 = active
            .client_ids
            .iter()
            .map(|c| self.registry.active_streams(c))
            .sum();
        for id in clients.keys() {
            if !active.client_ids.contains(id) {
                active_streams += self.registry.active_streams(id);
            }
        }
        let registry = self.registry.clone();
        let active2 = active.clone();
        let port_errors = self.port_errors.lock().unwrap().clone();
        let tunnels = self.stats.snapshot(&|name| {
            let err = port_errors.get(name).cloned().unwrap_or_default();
            let online = match active2.tunnel(name) {
                Some(t) if !t.enabled => false,
                Some(t) if t.is_port() => err.is_empty() && registry.is_online(&t.client_id),
                Some(t) => registry.is_online(&t.client_id),
                None => false,
            };
            (online, err)
        });
        let now = now_unix();
        StatsSnapshot {
            ts: now,
            uptime_sec: now.saturating_sub(self.started_at),
            gateway_listen: active.cfg.gateway_listen.clone(),
            tunnel_listen: active.cfg.tunnel_listen.clone(),
            active_streams,
            clients,
            tunnels,
        }
    }

    // ---- control-port push helpers ---------------------------------------

    pub fn register_control_conn(&self, tx: mpsc::UnboundedSender<String>) {
        self.control_conns.lock().unwrap().push(tx);
    }

    pub fn unregister_control_conn(&self, tx: &mpsc::UnboundedSender<String>) {
        let mut conns = self.control_conns.lock().unwrap();
        conns.retain(|c| !c.same_channel(tx) && !c.is_closed());
    }

    pub fn push_control_line(&self, line: String) {
        let mut conns = self.control_conns.lock().unwrap();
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

    pub fn log_event(&self, level: &str, msg: &str) {
        self.log_seq.fetch_add(1, Ordering::Relaxed);
        let line = json!({"event":"log","level":level,"msg":msg}).to_string();
        self.push_control_line(line);
    }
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
