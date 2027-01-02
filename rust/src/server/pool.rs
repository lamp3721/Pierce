//! The one connection pool of the data plane.
//!
//! A work connection is always in exactly one of three states:
//! * **ready**  — bound to a tunnel and already dialed to `local` (direct mode),
//! * **idle**   — unattached, generic (needs an optimistic `ATTACH`),
//! * **reuse**  — attached, keep-alive still valid (domain L7 upstream reuse).
//!
//! Everything else (control connections, session tokens, stats snapshots) hangs
//! off the same structure because they share the per-client lock.
//!
//! The single entry point is [`Pool::borrow`] plus [`Pool::put_reuse`] /
//! [`Pool::take_reuse`] for the third state.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::config::ClientSnapshot;
use crate::error::PierceError;
use crate::io::{PrefixedStream, Stream};
use crate::proto::{Frame, FrameType};
use crate::server::gateway::forward::{ConnCounters, HttpSender};
use crate::util::now_unix;

/// How long the server waits for `ATTACH_OK` after sending `ATTACH`.
pub const ATTACH_TIMEOUT: Duration = Duration::from_secs(5);

/// A work connection handed to the gateway in raw (unframed) byte mode.
pub struct RawWorkConn {
    pub io: Box<dyn Stream>,
    /// Bytes already read from the socket that must be replayed first.
    pub leftover: Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachFailure {
    Refused(String),
    Timeout,
    Closed,
}

/// How long the server waits for the socket handover itself (the client never
/// has to confirm anything before bytes flow).
const HANDOVER_TIMEOUT: Duration = Duration::from_secs(2);

/// Commands sent to an idle work connection task.
pub enum WorkCmd {
    /// Bound direct mode: hand the already-dialed socket over, zero frames.
    Take {
        reply: oneshot::Sender<RawWorkConn>,
    },
    /// Multi-tunnel: write `ATTACH`, then hand the socket over immediately
    /// (optimistic: no confirmation is awaited, §1.2.B).
    Attach {
        tunnel: String,
        mode: String,
        /// `"udp"` selects the datagram relay; empty = TCP stream path.
        proto: String,
        /// L7 path split: the client dials this address when present.
        upstream: Option<String>,
        reply: oneshot::Sender<RawWorkConn>,
    },
    Close,
}

/// A work connection handed directly to one FIFO waiter. The waiter turns it
/// into a [`Borrowed`] via [`Pool::borrow_grant`]; if it is dropped before
/// that, the command sender closes and the work task exits.
pub struct WorkGrant {
    pub work_id: u64,
    pub cmd: mpsc::UnboundedSender<WorkCmd>,
    /// `Some(tunnel)` for bound-direct sockets (use `Take`), `None` for
    /// generic idle sockets (use `Attach`).
    pub bound_tunnel: Option<String>,
}

/// One queued borrow waiter, ordered by enqueue time.
struct Waiter {
    id: u64,
    tunnel: String,
    /// `"udp"` waiters never take bound-direct TCP sockets.
    proto: String,
    enqueued: Instant,
    tx: oneshot::Sender<WorkGrant>,
    /// Set once this waiter has been counted in `starve_events` for crossing
    /// the 2× borrow-timeout threshold.
    starve_counted: bool,
}

/// Per-tunnel waiting/starvation bookkeeping, kept on the owning client slot
/// (a tunnel belongs to exactly one client).
#[derive(Debug, Clone, Default)]
struct TunnelWaitState {
    waiters: u32,
    wait_us_max: u64,
    wait_timeouts: u64,
    starve_events: u64,
    starved: bool,
    starve_since_ms: u64,
    /// Wait duration of the most recent timeout; keeps `starved` visible
    /// until this tunnel next gets a connection.
    sticky_timeout_us: u64,
}

/// Snapshot view of one tunnel's waiting/starvation state.
#[derive(Debug, Clone, PartialEq)]
pub struct TunnelWaitSnapshot {
    pub waiters: u32,
    pub wait_ms_max: f64,
    pub wait_timeouts: u64,
    pub starve_events: u64,
    pub starved: bool,
    pub starve_since_ms: u64,
}

/// Result of registering a waiter: the queue id used for cancellation plus
/// the point-to-point grant receiver.
pub struct WaitRegistration {
    pub waiter_id: u64,
    pub rx: oneshot::Receiver<WorkGrant>,
}

/// Owns the registry entry of an attached work connection; dropping it frees
/// the slot (the socket itself is closed when the io handle is dropped).
pub struct WorkLease {
    registry: Arc<Pool>,
    client_id: String,
    work_id: u64,
}

impl Drop for WorkLease {
    fn drop(&mut self) {
        self.registry.work_closed(&self.client_id, self.work_id);
    }
}

/// One borrowed work connection, ready for raw bytes.
pub struct Borrowed {
    pub io: PrefixedStream,
    pub lease: WorkLease,
    /// Cancelled when the owning client's control connection goes away.
    pub cancel: CancellationToken,
}

#[derive(Clone)]
pub struct ControlHandle {
    pub id: u64,
    pub tx: mpsc::UnboundedSender<Frame>,
    pub alive: Arc<AtomicBool>,
}

#[derive(Clone, PartialEq, Eq)]
enum WorkState {
    /// Unattached, generic: needs `ATTACH` before bytes flow.
    Idle,
    /// Unattached, already dialed to the bound tunnel (the tunnel name lives
    /// in the `ready` queue entry, not here).
    Ready,
    Attached,
}

struct WorkEntry {
    id: u64,
    cmd: mpsc::UnboundedSender<WorkCmd>,
    state: WorkState,
}

struct ClientSlot {
    control: Option<ControlHandle>,
    works: Vec<WorkEntry>,
    idle: VecDeque<u64>,
    /// Ready (bound-direct) work connections: `(work_id, tunnel)`. Keeping the
    /// tunnel next to the id lets `pop_ready` match by name without scanning
    /// `works` for every ready entry (A3).
    ready: VecDeque<(u64, String)>,
    /// Per-client FIFO borrow waiters. New work connections are assigned to
    /// the head (oldest compatible) waiter instead of waking everyone.
    wait_queue: VecDeque<Waiter>,
    /// Per-tunnel waiting/starvation state for this client.
    wait_tunnels: HashMap<String, TunnelWaitState>,
    remote_addr: String,
    connected_at: u64,
    version: String,
    /// Cancelled when this client's control connection ends: every attached
    /// work connection watches it and closes (§1.2.8).
    session_cancel: CancellationToken,
    last_need_ms: u64,
    /// Work connections already requested through `NEED_WORK` that have not
    /// registered yet, so one reconciliation does not ask for the same
    /// connection twice (§12 C6).
    pending_refill: u32,
    /// When the current pending batch was first requested (ms).
    pending_since_ms: u64,
    /// How many NEED_WORK repairs were sent for the current batch (capped).
    repair_count: u8,
    /// Once the cap is reached, log it only once instead of every tick.
    repair_limit_logged: bool,
    /// C5 borrow statistics. They live behind the same lock as the slot; a
    /// borrow happens once per connection, never in a hot loop.
    borrow_hits: u64,
    borrow_waits: u64,
    borrow_timeouts: u64,
    /// `Some(true)` = bound-direct work connections, `Some(false)` = generic
    /// multi-tunnel pool, `None` = no work registered yet.
    bound_direct: Option<bool>,
    wait_us_sum: u64,
    wait_us_max: u64,
}

impl Default for ClientSlot {
    fn default() -> Self {
        ClientSlot {
            control: None,
            works: Vec::new(),
            idle: VecDeque::new(),
            ready: VecDeque::new(),
            wait_queue: VecDeque::new(),
            wait_tunnels: HashMap::new(),
            remote_addr: String::new(),
            connected_at: 0,
            version: String::new(),
            session_cancel: CancellationToken::new(),
            last_need_ms: 0,
            pending_refill: 0,
            pending_since_ms: 0,
            repair_count: 0,
            repair_limit_logged: false,
            borrow_hits: 0,
            borrow_waits: 0,
            borrow_timeouts: 0,
            bound_direct: None,
            wait_us_sum: 0,
            wait_us_max: 0,
        }
    }
}

impl ClientSlot {
    /// Recompute per-tunnel waiters/oldest wait and count a starvation event
    /// once for any waiter that crossed 2× `BORROW_WAIT_TIMEOUT`.
    fn recompute_wait(&mut self, tunnel: &str, now: Instant) {
        let mut waiters = 0u32;
        let mut oldest: Option<Duration> = None;
        let mut max_us = 0u64;
        let mut new_starves = 0u64;
        for w in self.wait_queue.iter_mut().filter(|w| w.tunnel == tunnel) {
            let elapsed = now.saturating_duration_since(w.enqueued);
            waiters += 1;
            if oldest.is_none_or(|o| elapsed > o) {
                oldest = Some(elapsed);
            }
            max_us = max_us.max(elapsed.as_micros() as u64);
            if elapsed >= crate::tuning::STARVE_WAIT_TIMEOUT && !w.starve_counted {
                w.starve_counted = true;
                new_starves += 1;
            }
        }
        let st = self.wait_tunnels.entry(tunnel.to_string()).or_default();
        st.waiters = waiters;
        st.wait_us_max = st.wait_us_max.max(max_us);
        st.starve_events += new_starves;
        st.starved = oldest.is_some_and(|d| d >= crate::tuning::STARVE_WAIT_TIMEOUT)
            || st.sticky_timeout_us > 0;
        st.starve_since_ms = match oldest {
            Some(d) => d.as_millis() as u64,
            None => st.sticky_timeout_us / 1000,
        };
    }

