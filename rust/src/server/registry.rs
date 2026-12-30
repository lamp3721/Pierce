//! Connected clients: control connections, the idle work-connection pool
//! (pool transport) and optional mux sessions.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use tokio::io::{ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::config::ClientSnapshot;
use crate::mux::MuxCtl;
use crate::proto::{Frame, FrameType};
use crate::util::now_unix;

/// How long the server waits for `ATTACH_OK` after sending `ATTACH`.
pub const ATTACH_TIMEOUT: Duration = Duration::from_secs(5);

/// A work connection handed to the gateway in raw (unframed) byte mode.
pub struct RawWorkConn {
    pub rd: ReadHalf<TcpStream>,
    pub wr: WriteHalf<TcpStream>,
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
        reply: oneshot::Sender<RawWorkConn>,
    },
    Ping,
    Close,
}

#[derive(Debug, thiserror::Error)]
pub enum AttachError {
    #[error("no idle work connection")]
    NoIdle,
    #[error("attach refused: {0:?}")]
    Refused(AttachFailure),
    #[error("attach timed out")]
    Timeout,
}

/// Owns the registry entry of an attached work connection; dropping it frees
/// the slot (the socket itself is closed when the io handle is dropped).
pub struct WorkLease {
    registry: Arc<Registry>,
    client_id: String,
    work_id: u64,
}

impl Drop for WorkLease {
    fn drop(&mut self) {
        self.registry.work_closed(&self.client_id, self.work_id);
    }
}

pub struct AttachedWork {
    pub lease: WorkLease,
    pub conn: RawWorkConn,
    /// Cancelled when the owning client's control connection goes away.
    pub session_cancel: CancellationToken,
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
    mux: Vec<(u64, MuxCtl)>,
    remote_addr: String,
    connected_at: u64,
    version: String,
    /// Cancelled when this client's control connection ends: every attached
    /// work connection watches it and closes (§1.2.8).
    session_cancel: CancellationToken,
    last_need_ms: u64,
}

