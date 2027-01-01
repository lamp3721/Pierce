//! The one connection pool of the data plane.
//!
//! A work connection is always in exactly one of three states:
//! * **ready**  — bound to a tunnel and already dialed to `local` (direct mode),
//! * **idle**   — unattached, generic (needs an optimistic `ATTACH`),
//! * **reuse**  — attached, keep-alive still valid (`mode=http` upstream reuse).
//!
//! Everything else (control connections, session tokens, stats snapshots) hangs
//! off the same structure because they share the per-client lock.
//!
//! The single entry point is [`Pool::borrow`] plus [`Pool::put_reuse`] /
//! [`Pool::take_reuse`] for the third state.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::config::ClientSnapshot;
use crate::error::PierceError;
use crate::io::{PrefixedStream, Stream};
use crate::proto::{Frame, FrameType};
use crate::server::gateway::forward::HttpSender;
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
    /// Unattached, already dialed to this tunnel (bound direct mode).
    Ready(String),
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
    ready: VecDeque<u64>,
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
    pending_since_ms: u64,
    /// C5 borrow statistics. They live behind the same lock as the slot; a
    /// borrow happens once per connection, never in a hot loop.
    borrow_hits: u64,
    borrow_waits: u64,
    borrow_timeouts: u64,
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
            remote_addr: String::new(),
            connected_at: 0,
            version: String::new(),
            session_cancel: CancellationToken::new(),
            last_need_ms: 0,
            pending_refill: 0,
            pending_since_ms: 0,
            borrow_hits: 0,
            borrow_waits: 0,
            borrow_timeouts: 0,
            wait_us_sum: 0,
            wait_us_max: 0,
        }
    }
}

impl ClientSlot {
    fn prune(&mut self) {
        // An attached entry's idle task has already exited (its command channel
        // is closed), but the connection is still in use: only the WorkLease
        // removes it.
        self.works
            .retain(|w| matches!(w.state, WorkState::Attached) || !w.cmd.is_closed());
        let works = &self.works;
        self.idle.retain(|id| works.iter().any(|w| w.id == *id));
        self.ready.retain(|id| works.iter().any(|w| w.id == *id));
    }
}

#[derive(Default)]
pub struct Pool {
    inner: Mutex<HashMap<String, ClientSlot>>,
    /// Attached `mode=http` connections whose local side kept the connection
    /// alive, keyed by tunnel name (state three: reuse).
    reuse: Mutex<HashMap<String, Vec<ReuseEntry>>>,
    next_id: AtomicU64,
}

struct ReuseEntry {
    sender: HttpSender,
    since: std::time::Instant,
}

/// Keep-alive upstream connections idle longer than this are dropped.
const REUSE_IDLE: std::time::Duration = std::time::Duration::from_secs(60);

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
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = map.entry(client_id.to_string()).or_default();
        match bound {
            Some(tunnel) => {
                slot.works.push(WorkEntry {
                    id,
                    cmd: tx,
                    state: WorkState::Ready(tunnel),
                });
                slot.ready.push_back(id);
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
        slot.pending_refill = slot.pending_refill.saturating_sub(1);
        (id, rx)
    }

    /// Drop a work connection from the registry (closed, refused or finished).
    pub fn work_closed(&self, client_id: &str, work_id: u64) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = map.get_mut(client_id) {
            slot.works.retain(|w| w.id != work_id);
            slot.idle.retain(|id| *id != work_id);
            slot.ready.retain(|id| *id != work_id);
        }
    }

    fn pop_ready(
        &self,
        client_id: &str,
        tunnel: &str,
    ) -> Option<(u64, mpsc::UnboundedSender<WorkCmd>)> {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = map.get_mut(client_id)?;
        let found = slot.ready.iter().position(|id| {
            slot.works
                .iter()
                .find(|w| w.id == *id)
                .map(|w| {
                    matches!(&w.state, WorkState::Ready(t) if t == tunnel) && !w.cmd.is_closed()
                })
                .unwrap_or(false)
        })?;
        let id = slot.ready.remove(found)?;
        if let Some(w) = slot.works.iter_mut().find(|w| w.id == id) {
            w.state = WorkState::Attached;
            return Some((id, w.cmd.clone()));
        }
        slot.works.retain(|w| w.id != id);
        None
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

    // ---- state three: attached keep-alive connections (mode=http) --------

    /// Take a reusable upstream connection for `tunnel`, if one is still good.
    pub fn take_reuse(&self, tunnel: &str) -> Option<HttpSender> {
        let mut map = self.reuse.lock().unwrap_or_else(|e| e.into_inner());
        let list = map.get_mut(tunnel)?;
        while let Some(entry) = list.pop() {
            if entry.since.elapsed() < REUSE_IDLE && !entry.sender.is_closed() {
                return Some(entry.sender);
            }
        }
        None
    }

    /// Return an upstream connection to the reuse pool (bounded per tunnel).
    pub fn put_reuse(&self, tunnel: &str, sender: HttpSender, max: usize) {
        if sender.is_closed() {
            return;
        }
        let mut map = self.reuse.lock().unwrap_or_else(|e| e.into_inner());
        let list = map.entry(tunnel.to_string()).or_default();
        list.retain(|e| e.since.elapsed() < REUSE_IDLE && !e.sender.is_closed());
        if list.len() < max.max(1) {
            list.push(ReuseEntry {
                sender,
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
        if now_ms.saturating_sub(slot.pending_since_ms) > 2_000 {
            slot.pending_refill = 0;
        }
        let idle = (slot.idle.len() + slot.ready.len()) as u32;
        let total = slot.works.len() as u32;
        let pending = slot.pending_refill;
        let want = pool_target
            .saturating_sub(idle + pending)
            .min(pool_max.saturating_sub(total + pending));
        if want == 0 {
            return None;
        }
        slot.pending_refill = pending + want;
        slot.pending_since_ms = now_ms;
        Some(want)
    }

    /// Attached keep-alive connections parked for `tunnel` (`mode=http`).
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
            update: None,
        },
    }
}