    /// Drop the whole wait queue (client disappeared/reconnected). Cumulative
    /// counters survive; current waiters and sticky starvation clear.
    fn clear_wait_queue(&mut self) {
        self.wait_queue.clear();
        for st in self.wait_tunnels.values_mut() {
            st.waiters = 0;
            st.starved = false;
            st.starve_since_ms = 0;
            st.sticky_timeout_us = 0;
        }
    }

    fn prune(&mut self) {
        // An attached entry's idle task has already exited (its command channel
        // is closed), but the connection is still in use: only the WorkLease
        // removes it.
        self.works
            .retain(|w| matches!(w.state, WorkState::Attached) || !w.cmd.is_closed());
        let works = &self.works;
        self.idle.retain(|id| works.iter().any(|w| w.id == *id));
        self.ready
            .retain(|(id, _)| works.iter().any(|w| w.id == *id));
    }
}

/// Why a caller was refused permission to wait for a work connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitReject {
    /// The per-client waiter cap was reached.
    TooManyWaiters,
    /// `attached + idle` already reaches `pool_max`; a new connection
    /// cannot be added, so waiting is pointless.
    AtCapacity,
}

#[derive(Default)]
pub struct Pool {
    inner: Mutex<HashMap<String, ClientSlot>>,
    /// Attached domain L7 connections whose local side kept the connection
    /// alive, keyed by tunnel name (state three: reuse).
    reuse: Mutex<HashMap<String, Vec<ReuseEntry>>>,
    /// Per-(client, tunnel) upstream connection quota (C3). Kept separate from
    /// `inner` so acquiring a permit never blocks the pool bookkeeping lock.
    upstream_limits: Mutex<HashMap<(String, String), Arc<Semaphore>>>,
    next_id: AtomicU64,
}

struct ReuseEntry {
    sender: HttpSender,
    /// Per-connection byte counters shared with the connection task; flushed
    /// when a response ends and passed along when the connection is reused.
    counters: Arc<ConnCounters>,
    since: std::time::Instant,
}

/// Keep-alive upstream connections idle longer than this are dropped.
const REUSE_IDLE: std::time::Duration =
    std::time::Duration::from_secs(crate::tuning::REUSE_IDLE_SEC);

impl Pool {
    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    // ---- control connections -------------------------------------------

    /// Register a control connection. Any previous control connection for the
    /// same client is dropped (its work connections are torn down).
    pub fn register_control(
        &self,
        client_id: &str,
        remote_addr: &str,
        version: &str,
        tx: mpsc::UnboundedSender<Frame>,
    ) -> ControlHandle {
        let id = self.next_id();
        let handle = ControlHandle {
            id,
            tx,
            alive: Arc::new(AtomicBool::new(true)),
        };
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = map.entry(client_id.to_string()).or_default();
        if let Some(old) = slot.control.take() {
            // §10 ruling 9: preempt the old control connection.
            let _ = old.tx.send(
                Frame::goaway("replaced").unwrap_or_else(|_| Frame::empty(FrameType::GoAway)),
            );
            old.alive.store(false, Ordering::Release);
        }
        slot.session_cancel.cancel();
        slot.session_cancel = CancellationToken::new();
        for w in slot.works.drain(..) {
            let _ = w.cmd.send(WorkCmd::Close);
        }
        slot.idle.clear();
        slot.ready.clear();
        slot.clear_wait_queue();
        // A new session starts a new pool; old pending refills are moot.
        slot.pending_refill = 0;
        slot.pending_since_ms = 0;
        slot.repair_count = 0;
        slot.repair_limit_logged = false;
        slot.control = Some(handle.clone());
        slot.remote_addr = remote_addr.to_string();
        slot.connected_at = now_unix();
        if !version.is_empty() {
            slot.version = version.to_string();
        }
        handle
    }