impl Default for ClientSlot {
    fn default() -> Self {
        ClientSlot {
            control: None,
            works: Vec::new(),
            idle: VecDeque::new(),
            ready: VecDeque::new(),
            mux: Vec::new(),
            remote_addr: String::new(),
            connected_at: 0,
            version: String::new(),
            session_cancel: CancellationToken::new(),
            last_need_ms: 0,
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
        self.mux.retain(|(_, c)| !c.is_closed());
    }
}

#[derive(Default)]
pub struct Registry {
    inner: Mutex<HashMap<String, ClientSlot>>,
    next_id: AtomicU64,
}

impl Registry {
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
        let mut map = self.inner.lock().unwrap();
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
        for (_, c) in slot.mux.drain(..) {
            c.goaway("replaced");
            c.abort();
        }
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
        let mut map = self.inner.lock().unwrap();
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
                for (_, c) in slot.mux.drain(..) {
                    c.goaway("control_closed");
                    c.abort();
                }
            }
        }
    }

    pub fn control_tx(&self, client_id: &str) -> Option<mpsc::UnboundedSender<Frame>> {
        let map = self.inner.lock().unwrap();
        let slot = map.get(client_id)?;
        let c = slot.control.as_ref()?;
        if !c.alive.load(Ordering::Acquire) {
            return None;
        }
        Some(c.tx.clone())
    }

    /// Token cancelled when this client's control connection goes away.
    pub fn session_token(&self, client_id: &str) -> Option<CancellationToken> {
        let map = self.inner.lock().unwrap();
        map.get(client_id).map(|s| s.session_cancel.clone())
    }

    pub fn is_online(&self, client_id: &str) -> bool {
        let map = self.inner.lock().unwrap();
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
        let mut map = self.inner.lock().unwrap();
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
        (id, rx)
    }

    /// Drop a work connection from the registry (closed, refused or finished).
    pub fn work_closed(&self, client_id: &str, work_id: u64) {
        let mut map = self.inner.lock().unwrap();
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
        let mut map = self.inner.lock().unwrap();
        let slot = map.get_mut(client_id)?;
        let found = slot.ready.iter().position(|id| {
            slot.works
                .iter()
                .find(|w| w.id == *id)
                .map(|w| matches!(&w.state, WorkState::Ready(t) if t == tunnel) && !w.cmd.is_closed())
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
        let mut map = self.inner.lock().unwrap();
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
    pub async fn acquire(
        self: &Arc<Self>,
        client_id: &str,
        tunnel: &str,
        mode: &str,
    ) -> Result<AttachedWork, AttachError> {
        if let Some((work_id, cmd)) = self.pop_ready(client_id, tunnel) {
            let (rtx, rrx) = oneshot::channel();
            if cmd.send(WorkCmd::Take { reply: rtx }).is_ok() {
                match tokio::time::timeout(HANDOVER_TIMEOUT, rrx).await {
                    Ok(Ok(conn)) => return Ok(self.lease(client_id, work_id, conn)),
                    _ => {
                        self.work_closed(client_id, work_id);
                        return Err(AttachError::Timeout);
                    }
                }
            }
            self.work_closed(client_id, work_id);
            return Err(AttachError::NoIdle);
        }
        let Some((work_id, cmd)) = self.pop_idle(client_id) else {
            return Err(AttachError::NoIdle);
        };
        let (rtx, rrx) = oneshot::channel();
        if cmd
            .send(WorkCmd::Attach {
                tunnel: tunnel.to_string(),
                mode: mode.to_string(),
                reply: rtx,
            })
            .is_err()
        {
            self.work_closed(client_id, work_id);
            return Err(AttachError::NoIdle);
        }
        match tokio::time::timeout(HANDOVER_TIMEOUT, rrx).await {
            Ok(Ok(conn)) => Ok(self.lease(client_id, work_id, conn)),
            _ => {
                self.work_closed(client_id, work_id);
                Err(AttachError::Timeout)
            }
        }
    }

    fn lease(self: &Arc<Self>, client_id: &str, work_id: u64, conn: RawWorkConn) -> AttachedWork {
        let session_cancel = {
            let map = self.inner.lock().unwrap();
            map.get(client_id)
                .map(|s| s.session_cancel.clone())
                .unwrap_or_default()
        };
        AttachedWork {
            lease: WorkLease {
                registry: self.clone(),
                client_id: client_id.to_string(),
                work_id,
            },
            conn,
            session_cancel,
        }
    }

    /// Rate-limit NEED_WORK to at most once per `min_interval_ms` per client.
    pub fn allow_need_work(&self, client_id: &str, now: u64, min_interval_ms: u64) -> bool {
        let mut map = self.inner.lock().unwrap();
        let slot = map.entry(client_id.to_string()).or_default();
        if now.saturating_sub(slot.last_need_ms) < min_interval_ms {
            return false;
        }
        slot.last_need_ms = now;
        true
    }

    /// Unattached connections: generic idle + bound ready.
    pub fn idle_count(&self, client_id: &str) -> u32 {
        let mut map = self.inner.lock().unwrap();
        match map.get_mut(client_id) {
            Some(slot) => {
                slot.prune();
                (slot.idle.len() + slot.ready.len()) as u32
            }
            None => 0,
        }
    }

    pub fn work_conns(&self, client_id: &str) -> u32 {
        let mut map = self.inner.lock().unwrap();
        match map.get_mut(client_id) {
            Some(slot) => {
                slot.prune();
                (slot.works.len() + slot.mux.len()) as u32
            }
            None => 0,
        }
    }

    /// Connections currently in use (attached work conns + active mux streams).
    pub fn active_streams(&self, client_id: &str) -> u32 {
        let mut map = self.inner.lock().unwrap();
        match map.get_mut(client_id) {
            Some(slot) => {
                slot.prune();
                let attached = slot
                    .works
                    .iter()
                    .filter(|w| matches!(w.state, WorkState::Attached))
                    .count();
                let mux: usize = slot.mux.iter().map(|(_, c)| c.active_streams()).sum();
                (attached + mux) as u32
            }
            None => 0,
        }
    }

    // ---- mux-mode sessions ----------------------------------------------

    pub fn add_mux_conn(&self, client_id: &str, ctl: MuxCtl) -> u64 {
        let id = self.next_id();
        let mut map = self.inner.lock().unwrap();
        let slot = map.entry(client_id.to_string()).or_default();
        slot.mux.push((id, ctl));
        id
    }

    pub fn remove_mux_conn(&self, client_id: &str, id: u64) {
        let mut map = self.inner.lock().unwrap();
        if let Some(slot) = map.get_mut(client_id) {
            slot.mux.retain(|(i, _)| *i != id);
        }
    }

    /// Pick the live mux session with the fewest in-flight streams (§2).
    pub fn pick_mux(&self, client_id: &str) -> Option<MuxCtl> {
        let mut map = self.inner.lock().unwrap();
        let slot = map.get_mut(client_id)?;
        slot.mux.retain(|(_, c)| !c.is_closed());
        slot.mux
            .iter()
            .min_by_key(|(_, c)| c.active_streams())
            .map(|(_, c)| c.clone())
    }

    pub fn mux_conn_count(&self, client_id: &str) -> u32 {
        let mut map = self.inner.lock().unwrap();
        match map.get_mut(client_id) {
            Some(slot) => {
                slot.mux.retain(|(_, c)| !c.is_closed());
                slot.mux.len() as u32
            }
            None => 0,
        }
    }

    // ---- stats -----------------------------------------------------------

    /// Snapshot for `StatsSnapshot.clients`, including configured-but-offline clients.
    pub fn snapshot(&self, configured: &[String]) -> BTreeMap<String, ClientSnapshot> {
        let mut map = self.inner.lock().unwrap();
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
                work_conns: if online {
                    (slot.works.len() + slot.mux.len()) as u32
                } else {
                    0
                },
                idle_conns: if online {
                    (slot.idle.len() + slot.ready.len()) as u32
                } else {
                    0
                },
                version: slot.version.clone(),
            }
        }
        None => ClientSnapshot {
            online: false,
            remote_addr: String::new(),
            connected_at: 0,
            work_conns: 0,
            idle_conns: 0,
            version: String::new(),
        },
    }
}
