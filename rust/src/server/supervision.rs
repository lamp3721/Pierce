//! Entry-listener supervision and pool maintenance tasks.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::config::{EntryRole, EntrySnapshot};
use crate::proto::{Frame, FrameType, NeedWorkPayload};
use crate::server::gateway;
use crate::server::ports::PortListener;
use crate::server::ServerState;
use crate::util::now_ms;

/// Accept loops serving one entry address in one role (tunnel or public).
pub(super) struct EntryListener {
    cancel: CancellationToken,
    handles: Vec<JoinHandle<()>>,
}

#[derive(Default)]
pub(super) struct Listeners {
    /// Tunnel-only entry listeners keyed by their listen address.
    pub(super) tunnels: HashMap<String, EntryListener>,
    /// Public-only entry listeners keyed by their listen address. One address
    /// serves both HTTP and HTTPS (protocol is sniffed per connection).
    pub(super) publics: HashMap<String, EntryListener>,
    /// `kind=port` exclusive listeners keyed by tunnel name.
    pub(super) ports: HashMap<String, PortListener>,
}

/// Trim, sort and dedupe a configured address list.
pub(super) fn normalize_addrs(list: &[String]) -> Vec<String> {
    let mut out: Vec<String> = list
        .iter()
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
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

impl ServerState {
    /// Diff one role's entry listeners: bind new addresses first, then stop
    /// addresses that are no longer wanted. A bind failure is recorded in the
    /// returned snapshot and does not prevent the group from applying.
    pub(super) async fn sync_entry_group(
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
}

impl ServerState {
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

    pub(super) fn repair_pending_refills_at(&self, now: u64) {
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