    /// Remove the control connection if it is still the current one, and tear
    /// down every work connection of that client (§1.2.8).
    pub fn unregister_control(&self, client_id: &str, control_id: u64) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = map.get_mut(client_id) {
            let is_current = slot
                .control
                .as_ref()
                .map(|c| c.id == control_id)
                .unwrap_or(false);
            if is_current {
                if let Some(c) = slot.control.take() {
                    c.alive.store(false, Ordering::Release);
                }
                slot.session_cancel.cancel();
                slot.session_cancel = CancellationToken::new();
                for w in slot.works.drain(..) {
                    let _ = w.cmd.send(WorkCmd::Close);
                }
                slot.idle.clear();
                slot.ready.clear();
                slot.clear_wait_queue();
                slot.pending_refill = 0;
                slot.pending_since_ms = 0;
                slot.repair_count = 0;
                slot.repair_limit_logged = false;
            }
        }
    }

    pub fn control_tx(&self, client_id: &str) -> Option<mpsc::UnboundedSender<Frame>> {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = map.get(client_id)?;
        let c = slot.control.as_ref()?;
        if !c.alive.load(Ordering::Acquire) {
            return None;
        }
        Some(c.tx.clone())
    }

    /// Token cancelled when this client's control connection goes away.
    pub fn session_token(&self, client_id: &str) -> Option<CancellationToken> {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.get(client_id).map(|s| s.session_cancel.clone())
    }

    pub fn is_online(&self, client_id: &str) -> bool {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(client_id) {
            Some(slot) => slot
                .control
                .as_ref()
                .map(|c| c.alive.load(Ordering::Acquire))
                .unwrap_or(false),
            None => false,
        }
    }

    // ---- pool-mode work connections -------------------------------------

    /// Register a fresh unattached work connection. `bound` is `Some(tunnel)`
    /// for the bound direct mode (§1.2.A), where the client has already dialed
    /// the local target. The caller spawns the idle task owning `cmd_rx`.
    pub fn register_work(
        &self,
        client_id: &str,
        bound: Option<String>,
    ) -> (u64, mpsc::UnboundedReceiver<WorkCmd>) {
        let id = self.next_id();
        let (tx, rx) = mpsc::unbounded_channel();
        let is_bound = bound.is_some();
        let now = Instant::now();
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = map.entry(client_id.to_string()).or_default();
        slot.bound_direct = Some(is_bound);
        let work_state = if is_bound {
            WorkState::Ready
        } else {
            WorkState::Idle
        };
        // Direct handoff: give this connection to the oldest compatible
        // waiter (bound sockets only to a waiter for the same tunnel, generic
        // idle sockets to the overall FIFO head). A stale waiter whose
        // receiver was dropped is skipped, and the next one is tried.
        let mut assigned = false;
        loop {
            let idx = match bound.as_deref() {
                Some(tunnel) => slot
                    .wait_queue
                    .iter()
                    .position(|w| w.tunnel == tunnel && w.proto != "udp"),
                None => {
                    if slot.wait_queue.is_empty() {
                        None
                    } else {
                        Some(0)
                    }
                }
            };
            let Some(idx) = idx else {
                break;
            };
            let waiter = slot
                .wait_queue
                .remove(idx)
                .expect("compatible waiter index exists");
            let elapsed_us = now.saturating_duration_since(waiter.enqueued).as_micros() as u64;
            {
                let st = slot.wait_tunnels.entry(waiter.tunnel.clone()).or_default();
                st.wait_us_max = st.wait_us_max.max(elapsed_us);
                // A connection was delivered to this tunnel: clear the sticky
                // timeout marker until the next timeout.
                st.sticky_timeout_us = 0;
            }
            slot.recompute_wait(&waiter.tunnel, now);
            let grant = WorkGrant {
                work_id: id,
                cmd: tx.clone(),
                bound_tunnel: bound.clone(),
            };
            if waiter.tx.send(grant).is_ok() {
                assigned = true;
                break;
            }
        }
        if assigned {
            slot.works.push(WorkEntry {
                id,
                cmd: tx,
                state: work_state,
            });
        } else {
            match bound {
                Some(tunnel) => {
                    slot.works.push(WorkEntry {
                        id,
                        cmd: tx,
                        state: WorkState::Ready,
                    });
                    slot.ready.push_back((id, tunnel));
                }
                None => {
                    slot.works.push(WorkEntry {
                        id,
                        cmd: tx,
                        state: WorkState::Idle,
                    });
                    slot.idle.push_back(id);
                }
            }
        }
        slot.pending_refill = slot.pending_refill.saturating_sub(1);
        if slot.pending_refill == 0 {
            slot.pending_since_ms = 0;
            slot.repair_count = 0;
            slot.repair_limit_logged = false;
        }
        (id, rx)
    }

    /// Per-`(client, tunnel)` upstream connection quota. Different tunnels of
    /// the same client get different semaphores, so one busy tunnel cannot
    /// starve the others (the frp client-level shared pool mistake).
    pub fn upstream_semaphore(&self, client_id: &str, tunnel: &str) -> Arc<Semaphore> {
        self.upstream_semaphore_with_limit(
            client_id,
            tunnel,
            u32::try_from(crate::tuning::upstream_max_per_tunnel()).unwrap_or(u32::MAX),
        )
    }

    pub(crate) fn upstream_semaphore_with_limit(
        &self,
        client_id: &str,
        tunnel: &str,
        limit: u32,
    ) -> Arc<Semaphore> {
        let key = (client_id.to_string(), tunnel.to_string());
        let mut map = self
            .upstream_limits
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.entry(key)
            .or_insert_with(|| Arc::new(Semaphore::new(limit.max(1) as usize)))
            .clone()
    }

    /// Watermark check for prefetch (A4): only ask for more work connections
    /// when unattached connections are below the configured target.
    pub fn need_prefetch(&self, client_id: &str, target: u32) -> bool {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = map.get_mut(client_id) else {
            return false;
        };
        slot.prune();
        ((slot.idle.len() + slot.ready.len()) as u32) < target
    }

    /// Drop a work connection from the registry (closed, refused or finished).
    pub fn work_closed(&self, client_id: &str, work_id: u64) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = map.get_mut(client_id) {
            slot.works.retain(|w| w.id != work_id);
            slot.idle.retain(|id| *id != work_id);
            slot.ready.retain(|(id, _)| *id != work_id);
        }
    }

    fn pop_ready(
        &self,
        client_id: &str,
        tunnel: &str,
    ) -> Option<(u64, mpsc::UnboundedSender<WorkCmd>)> {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = map.get_mut(client_id)?;
        loop {
            // Match the tunnel name directly in `ready`; only the chosen id is
            // looked up in `works` (A3).
            let found = slot.ready.iter().position(|(_, t)| t == tunnel)?;
            let (id, _) = slot.ready.remove(found)?;
            match slot.works.iter_mut().find(|w| w.id == id) {
                Some(w) if !w.cmd.is_closed() => {
                    w.state = WorkState::Attached;
                    return Some((id, w.cmd.clone()));
                }
                Some(_) => {
                    // Closed while parked: drop it and look for another.
                    slot.works.retain(|w| w.id != id);
                }
                None => {}
            }
        }
    }

    fn pop_idle(&self, client_id: &str) -> Option<(u64, mpsc::UnboundedSender<WorkCmd>)> {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = map.get_mut(client_id)?;
        while let Some(id) = slot.idle.pop_front() {
            let closed = slot
                .works
                .iter()
                .find(|w| w.id == id)
                .map(|w| w.cmd.is_closed())
                .unwrap_or(true);
            if closed {
                slot.works.retain(|w| w.id != id);
                continue;
            }
            if let Some(w) = slot.works.iter_mut().find(|w| w.id == id) {
                w.state = WorkState::Attached;
                return Some((id, w.cmd.clone()));
            }
        }
        None
    }

    /// Borrow one work connection for `tunnel`: a bound ready connection
    /// (zero frames) if there is one, otherwise a generic idle connection that
    /// gets an optimistic `ATTACH`.
    pub async fn borrow(
        self: &Arc<Self>,
        client_id: &str,
        tunnel: &str,
        mode: &str,
        proto: &str,
        upstream: Option<&str>,
    ) -> Result<Borrowed, PierceError> {
        // UDP sessions are connectionless: they never use the bound-direct
        // ready pool (a ready socket is a pre-dialed TCP stream), only generic
        // idle work connections that get an `ATTACH{proto=udp}`.
        if proto != "udp" {
            if let Some((work_id, cmd)) = self.pop_ready(client_id, tunnel) {
                let (rtx, rrx) = oneshot::channel();
                if cmd.send(WorkCmd::Take { reply: rtx }).is_ok() {
                    match tokio::time::timeout(HANDOVER_TIMEOUT, rrx).await {
                        Ok(Ok(conn)) => return Ok(self.borrowed(client_id, work_id, conn)),
                        _ => {
                            self.work_closed(client_id, work_id);
                            return Err(PierceError::NoIdle);
                        }
                    }
                }
                self.work_closed(client_id, work_id);
                return Err(PierceError::NoIdle);
            }
        }
        let Some((work_id, cmd)) = self.pop_idle(client_id) else {
            return Err(PierceError::NoIdle);
        };
        let (rtx, rrx) = oneshot::channel();
        if cmd
            .send(WorkCmd::Attach {
                tunnel: tunnel.to_string(),
                mode: mode.to_string(),
                proto: proto.to_string(),
                upstream: upstream.map(|u| u.to_string()),
                reply: rtx,
            })
            .is_err()
        {
            self.work_closed(client_id, work_id);
            return Err(PierceError::NoIdle);
        }
        match tokio::time::timeout(HANDOVER_TIMEOUT, rrx).await {
            Ok(Ok(conn)) => Ok(self.borrowed(client_id, work_id, conn)),
            _ => {
                self.work_closed(client_id, work_id);
                Err(PierceError::NoIdle)
            }
        }
    }

    /// Turn a FIFO handoff [`WorkGrant`] into a [`Borrowed`] connection by
    /// doing the same handover the immediate `borrow` path would do. The
    /// registry entry is marked attached up front; a failed or cancelled
    /// handover closes the connection.
    pub async fn borrow_grant(
        self: &Arc<Self>,
        client_id: &str,
        tunnel: &str,
        mode: &str,
        proto: &str,
        upstream: Option<&str>,
        grant: WorkGrant,
    ) -> Result<Borrowed, PierceError> {
        let WorkGrant {
            work_id,
            cmd,
            bound_tunnel,
        } = grant;
        let valid = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = map.get_mut(client_id) {
                match slot.works.iter_mut().find(|w| w.id == work_id) {
                    Some(w) if !w.cmd.is_closed() => {
                        w.state = WorkState::Attached;
                        true
                    }
                    _ => false,
                }
            } else {
                false
            }
        };
        if !valid {
            self.work_closed(client_id, work_id);
            return Err(PierceError::NoIdle);
        }
        struct GrantGuard<'a> {
            pool: &'a Pool,
            client_id: &'a str,
            work_id: u64,
            armed: bool,
        }
        impl Drop for GrantGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.pool.work_closed(self.client_id, self.work_id);
                }
            }
        }
        let mut guard = GrantGuard {
            pool: self.as_ref(),
            client_id,
            work_id,
            armed: true,
        };
        let (rtx, rrx) = oneshot::channel();
        let sent = if bound_tunnel.is_some() && proto != "udp" {
            cmd.send(WorkCmd::Take { reply: rtx }).is_ok()
        } else {
            cmd.send(WorkCmd::Attach {
                tunnel: tunnel.to_string(),
                mode: mode.to_string(),
                proto: proto.to_string(),
                upstream: upstream.map(|u| u.to_string()),
                reply: rtx,
            })
            .is_ok()
        };
        if !sent {
            return Err(PierceError::NoIdle);
        }
        match tokio::time::timeout(HANDOVER_TIMEOUT, rrx).await {
            Ok(Ok(conn)) => {
                guard.armed = false;
                Ok(self.borrowed(client_id, work_id, conn))
            }
            _ => Err(PierceError::NoIdle),
        }
    }

    fn borrowed(self: &Arc<Self>, client_id: &str, work_id: u64, conn: RawWorkConn) -> Borrowed {
        let cancel = {
            let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            map.get(client_id)
                .map(|s| s.session_cancel.clone())
                .unwrap_or_default()
        };
        Borrowed {
            io: PrefixedStream::new(conn.leftover, conn.io),
            lease: WorkLease {
                registry: self.clone(),
                client_id: client_id.to_string(),
                work_id,
            },
            cancel,
        }
    }

    // ---- state three: attached keep-alive connections (domain L7) --------

    /// Take a reusable upstream connection for `tunnel`, if one is still good.
    pub fn take_reuse(&self, tunnel: &str) -> Option<(HttpSender, Arc<ConnCounters>)> {
        let mut map = self.reuse.lock().unwrap_or_else(|e| e.into_inner());
        let list = map.get_mut(tunnel)?;
        while let Some(entry) = list.pop() {
            if entry.since.elapsed() < REUSE_IDLE && !entry.sender.is_closed() {
                return Some((entry.sender, entry.counters));
            }
        }
        None
    }

    /// Return an upstream connection to the reuse pool (bounded per tunnel).
    pub fn put_reuse(
        &self,
        tunnel: &str,
        sender: HttpSender,
        counters: Arc<ConnCounters>,
        max: usize,
    ) {
        if sender.is_closed() {
            return;
        }
        let mut map = self.reuse.lock().unwrap_or_else(|e| e.into_inner());
        let list = map.entry(tunnel.to_string()).or_default();
        list.retain(|e| e.since.elapsed() < REUSE_IDLE && !e.sender.is_closed());
        if list.len() < max.max(1) {
            list.push(ReuseEntry {
                sender,
                counters,
                since: std::time::Instant::now(),
            });
        }
    }

    /// Rate-limit NEED_WORK to at most once per `min_interval_ms` per client.
    pub fn allow_need_work(&self, client_id: &str, now: u64, min_interval_ms: u64) -> bool {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = map.entry(client_id.to_string()).or_default();
        if now.saturating_sub(slot.last_need_ms) < min_interval_ms {
            return false;
        }
        slot.last_need_ms = now;
        true
    }

    /// Enqueue one FIFO borrow waiter. The caller keeps the
    /// [`WaitRegistration`] alive while it waits; `waiter_id` cancels it
    /// explicitly (and a dropped registration cleans up on its own).
    pub fn enqueue_borrow_wait(
        &self,
        client_id: &str,
        tunnel: &str,
        proto: &str,
        pool_max: u32,
    ) -> Result<WaitRegistration, WaitReject> {
        self.enqueue_borrow_wait_at(client_id, tunnel, proto, pool_max, Instant::now())
    }

    fn enqueue_borrow_wait_at(
        &self,
        client_id: &str,
        tunnel: &str,
        proto: &str,
        pool_max: u32,
        enqueued: Instant,
    ) -> Result<WaitRegistration, WaitReject> {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = map.entry(client_id.to_string()).or_default();
        slot.prune();
        if slot.wait_queue.len() as u32 >= crate::tuning::BORROW_MAX_WAITERS {
            return Err(WaitReject::TooManyWaiters);
        }
        if slot.works.len() as u32 >= pool_max.max(1) {
            return Err(WaitReject::AtCapacity);
        }
        let waiter_id = self.next_id();
        let (tx, rx) = oneshot::channel();
        slot.wait_queue.push_back(Waiter {
            id: waiter_id,
            tunnel: tunnel.to_string(),
            proto: proto.to_string(),
            enqueued,
            tx,
            starve_counted: false,
        });
        slot.recompute_wait(tunnel, Instant::now());
        Ok(WaitRegistration { waiter_id, rx })
    }

    /// Cancel a queued waiter (timeout/cancel/early exit). A waiter that was
    /// already handed off is not in the queue any more: this is a no-op then.
    pub fn cancel_borrow_wait(&self, client_id: &str, waiter_id: u64) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = map.get_mut(client_id) else {
            return;
        };
        let now = Instant::now();
        if let Some(idx) = slot.wait_queue.iter().position(|w| w.id == waiter_id) {
            let waiter = slot.wait_queue.remove(idx).expect("waiter index exists");
            slot.recompute_wait(&waiter.tunnel, now);
        }
    }

    /// Record a timed-out waiter: removes it from the queue and books one
    /// `wait_timeouts` + one `starve_events` for the tunnel.
    pub fn timeout_borrow_wait(
        &self,
        client_id: &str,
        waiter_id: u64,
        tunnel: &str,
        elapsed_us: u64,
    ) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = map.get_mut(client_id) else {
            return;
        };
        let now = Instant::now();
        let tunnel_name = if let Some(idx) = slot.wait_queue.iter().position(|w| w.id == waiter_id)
        {
            slot.wait_queue
                .remove(idx)
                .expect("waiter index exists")
                .tunnel
        } else {
            tunnel.to_string()
        };
        let st = slot.wait_tunnels.entry(tunnel_name.clone()).or_default();
        st.wait_timeouts += 1;
        st.starve_events += 1;
        st.wait_us_max = st.wait_us_max.max(elapsed_us);
        st.sticky_timeout_us = st.sticky_timeout_us.max(elapsed_us);
        slot.recompute_wait(&tunnel_name, now);
    }

    #[cfg(test)]
    fn enqueue_borrow_wait_backdated(
        &self,
        client_id: &str,
        tunnel: &str,
        pool_max: u32,
        enqueued: Instant,
    ) -> Result<WaitRegistration, WaitReject> {
        self.enqueue_borrow_wait_at(client_id, tunnel, "", pool_max, enqueued)
    }

    /// Per-tunnel waiting/starvation state for the stats snapshot. Also
    /// refreshes "waited >= 2× borrow timeout" events from the live queue.
    pub fn tunnel_wait_snapshot(&self) -> HashMap<String, TunnelWaitSnapshot> {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let mut out = HashMap::new();
        for slot in map.values_mut() {
            let names: Vec<String> = slot.wait_tunnels.keys().cloned().collect();
            for name in names {
                slot.recompute_wait(&name, now);
                if let Some(st) = slot.wait_tunnels.get(&name) {
                    out.insert(
                        name.clone(),
                        TunnelWaitSnapshot {
                            waiters: st.waiters,
                            wait_ms_max: st.wait_us_max as f64 / 1000.0,
                            wait_timeouts: st.wait_timeouts,
                            starve_events: st.starve_events,
                            starved: st.starved,
                            starve_since_ms: st.starve_since_ms,
                        },
                    );
                }
            }
        }
        out
    }

    #[cfg(test)]
    pub(crate) fn borrow_waiters_for_test(&self, client_id: &str) -> u32 {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.get(client_id)
            .map(|s| s.wait_queue.len() as u32)
            .unwrap_or(0)
    }

    /// Record a borrow that was satisfied without waiting (C5).
    pub fn note_borrow_hit(&self, client_id: &str) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(client_id.to_string()).or_default().borrow_hits += 1;
    }

    /// Record a borrow that had to wait for the pool to refill (C5/C6).
    pub fn note_borrow_wait(&self, client_id: &str, wait_us: u64) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = map.entry(client_id.to_string()).or_default();
        slot.borrow_waits += 1;
        slot.wait_us_sum += wait_us;
        slot.wait_us_max = slot.wait_us_max.max(wait_us);
    }

    /// Record a wait that gave up; the caller then fails the browser conn.
    pub fn note_borrow_timeout(&self, client_id: &str) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(client_id.to_string())
            .or_default()
            .borrow_timeouts += 1;
    }

    /// How many more work connections this client owes us right now.
    ///
    /// Reconciles `idle + pending` against `pool_target` instead of a low-water
    /// mark, because a borrow removes one connection and a low-water trigger
    /// then never fires (§12 C6). The returned count is remembered so the next
    /// reconciliation does not ask twice; a pending count older than 2 s is
    /// dropped so one lost `NEED_WORK` cannot freeze the pool.
    pub fn reconcile_refill(
        &self,
        client_id: &str,
        pool_target: u32,
        pool_max: u32,
        now_ms: u64,
    ) -> Option<u32> {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = map.entry(client_id.to_string()).or_default();
        slot.prune();
        let idle = (slot.idle.len() + slot.ready.len()) as u32;
        let total = slot.works.len() as u32;
        let pending = slot.pending_refill;
        // Demand refill (frp-style): enough new connections for the normal
        // pool target and for every active borrow waiter.
        //
        // A multi-tunnel client already refills its local `pool_target` on
        // its own, so the server only asks for the *extra* waiters beyond
        // `max(pool_target, idle)`; bound-direct clients cannot see `Take`, so
        // the server sends the full desired count. Pending requests are
        // subtracted to avoid double-asking, and the batch stays under
        // pool_max.
        let waiters = slot.wait_queue.len() as u32;
        let desired_new = pool_target.max(waiters).saturating_sub(idle);
        let request = if slot.bound_direct == Some(false) {
            waiters.saturating_sub(pool_target.max(idle))
        } else {
            desired_new
        };
        let cap = pool_max.saturating_sub(total + pending);
        let want = request.saturating_sub(pending).min(cap);
        if want == 0 {
            return None;
        }
        if pending == 0 || slot.pending_since_ms == 0 {
            // New batch: remember when it started and reset the repair budget.
            slot.pending_since_ms = now_ms;
            slot.repair_count = 0;
            slot.repair_limit_logged = false;
        }
        slot.pending_refill = pending + want;
        Some(want)
    }

    /// Client ids that currently have an outstanding `NEED_WORK` batch.
    pub fn clients_with_pending(&self) -> Vec<String> {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.iter()
            .filter(|(_, slot)| slot.pending_refill > 0)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// One repair pass for a pending batch.
    ///
    /// Called once per second by the maintenance task. A batch older than
    /// `repair_after_ms` is re-sent **once** per repair period: the old
    /// `pending_refill` is replaced by the freshly recomputed shortfall (the
    /// normal reconcile formula applied with pending=0), never added to it, so
    /// a lost request cannot double the quota. After `max_repairs` attempts
    /// the batch is only logged once and left for the client to recover.
    pub fn repair_refill(
        &self,
        client_id: &str,
        pool_target: u32,
        pool_max: u32,
        now_ms: u64,
        repair_after_ms: u64,
        max_repairs: u8,
    ) -> Option<u32> {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = map.get_mut(client_id)?;
        slot.prune();
        if slot.pending_refill == 0 {
            return None;
        }
        if now_ms.saturating_sub(slot.pending_since_ms) < repair_after_ms {
            return None;
        }
        if slot.repair_count >= max_repairs {
            if !slot.repair_limit_logged {
                slot.repair_limit_logged = true;
                tracing::warn!(
                    client = %client_id,
                    pending = slot.pending_refill,
                    "NEED_WORK repair limit reached; not resending"
                );
            }
            return None;
        }
        let idle = (slot.idle.len() + slot.ready.len()) as u32;
        let total = slot.works.len() as u32;
        let waiters = slot.wait_queue.len() as u32;
        let desired_new = pool_target.max(waiters).saturating_sub(idle);
        let request = if slot.bound_direct == Some(false) {
            waiters.saturating_sub(pool_target.max(idle))
        } else {
            desired_new
        };
        let want = request.min(pool_max.saturating_sub(total));
        if want == 0 {
            // The pool is already at target/max; the old pending is stale.
            slot.pending_refill = 0;
            slot.pending_since_ms = 0;
            slot.repair_count = 0;
            slot.repair_limit_logged = false;
            return None;
        }
        // Replace, do not add: the client still owes `want` connections.
        slot.pending_refill = want;
        slot.pending_since_ms = now_ms;
        slot.repair_count = slot.repair_count.saturating_add(1);
        Some(want)
    }

    /// Drop expired/closed parked upstream connections. Entries are removed
    /// under the lock and dropped **after** it is released, so closing sockets
    /// never runs while the reuse lock is held.
    pub fn reap_reuse(&self) -> usize {
        let expired: Vec<ReuseEntry> = {
            let mut map = self.reuse.lock().unwrap_or_else(|e| e.into_inner());
            let mut expired = Vec::new();
            for list in map.values_mut() {
                let mut kept = Vec::with_capacity(list.len());
                for entry in list.drain(..) {
                    if entry.since.elapsed() >= REUSE_IDLE || entry.sender.is_closed() {
                        expired.push(entry);
                    } else {
                        kept.push(entry);
                    }
                }
                *list = kept;
            }
            map.retain(|_, list| !list.is_empty());
            expired
        };
        let n = expired.len();
        drop(expired);
        n
    }

    #[cfg(test)]
    pub(crate) fn insert_reuse_for_test(
        &self,
        tunnel: &str,
        sender: HttpSender,
        counters: Arc<ConnCounters>,
        since: std::time::Instant,
    ) {
        let mut map = self.reuse.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(tunnel.to_string()).or_default().push(ReuseEntry {
            sender,
            counters,
            since,
        });
    }

    #[cfg(test)]
    pub(crate) fn pending_refill_for_test(&self, client_id: &str) -> u32 {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.get(client_id).map(|s| s.pending_refill).unwrap_or(0)
    }

    /// Attached keep-alive connections parked for `tunnel` (domain L7).
    pub fn reuse_count(&self, tunnel: &str) -> u32 {
        let mut map = self.reuse.lock().unwrap_or_else(|e| e.into_inner());
        let Some(list) = map.get_mut(tunnel) else {
            return 0;
        };
        list.retain(|e| e.since.elapsed() < REUSE_IDLE && !e.sender.is_closed());
        list.len() as u32
    }

    /// Unattached connections: generic idle + bound ready.
    pub fn idle_count(&self, client_id: &str) -> u32 {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match map.get_mut(client_id) {
            Some(slot) => {
                slot.prune();
                (slot.idle.len() + slot.ready.len()) as u32
            }
            None => 0,
        }
    }

    pub fn work_conns(&self, client_id: &str) -> u32 {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match map.get_mut(client_id) {
            Some(slot) => {
                slot.prune();
                slot.works.len() as u32
            }
            None => 0,
        }
    }

    /// Connections currently in use (attached work conns).
    pub fn active_streams(&self, client_id: &str) -> u32 {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match map.get_mut(client_id) {
            Some(slot) => {
                slot.prune();
                let attached = slot
                    .works
                    .iter()
                    .filter(|w| matches!(w.state, WorkState::Attached))
                    .count();
                attached as u32
            }
            None => 0,
        }
    }

    // ---- stats -----------------------------------------------------------

    /// Snapshot for `StatsSnapshot.clients`, including configured-but-offline clients.
    pub fn snapshot(&self, configured: &[String]) -> BTreeMap<String, ClientSnapshot> {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for slot in map.values_mut() {
            slot.prune();
        }
        let mut out = BTreeMap::new();
        for id in configured {
            out.insert(id.clone(), snapshot_of(map.get(id)));
        }
        for (id, slot) in map.iter() {
            if !out.contains_key(id) {
                out.insert(id.clone(), snapshot_of(Some(slot)));
            }
        }
        out
    }
}

