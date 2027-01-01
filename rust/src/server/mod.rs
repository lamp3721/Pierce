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
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::config::{
    reserved_ports, IngressEntry, IngressSnapshot, RelaySnapshot, ServerConfig, StatsSnapshot,
    TunnelCfg,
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

/// How long a passthrough request waits for the client to refill its pool
/// before giving up (§12 C6). Matches the `mode=http` checkout budget.
const BORROW_WAIT: Duration = Duration::from_secs(2);

/// Everything derived from one `apply`, swapped atomically.
pub struct ActiveConfig {
    pub cfg: ServerConfig,
    pub routes: RouteTable,
    pub certs: CertStore,
    pub tokens: HashMap<String, String>,
    pub tunnels: Vec<TunnelCfg>,
    pub client_ids: Vec<String>,
    pub pool_target: u32,
    pub pool_low: u32,
    pub pool_max: u32,
    pub http_idle_per_tunnel: u32,
    pub heartbeat_sec: u64,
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
                mode: t.mode.clone(),
                local: t.local.clone(),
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

struct ListenerTask {
    addr: String,
    cancel: CancellationToken,
    handles: Vec<JoinHandle<()>>,
}

#[derive(Default)]
struct Listeners {
    gateway: Option<ListenerTask>,
    tunnel: Option<ListenerTask>,
    /// `:80`-style ingress entry (plain HTTP, Host routing). Best-effort bind.
    ingress_http: Option<ListenerTask>,
    /// `:443`-style ingress entry (TLS, SNI routing). Best-effort bind.
    ingress_https: Option<ListenerTask>,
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
    IngressHttp,
    IngressHttps,
}

/// What this `apply` decided for one ingress entry.
enum IngressBind {
    /// Same address as before and the listener still runs: leave it alone.
    Unchanged,
    /// Empty address: the entry is switched off.
    Disabled,
    /// Freshly bound listeners, ready to be served.
    Bound(Vec<TcpListener>),
    /// Binding failed; carries the operator-facing reason.
    Failed(String),
}

impl IngressBind {
    /// Stats entry for this outcome (`addr` is the address we tried to use).
    fn entry(&self, addr: &str) -> IngressEntry {
        match self {
            // Switched off: no address, no listener, no error.
            IngressBind::Disabled => IngressEntry::default(),
            IngressBind::Unchanged | IngressBind::Bound(_) => IngressEntry {
                addr: addr.to_string(),
                listening: true,
                error: String::new(),
            },
            // Same `bind_failed:` prefix as the per-tunnel error field, so the
            // control plane renders both with one formatter.
            IngressBind::Failed(e) => IngressEntry {
                addr: addr.to_string(),
                listening: false,
                error: format!("bind_failed: {e}"),
            },
        }
    }
}

pub struct ServerState {
    pub started_at: u64,
    active: RwLock<Arc<ActiveConfig>>,
    pub pool: Arc<Pool>,
    pub stats: Arc<StatsStore>,
    listeners: Mutex<Listeners>,
    port_errors: Mutex<HashMap<String, String>>,
    /// Last known state of the two ingress entries, published in `stats`.
    ingress: Mutex<IngressSnapshot>,
    /// Last self-update report each client pushed over `STATS`, merged into
    /// that client's snapshot so the console can show it.
    client_updates: Mutex<HashMap<String, crate::proto::ClientUpdateReport>>,
    control_conns: Mutex<Vec<mpsc::UnboundedSender<String>>>,
    pub shutdown: CancellationToken,
    log_seq: AtomicU64,
}

impl ServerState {
    pub fn new() -> Arc<ServerState> {
        tls::init_crypto_provider();
        // One line so operators can tell which relay path is active: splice is
        // only worth it when the kernel gives us a >=64 KiB pipe.
        tracing::info!(
            splice = crate::splice::usable(),
            pipe_capacity = crate::splice::pipe_capacity(),
            "data plane relay path"
        );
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
                pool_low: crate::config::default_pool_low(),
                pool_max: crate::config::default_pool_max(),
                http_idle_per_tunnel: crate::config::default_http_idle_per_tunnel(),
                heartbeat_sec: crate::config::default_heartbeat_sec(),
            })),
            pool: Arc::new(Pool::default()),
            stats: Arc::new(StatsStore::default()),
            listeners: Mutex::new(Listeners::default()),
            port_errors: Mutex::new(HashMap::new()),
            ingress: Mutex::new(IngressSnapshot::default()),
            client_updates: Mutex::new(HashMap::new()),
            control_conns: Mutex::new(Vec::new()),
            shutdown: CancellationToken::new(),
            log_seq: AtomicU64::new(0),
        })
    }

    pub fn active(&self) -> Arc<ActiveConfig> {
        self.active
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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
        let certs =
            CertStore::build(&cfg).map_err(|e| ApplyError::new("cert_error", format!("{e:#}")))?;
        let tokens: HashMap<String, String> = cfg
            .clients
            .iter()
            .map(|c| (c.id.clone(), c.token.clone()))
            .collect();
        let client_ids: Vec<String> = cfg.clients.iter().map(|c| c.id.clone()).collect();

        // --- bind changed listeners first (so failure leaves us untouched) --
        let (cur_gw, cur_tl, cur_ingress_http, cur_ingress_https) = {
            let l = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
            (
                l.gateway.as_ref().map(|t| t.addr.clone()),
                l.tunnel.as_ref().map(|t| t.addr.clone()),
                l.ingress_http.as_ref().map(|t| t.addr.clone()),
                l.ingress_https.as_ref().map(|t| t.addr.clone()),
            )
        };
        let ingress_http_addr = cfg.ingress_http_listen.trim().to_string();
        let ingress_https_addr = cfg.ingress_https_listen.trim().to_string();
        let new_gw = if cur_gw.as_deref() != Some(cfg.gateway_listen.as_str()) {
            Some(
                bind_listeners(&cfg.gateway_listen, accept_loops()).map_err(|e| {
                    ApplyError::new(
                        "bind_failed",
                        format!("gateway {}: {e}", cfg.gateway_listen),
                    )
                })?,
            )
        } else {
            None
        };
        let new_tl = if cur_tl.as_deref() != Some(cfg.tunnel_listen.as_str()) {
            Some(
                bind_listeners(&cfg.tunnel_listen, accept_loops()).map_err(|e| {
                    ApplyError::new("bind_failed", format!("tunnel {}: {e}", cfg.tunnel_listen))
                })?,
            )
        } else {
            None
        };
        // Ingress entries (`:80` / `:443`): an empty address means "switched
        // off"; anything else is a best-effort bind. A port already taken by
        // another web server must not block the rest of the config.
        let prepare_ingress = |addr: &str, running: Option<&str>| -> IngressBind {
            if addr.is_empty() {
                return IngressBind::Disabled;
            }
            if running == Some(addr) {
                return IngressBind::Unchanged;
            }
            match bind_listeners(addr, accept_loops()) {
                Ok(l) => IngressBind::Bound(l),
                Err(e) => IngressBind::Failed(e.to_string()),
            }
        };
        let ingress_http_bind = prepare_ingress(&ingress_http_addr, cur_ingress_http.as_deref());
        let ingress_https_bind = prepare_ingress(&ingress_https_addr, cur_ingress_https.as_deref());
        let port_range = ports::parse_port_range(&cfg.port_range)
            .map_err(|e| ApplyError::new("invalid_config", e))?;

        // Ports a `mode=port` tunnel may never claim: the gateway port plus
        // every ingress address that is actually switched on.
        let reserved = reserved_ports(&cfg);

        let active = Arc::new(ActiveConfig {
            pool_target: cfg.pool_target.max(1),
            pool_low: cfg.pool_low,
            pool_max: cfg.pool_max.max(1),
            http_idle_per_tunnel: cfg.http_idle_per_tunnel.max(1),
            heartbeat_sec: cfg.heartbeat_sec.max(1),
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
            if reserved.contains(&port) {
                port_errors.insert(
                    t.name.clone(),
                    format!(
                        "port_reserved: {port} 是网关或 ingress 入口占用的端口，port 模式不能占用"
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
            desired_ports.push((t.name.clone(), addr, t.client_id.clone()));
        }
        {
            let mut old = {
                let mut l = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::take(&mut l.ports)
            };
            let mut kept: HashMap<String, PortListener> = HashMap::new();
            // (name, addr, client_id, listener this tunnel ran before)
            let mut pending: Vec<(String, String, String, Option<PortListener>)> = Vec::new();
            for (name, addr, client_id) in desired_ports {
                match old.remove(&name) {
                    // Same address: keep the running listener untouched.
                    Some(pl) if pl.addr == addr => {
                        kept.insert(name, pl);
                    }
                    old_pl => pending.push((name, addr, client_id, old_pl)),
                }
            }
            // Bind the new address FIRST. Only once it is bound is the old
            // listener of that tunnel stopped, so a failed bind leaves the
            // previous listener (and its port) serving instead of leaving the
            // tunnel with no listener at all.
            let mut failed: Vec<(String, String, String, Option<PortListener>, std::io::Error)> =
                Vec::new();
            for (name, addr, client_id, old_pl) in pending {
                match ports::bind_port_listener(&addr) {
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
                    Err(e) => failed.push((name, addr, client_id, old_pl, e)),
                }
            }
            // A bind can lose to one of *our own* listeners that is about to
            // be stopped (two port tunnels swapping ports in one apply): stop
            // that listener and retry once. Any other failure keeps the old
            // listener of the tunnel serving and records `bind_failed`.
            for (name, addr, client_id, old_pl, err) in failed {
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
                        ports::bind_port_listener(&addr)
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

        // --- listeners ----------------------------------------------------
        if let Some(l) = new_gw {
            self.replace_listener(ListenerKind::Gateway, l, cfg.gateway_listen.clone())
                .await;
            self.log_event(
                "info",
                &format!("gateway listening on {}", cfg.gateway_listen),
            );
        }
        if let Some(l) = new_tl {
            self.replace_listener(ListenerKind::Tunnel, l, cfg.tunnel_listen.clone())
                .await;
            self.log_event(
                "info",
                &format!("tunnel listening on {}", cfg.tunnel_listen),
            );
        }
        // Ingress: apply the decisions recorded above, then publish the
        // resulting state so the control plane can show it.
        let ingress_snapshot = IngressSnapshot {
            http: ingress_http_bind.entry(&ingress_http_addr),
            https: ingress_https_bind.entry(&ingress_https_addr),
        };
        match ingress_http_bind {
            IngressBind::Unchanged => {}
            IngressBind::Disabled => {
                if cur_ingress_http.is_some() {
                    self.replace_listener(ListenerKind::IngressHttp, Vec::new(), String::new())
                        .await;
                    self.log_event("info", "ingress http disabled");
                }
            }
            IngressBind::Bound(l) => {
                self.replace_listener(ListenerKind::IngressHttp, l, ingress_http_addr.clone())
                    .await;
                self.log_event(
                    "info",
                    &format!("ingress http listening on {ingress_http_addr}"),
                );
            }
            IngressBind::Failed(e) => {
                self.replace_listener(ListenerKind::IngressHttp, Vec::new(), String::new())
                    .await;
                tracing::warn!(listen = %ingress_http_addr, error = %e, "ingress listener bind failed");
                self.log_event("warn", &format!("ingress http {ingress_http_addr}: {e}"));
            }
        }
        match ingress_https_bind {
            IngressBind::Unchanged => {}
            IngressBind::Disabled => {
                if cur_ingress_https.is_some() {
                    self.replace_listener(ListenerKind::IngressHttps, Vec::new(), String::new())
                        .await;
                    self.log_event("info", "ingress https disabled");
                }
            }
            IngressBind::Bound(l) => {
                self.replace_listener(ListenerKind::IngressHttps, l, ingress_https_addr.clone())
                    .await;
                self.log_event(
                    "info",
                    &format!("ingress https listening on {ingress_https_addr}"),
                );
            }
            IngressBind::Failed(e) => {
                self.replace_listener(ListenerKind::IngressHttps, Vec::new(), String::new())
                    .await;
                tracing::warn!(listen = %ingress_https_addr, error = %e, "ingress listener bind failed");
                self.log_event("warn", &format!("ingress https {ingress_https_addr}: {e}"));
            }
        }
        *self.ingress.lock().unwrap_or_else(|e| e.into_inner()) = ingress_snapshot;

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

    /// Spawn the accept loop for one `mode=port` listener and wrap its handle.
    fn spawn_port(
        self: &Arc<Self>,
        name: String,
        addr: String,
        client_id: String,
        listener: TcpListener,
    ) -> PortListener {
        let cancel = CancellationToken::new();
        let handle =
            ports::spawn_port_listener(listener, self.clone(), name, client_id, cancel.clone());
        PortListener {
            addr,
            cancel,
            handle,
        }
    }

    async fn replace_listener(
        self: &Arc<Self>,
        kind: ListenerKind,
        listeners: Vec<TcpListener>,
        addr: String,
    ) {
        let cancel = CancellationToken::new();
        let mut handles = Vec::new();
        let is_gateway = matches!(
            kind,
            ListenerKind::Gateway | ListenerKind::IngressHttp | ListenerKind::IngressHttps
        );
        for listener in listeners {
            let st = self.clone();
            let c2 = cancel.clone();
            let h = if is_gateway {
                tokio::spawn(async move {
                    gateway::run_gateway(listener, st, c2).await;
                })
            } else {
                tokio::spawn(async move {
                    tunnel::run_tunnel(listener, st, c2).await;
                })
            };
            handles.push(h);
        }
        let old = {
            let mut l = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
            let slot = match kind {
                ListenerKind::Gateway => &mut l.gateway,
                ListenerKind::Tunnel => &mut l.tunnel,
                ListenerKind::IngressHttp => &mut l.ingress_http,
                ListenerKind::IngressHttps => &mut l.ingress_https,
            };
            if handles.is_empty() {
                slot.take()
            } else {
                slot.replace(ListenerTask {
                    addr,
                    cancel,
                    handles,
                })
            }
        };
        if let Some(old) = old {
            old.cancel.cancel();
            for h in old.handles {
                let _ = h.await;
            }
        }
    }

    /// Borrow one work connection for a passthrough path, waiting for the
    /// pool to refill when it is momentarily empty (§12 C6).
    ///
    /// Without a wait a pool drained by sequential new connections made every
    /// borrow fail instantly (468 of 500 attempts in the baseline). The wait is
    /// bounded and nudges the client with `NEED_WORK` on every round, so a
    /// burst heals itself instead of failing browser connections.
    pub async fn acquire(
        &self,
        client_id: &str,
        tunnel: &str,
        mode: &str,
    ) -> Result<Borrowed, PierceError> {
        let deadline = Instant::now() + BORROW_WAIT;
        let session_cancel = self.pool.session_token(client_id);
        let mut wait_started: Option<Instant> = None;
        loop {
            match self.pool.borrow(client_id, tunnel, mode).await {
                Ok(b) => {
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
                        wait_started = Some(Instant::now());
                    }
                    if Instant::now() >= deadline {
                        let us = wait_started
                            .map(|t| t.elapsed().as_micros() as u64)
                            .unwrap_or(0);
                        self.pool.note_borrow_wait(client_id, us);
                        self.pool.note_borrow_timeout(client_id);
                        return Err(e);
                    }
                    // Ask for a replacement right away; the pool is dry now.
                    self.maybe_replenish(client_id, true);
                    // A client going offline cancels its session token: stop
                    // waiting instead of making the browser sit out the budget.
                    let sleep = tokio::time::sleep(Duration::from_millis(15));
                    match &session_cancel {
                        Some(tok) => {
                            tokio::select! {
                                _ = sleep => {}
                                _ = tok.cancelled() => {
                                    let us = wait_started
                                        .map(|t| t.elapsed().as_micros() as u64)
                                        .unwrap_or(0);
                                    self.pool.note_borrow_wait(client_id, us);
                                    return Err(PierceError::NoIdle);
                                }
                            }
                        }
                        None => sleep.await,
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
    ) -> Result<Borrowed, PierceError> {
        for attempt in 0..2 {
            let Borrowed { io, lease, cancel } = self.acquire(client_id, tunnel, mode).await?;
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
    /// Reconciliation instead of a low-water trigger: a borrow removes exactly
    /// one connection, and with `pool_low = 8` out of 32 the water mark never
    /// fired, so the pool drained and every request after that failed (§12 C6).
    /// `pool_low` is kept only as an advisory early trigger.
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
            gateway_listen: active.cfg.gateway_listen.clone(),
            tunnel_listen: active.cfg.tunnel_listen.clone(),
            active_streams,
            relay,
            clients,
            tunnels,
            ingress: self
                .ingress
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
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

    #[tokio::test]
    async fn dead_ready_connection_is_retried_once() {
        let state = ServerState::new();
        online_client(&state, "home");
        serve_work(&state, "home", true).await;
        serve_work(&state, "home", false).await;

        let stats = state.stats.get_or_create("web1");
        let borrowed = state
            .acquire_live("home", "web1", "port")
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

        let res = state.acquire("home", "web1", "port").await;
        assert!(res.is_err(), "an empty pool must eventually time out");

        let snap = state.pool.snapshot(&[]);
        assert_eq!(snap["home"].borrow_hits, 0, "{:?}", snap["home"]);
        assert_eq!(snap["home"].borrow_waits, 1, "{:?}", snap["home"]);
        assert_eq!(snap["home"].borrow_timeouts, 1, "{:?}", snap["home"]);
        assert!(snap["home"].wait_ms_max > 0.0, "{:?}", snap["home"]);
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
            .acquire("home", "web1", "port")
            .await
            .expect("a refill during the wait must satisfy the borrow");
        drop(borrowed);

        let snap = state.pool.snapshot(&[]);
        assert_eq!(snap["home"].borrow_waits, 1, "{:?}", snap["home"]);
        assert_eq!(snap["home"].borrow_timeouts, 0, "{:?}", snap["home"]);
        assert!(snap["home"].wait_ms_avg > 0.0, "{:?}", snap["home"]);
    }
}