fn snapshot_of(slot: Option<&ClientSlot>) -> ClientSnapshot {
    match slot {
        Some(slot) => {
            let online = slot
                .control
                .as_ref()
                .map(|c| c.alive.load(Ordering::Acquire))
                .unwrap_or(false);
            ClientSnapshot {
                online,
                remote_addr: slot.remote_addr.clone(),
                connected_at: slot.connected_at,
                work_conns: if online { slot.works.len() as u32 } else { 0 },
                idle_conns: if online {
                    (slot.idle.len() + slot.ready.len()) as u32
                } else {
                    0
                },
                ready_conns: if online { slot.ready.len() as u32 } else { 0 },
                // Filled in by the server, which knows which tunnels belong
                // to this client (the pool only keys reuse by tunnel name).
                reuse_conns: 0,
                borrow_hits: slot.borrow_hits,
                borrow_waits: slot.borrow_waits,
                borrow_timeouts: slot.borrow_timeouts,
                wait_ms_avg: if slot.borrow_waits > 0 {
                    slot.wait_us_sum as f64 / slot.borrow_waits as f64 / 1000.0
                } else {
                    0.0
                },
                wait_ms_max: slot.wait_us_max as f64 / 1000.0,
                version: slot.version.clone(),
                // Filled in by the server from the client's `STATS` report.
                deploy: String::new(),
                target: String::new(),
                update: None,
            }
        }
        None => ClientSnapshot {
            online: false,
            remote_addr: String::new(),
            connected_at: 0,
            work_conns: 0,
            idle_conns: 0,
            ready_conns: 0,
            reuse_conns: 0,
            borrow_hits: 0,
            borrow_waits: 0,
            borrow_timeouts: 0,
            wait_ms_avg: 0.0,
            wait_ms_max: 0.0,
            version: String::new(),
            deploy: String::new(),
            target: String::new(),
            update: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn test_sender() -> (
        HttpSender,
        tokio::task::JoinHandle<()>,
        tokio::io::DuplexStream,
    ) {
        use crate::server::gateway::forward::HttpBody;
        use hyper_util::rt::TokioIo;
        let (client, server) = tokio::io::duplex(4096);
        let (sender, conn) =
            hyper::client::conn::http1::handshake::<_, HttpBody>(TokioIo::new(client))
                .await
                .expect("handshake");
        let task = tokio::spawn(async move {
            let _ = conn.await;
        });
        (sender, task, server)
    }

    #[tokio::test]
    async fn reuse_reaper_drops_expired_and_keeps_fresh() {
        let pool = Pool::default();
        let (expired, task1, _server1) = test_sender().await;
        let (fresh, task2, _server2) = test_sender().await;
        pool.insert_reuse_for_test(
            "expired",
            expired,
            Arc::new(ConnCounters::default()),
            std::time::Instant::now() - REUSE_IDLE - std::time::Duration::from_secs(1),
        );
        pool.insert_reuse_for_test(
            "fresh",
            fresh,
            Arc::new(ConnCounters::default()),
            std::time::Instant::now(),
        );
        assert_eq!(pool.reap_reuse(), 1);
        assert!(!pool.reuse.lock().unwrap().contains_key("expired"));
        assert_eq!(pool.reuse_count("expired"), 0);
        assert_eq!(pool.reuse_count("fresh"), 1);
        // A second sweep must not panic or touch the fresh entry.
        assert_eq!(pool.reap_reuse(), 0);
        assert_eq!(pool.reuse_count("fresh"), 1);
        drop((task1, task2));
    }

    #[test]
    fn waiters_are_capped_and_pool_max_blocks_waiting() {
        let pool = Pool::default();
        let mut regs = Vec::new();
        for _ in 0..crate::tuning::BORROW_MAX_WAITERS {
            regs.push(
                pool.enqueue_borrow_wait("home", "web1", "", 512)
                    .expect("below cap"),
            );
        }
        assert!(matches!(
            pool.enqueue_borrow_wait("home", "web1", "", 512),
            Err(WaitReject::TooManyWaiters)
        ));
        assert_eq!(
            pool.borrow_waiters_for_test("home"),
            crate::tuning::BORROW_MAX_WAITERS
        );
        drop(regs);
        for id in 1..=crate::tuning::BORROW_MAX_WAITERS as u64 {
            pool.cancel_borrow_wait("home", id);
        }
        assert_eq!(pool.borrow_waiters_for_test("home"), 0);

        let (_id, _rx) = pool.register_work("home", Some("web1".into()));
        assert!(matches!(
            pool.enqueue_borrow_wait("home", "web1", "", 1),
            Err(WaitReject::AtCapacity)
        ));
    }

    #[test]
    fn fifo_handoff_assigns_each_connection_to_the_oldest_waiter() {
        let pool = Pool::default();
        let mut w1 = pool
            .enqueue_borrow_wait("home", "web1", "", 4)
            .expect("first waiter");
        let mut w2 = pool
            .enqueue_borrow_wait("home", "web1", "", 4)
            .expect("second waiter");
        let (id1, _rx1) = pool.register_work("home", Some("web1".into()));
        let (id2, _rx2) = pool.register_work("home", Some("web1".into()));

        let g1 = w1.rx.try_recv().expect("first waiter got a grant");
        let g2 = w2.rx.try_recv().expect("second waiter got a grant");
        assert_eq!(g1.work_id, id1, "grant order must follow FIFO order");
        assert_eq!(g2.work_id, id2);
        assert!(g1.bound_tunnel.is_some());
        assert_eq!(pool.borrow_waiters_for_test("home"), 0);
        // No waiters left: the next connection parks in the idle pool.
        let (id3, _rx3) = pool.register_work("home", None);
        assert_eq!(pool.idle_count("home"), 1);
        let _ = id3;
    }

    #[test]
    fn cross_tunnel_waiters_get_the_next_connection_in_finite_steps() {
        let pool = Pool::default();
        let mut wb = pool
            .enqueue_borrow_wait("home", "tunnel-b", "", 8)
            .expect("b waiter");
        let mut wa1 = pool
            .enqueue_borrow_wait("home", "tunnel-a", "", 8)
            .expect("a waiter 1");
        let mut wa2 = pool
            .enqueue_borrow_wait("home", "tunnel-a", "", 8)
            .expect("a waiter 2");

        // A generic idle connection goes to the overall FIFO head, so a busy
        // tunnel-a cannot starve tunnel-b.
        let (id_b, _rb) = pool.register_work("home", None);
        assert_eq!(
            wb.rx.try_recv().expect("b gets the generic conn").work_id,
            id_b
        );
        assert!(wa1.rx.try_recv().is_err(), "a1 is behind b");
        assert!(wa2.rx.try_recv().is_err(), "a2 is behind b");

        // A bound tunnel-a socket cannot serve tunnel-b; the next tunnel-a
        // waiter takes it, then the remaining a waiter takes the next generic.
        let (id_a, _ra) = pool.register_work("home", Some("tunnel-a".into()));
        assert_eq!(wa1.rx.try_recv().expect("a1 gets bound a").work_id, id_a);
        let (id_a2, _ra2) = pool.register_work("home", None);
        assert_eq!(
            wa2.rx
                .try_recv()
                .expect("a2 served in finite steps")
                .work_id,
            id_a2
        );
    }

    #[test]
    fn borrow_timeout_records_wait_timeouts_and_starve_events() {
        let pool = Pool::default();
        let w = pool
            .enqueue_borrow_wait("home", "web1", "", 4)
            .expect("waiter");
        pool.timeout_borrow_wait("home", w.waiter_id, "web1", 5_000_000);
        let snap = pool.tunnel_wait_snapshot();
        let st = snap.get("web1").expect("tunnel wait state exists");
        assert_eq!(st.waiters, 0);
        assert_eq!(st.wait_timeouts, 1);
        assert_eq!(st.starve_events, 1);
        assert!(st.starved, "a borrow timeout must flag the tunnel");
        assert!(st.starve_since_ms >= 5000, "{:?}", st);
        assert!(st.wait_ms_max >= 5000.0, "{:?}", st);
    }

    #[test]
    fn a_waiter_beyond_two_borrow_timeouts_is_flagged_starved() {
        let pool = Pool::default();
        let old = Instant::now() - Duration::from_secs(11);
        let mut w = pool
            .enqueue_borrow_wait_backdated("home", "web1", 4, old)
            .expect("waiter");
        let snap = pool.tunnel_wait_snapshot();
        let st = snap.get("web1").expect("tunnel wait state exists");
        assert!(st.starved);
        assert!(st.starve_since_ms >= 10_000, "{:?}", st);
        assert_eq!(st.starve_events, 1, "one event, not one per snapshot");

        // A handoff clears the starvation marker without double counting.
        let (_id, _rx) = pool.register_work("home", None);
        assert!(w.rx.try_recv().is_ok());
        let snap = pool.tunnel_wait_snapshot();
        let st = snap.get("web1").expect("state survives");
        assert!(!st.starved);
        assert_eq!(st.starve_events, 1);
    }

    #[test]
    fn reconcile_refill_requests_one_connection_per_waiter_without_doubling() {
        let pool = Pool::default();
        // target=1: the normal shortfall asks for one.
        assert_eq!(pool.reconcile_refill("home", 1, 4, 1_000), Some(1));
        assert_eq!(pool.pending_refill_for_test("home"), 1);
        // Three more waiters join: demand rises to four, pending already one,
        // so exactly three more are requested (never four).
        let _regs: Vec<_> = (0..4)
            .map(|_| pool.enqueue_borrow_wait("home", "web1", "", 4).unwrap())
            .collect();
        assert_eq!(pool.reconcile_refill("home", 1, 4, 1_001), Some(3));
        assert_eq!(pool.pending_refill_for_test("home"), 4);
        // Repeating with the same waiter set asks for nothing more.
        assert_eq!(pool.reconcile_refill("home", 1, 4, 1_002), None);
    }

    #[test]
    fn repair_refill_resends_missing_without_doubling_and_is_capped() {
        let pool = Pool::default();
        assert_eq!(pool.reconcile_refill("home", 4, 8, 1_000), Some(4));
        assert_eq!(pool.pending_refill_for_test("home"), 4);
        assert_eq!(pool.repair_refill("home", 4, 8, 5_999, 5_000, 3), None);
        assert_eq!(pool.repair_refill("home", 4, 8, 6_000, 5_000, 3), Some(4));
        assert_eq!(
            pool.pending_refill_for_test("home"),
            4,
            "repair must replace the owed count, not double it"
        );
        assert_eq!(pool.repair_refill("home", 4, 8, 6_500, 5_000, 3), None);
        assert_eq!(pool.repair_refill("home", 4, 8, 11_000, 5_000, 3), Some(4));
        assert_eq!(pool.repair_refill("home", 4, 8, 16_000, 5_000, 3), Some(4));
        assert_eq!(pool.repair_refill("home", 4, 8, 21_000, 5_000, 3), None);
        let mut rxs = Vec::new();
        for _ in 0..4 {
            let (_id, rx) = pool.register_work("home", Some("web1".into()));
            rxs.push(rx);
        }
        assert_eq!(pool.pending_refill_for_test("home"), 0);
        assert_eq!(pool.repair_refill("home", 4, 8, 30_000, 5_000, 3), None);
        assert_eq!(pool.reconcile_refill("home", 4, 8, 30_000), None);
        drop(rxs);
    }

    #[tokio::test]
    async fn upstream_quota_is_per_tunnel_and_releases_on_early_exit() {
        let pool = Pool::default();
        let a = pool.upstream_semaphore_with_limit("home", "tunnel-a", 1);
        let b = pool.upstream_semaphore_with_limit("home", "tunnel-b", 1);

        let hold_a = a.clone().acquire_owned().await.expect("quota a");
        assert_eq!(a.available_permits(), 0, "tunnel-a quota is fully used");
        // Another tunnel of the same client must not be blocked by tunnel-a.
        let hold_b = tokio::time::timeout(Duration::from_millis(100), b.clone().acquire_owned())
            .await
            .expect("tunnel-b must not wait for tunnel-a")
            .expect("quota b");
        assert_eq!(b.available_permits(), 0);

        // Early exit: dropping the lease releases the permit without any
        // extra cleanup task; the next connection can acquire it.
        drop(hold_a);
        assert_eq!(a.available_permits(), 1, "early exit must release quota");
        let again = tokio::time::timeout(Duration::from_millis(100), a.clone().acquire_owned())
            .await
            .expect("released quota must be reusable")
            .expect("quota a again");
        drop((again, hold_b));
    }
}
