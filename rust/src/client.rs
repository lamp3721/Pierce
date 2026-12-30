//! pierce-core client: outbound control connection + work connection pool.
//!
//! Default transport is `pool`: the client keeps `pool_target` idle work
//! connections ready; the server takes one, sends `ATTACH`, waits for
//! `ATTACH_OK` and from then on the socket carries raw bytes (§1.2).
//! `transport = "mux"` keeps the older multiplexed sessions.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use bytes::Buf;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

use crate::mux::{self, IncomingStream, MuxConfig};
use crate::proto::{
    write_frame, AttachPayload, ConfigPayload, ConfigTunnel, Frame, FrameReader, FrameType,
    HelloErrPayload, HelloOkPayload, HelloPayload, NeedWorkPayload, StatsPayload, StatsTunnel,
};
use crate::util::{copy_bidirectional_cancellable, copy_bidirectional_idle, now_ms, rand_u64, PrefixedIo};
use crate::VERSION;

/// A borrowed work connection has no idle timeout.
const FOREVER: Duration = Duration::from_secs(365 * 24 * 3600);
/// Local dial timeout after `ATTACH` (§1.2.3).
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// `pierce-core client --config <toml>` (§5).
#[derive(Debug, Clone, Deserialize)]
pub struct ClientFileConfig {
    pub server: String,
    pub client_id: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub transport: Option<String>,
    /// Idle pool target (pool) / number of mux sessions (mux).
    #[serde(default)]
    pub pool: Option<u32>,
    #[serde(default)]
    pub pool_max: Option<u32>,
    /// Force bound direct mode even with more than one tunnel configured.
    #[serde(default)]
    pub direct: Option<bool>,
    #[serde(default)]
    pub tunnels: Vec<ClientTunnelCfg>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ClientTunnelCfg {
    pub name: String,
    /// `http` | `https` | `tcp` (defaults to `https`, matching the server).
    #[serde(default = "default_mode")]
    pub mode: String,
    pub local: String,
}

fn default_mode() -> String {
    "https".to_string()
}

pub fn parse_client_config(toml_str: &str) -> Result<ClientFileConfig> {
    let cfg: ClientFileConfig = toml::from_str(toml_str)?;
    if cfg.server.is_empty() {
        bail!("config: `server` is required");
    }
    if cfg.client_id.is_empty() {
        bail!("config: `client_id` is required");
    }
    Ok(cfg)
}

pub fn load_client_config(path: &str) -> Result<ClientFileConfig> {
    let text =
        std::fs::read_to_string(path).map_err(|e| anyhow!("cannot read config {path}: {e}"))?;
    parse_client_config(&text)
}

#[derive(Debug, Default)]
pub struct ClientTunnelStats {
    pub rx_bytes: AtomicU64,
    pub tx_bytes: AtomicU64,
    pub dial_errors: AtomicU64,
}

const TRANSPORT_POOL: u8 = 0;
const TRANSPORT_MUX: u8 = 1;

struct State {
    cfg: ClientFileConfig,
    tunnels: RwLock<HashMap<String, ClientTunnelCfg>>,
    transport: AtomicU8,
    pool_target: AtomicU32,
    pool_max: AtomicU32,
    /// Work connections currently attached (borrowed by the server).
    attached: AtomicU32,
    stream_window: AtomicU32,
    heartbeat_sec: AtomicU64,
    stats: RwLock<HashMap<String, Arc<ClientTunnelStats>>>,
    ready: AtomicBool,
    ready_notify: tokio::sync::Notify,
    work_notify: tokio::sync::Notify,
    /// Bound-direct decision used by the current generation of work conns.
    config_seen: AtomicBool,
    binding: RwLock<Option<String>>,
    /// Cancelled when the tunnel table changes in a way that invalidates the
    /// existing work connections (bound tunnel appears/disappears).
    generation: RwLock<tokio_util::sync::CancellationToken>,
    generation_id: AtomicU64,
}

impl State {
    fn new(cfg: ClientFileConfig) -> Arc<State> {
        let mut tunnels = HashMap::new();
        for t in &cfg.tunnels {
            tunnels.insert(t.name.clone(), t.clone());
        }
        let mux_mode = cfg
            .transport
            .as_deref()
            .map(|t| t.eq_ignore_ascii_case("mux"))
            .unwrap_or(false);
        let st = Arc::new(State {
            pool_target: AtomicU32::new(cfg.pool.unwrap_or(32).max(1)),
            pool_max: AtomicU32::new(cfg.pool_max.unwrap_or(128).max(1)),
            attached: AtomicU32::new(0),
            transport: AtomicU8::new(if mux_mode {
                TRANSPORT_MUX
            } else {
                TRANSPORT_POOL
            }),
            stream_window: AtomicU32::new(crate::config::default_stream_window()),
            heartbeat_sec: AtomicU64::new(crate::config::default_heartbeat_sec()),
            cfg,
            tunnels: RwLock::new(tunnels),
            stats: RwLock::new(HashMap::new()),
            ready: AtomicBool::new(false),
            ready_notify: tokio::sync::Notify::new(),
            work_notify: tokio::sync::Notify::new(),
            config_seen: AtomicBool::new(false),
            binding: RwLock::new(None),
            generation: RwLock::new(tokio_util::sync::CancellationToken::new()),
            generation_id: AtomicU64::new(0),
        });
        st
    }

    fn is_mux(&self) -> bool {
        self.transport.load(Ordering::Relaxed) == TRANSPORT_MUX
    }

    /// Bound direct mode (§1.2.A) applies when the client has exactly one
    /// tunnel (or `direct = true`): work connections are dialed to the local
    /// target ahead of time and the gateway forwards bytes with zero frames.
    fn direct_tunnel(&self) -> Option<String> {
        let map = self.tunnels.read().unwrap();
        self.direct_tunnel_of(&map)
    }

    fn tunnel_local(&self, name: &str) -> Option<String> {
        self.tunnels
            .read()
            .unwrap()
            .get(name)
            .map(|t| t.local.clone())
    }

    fn tunnel_stats(&self, name: &str) -> Arc<ClientTunnelStats> {
        {
            let map = self.stats.read().unwrap();
            if let Some(s) = map.get(name) {
                return s.clone();
            }
        }
        let mut map = self.stats.write().unwrap();
        map.entry(name.to_string())
            .or_insert_with(|| Arc::new(ClientTunnelStats::default()))
            .clone()
    }

    fn set_tunnels(&self, tunnels: Vec<ConfigTunnel>) {
        let mut new_map: HashMap<String, ClientTunnelCfg> = HashMap::new();
        for t in tunnels {
            new_map.insert(
                t.name.clone(),
                ClientTunnelCfg {
                    name: t.name,
                    mode: t.mode,
                    local: t.local,
                },
            );
        }
        // Compute the bound-direct decision from the *new* table and publish the
        // generation bump before the table itself, so a reader that sees the new
        // table always sees the new generation (no half-applied state).
        let new_binding = self.direct_tunnel_of(&new_map);
        let changed = {
            let mut b = self.binding.write().unwrap();
            if *b != new_binding {
                *b = new_binding;
                true
            } else {
                false
            }
        };
        if changed {
            tracing::debug!(binding = ?self.binding.read().unwrap(), "tunnel binding changed, resetting work pool");
            {
                let mut g = self.generation.write().unwrap();
                g.cancel();
                *g = tokio_util::sync::CancellationToken::new();
            }
            self.generation_id.fetch_add(1, Ordering::Relaxed);
        }
        {
            let mut map = self.tunnels.write().unwrap();
            *map = new_map;
        }
        self.config_seen.store(true, Ordering::Release);
        if changed {
            self.work_notify.notify_waiters();
        }
    }

    fn direct_tunnel_of(&self, map: &HashMap<String, ClientTunnelCfg>) -> Option<String> {
        if map.is_empty() {
            return None;
        }
        if map.len() == 1 || self.cfg.direct == Some(true) {
            map.keys().next().cloned()
        } else {
            None
        }
    }

    fn generation_token(&self) -> tokio_util::sync::CancellationToken {
        self.generation.read().unwrap().clone()
    }

    fn update_from_hello_ok(&self, ok: &HelloOkPayload) {
        if ok.pool_target > 0 {
            self.pool_target.store(ok.pool_target, Ordering::Relaxed);
        }
        if ok.stream_window > 0 {
            self.stream_window.store(ok.stream_window, Ordering::Relaxed);
        }
        if ok.heartbeat_sec > 0 {
            self.heartbeat_sec.store(ok.heartbeat_sec, Ordering::Relaxed);
        }
        if ok.transport.eq_ignore_ascii_case("mux") {
            self.transport.store(TRANSPORT_MUX, Ordering::Relaxed);
        } else if !ok.transport.is_empty() {
            self.transport.store(TRANSPORT_POOL, Ordering::Relaxed);
        }
    }

    fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
        self.ready_notify.notify_waiters();
    }

    async fn wait_ready(&self) {
        loop {
            if self.ready.load(Ordering::Acquire) {
                return;
            }
            tokio::select! {
                _ = self.ready_notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
    }

    fn stats_payload(&self) -> StatsPayload {
        let map = self.stats.read().unwrap();
        let mut tunnels = std::collections::BTreeMap::new();
        for (name, st) in map.iter() {
            tunnels.insert(
                name.clone(),
                StatsTunnel {
                    rx_bytes: st.rx_bytes.load(Ordering::Relaxed),
                    tx_bytes: st.tx_bytes.load(Ordering::Relaxed),
                    dial_errors: st.dial_errors.load(Ordering::Relaxed),
                },
            );
        }
        StatsPayload { tunnels }
    }

    fn hello(&self, role: &str) -> HelloPayload {
        HelloPayload {
            magic: HelloPayload::MAGIC.to_string(),
            version: HelloPayload::VERSION,
            client_id: self.cfg.client_id.clone(),
            token: self.cfg.token.clone(),
            role: role.to_string(),
            work_conns: 0,
            client_version: VERSION.to_string(),
            tunnel: if role == "work" {
                self.direct_tunnel()
            } else {
                None
            },
        }
    }
}

/// Run the client forever: control connection + work connection pool.
pub async fn run(cfg: ClientFileConfig) -> Result<()> {
    let state = State::new(cfg);
    tracing::info!(
        server = %state.cfg.server,
        client_id = %state.cfg.client_id,
        pool = state.pool_target.load(Ordering::Relaxed),
        "pierce client starting"
    );

    {
        let st = state.clone();
        tokio::spawn(async move { pool_supervisor(st).await });
    }

    let mut backoff = 1u64;
    loop {
        match control_once(state.clone()).await {
            Ok(()) => {
                backoff = 1;
                tracing::debug!("control connection closed, reconnecting");
            }
            Err(e) => {
                tracing::warn!(error = %e, "control connection failed");
            }
        }
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(30);
    }
}

async fn control_once(state: Arc<State>) -> Result<()> {
    let stream = TcpStream::connect(&state.cfg.server)
        .await
        .map_err(|e| anyhow!("connect {}: {e}", state.cfg.server))?;
    let _ = stream.set_nodelay(true);
    let (rd, mut wr) = tokio::io::split(stream);
    let mut reader = FrameReader::new(rd);

    let hello = state.hello("control");
    write_frame(&mut wr, &Frame::json(FrameType::Hello, 0, &hello)?).await?;

    let frame = tokio::time::timeout(Duration::from_secs(5), reader.read_frame())
        .await
        .map_err(|_| anyhow!("handshake timeout"))??;
    match frame.typ {
        FrameType::HelloOk => {
            let ok: HelloOkPayload = frame.json_payload()?;
            tracing::info!(
                session = %ok.session,
                transport = %ok.transport,
                pool_target = ok.pool_target,
                heartbeat_sec = ok.heartbeat_sec,
                "control connection established"
            );
            state.update_from_hello_ok(&ok);
            state.mark_ready();
            state.work_notify.notify_waiters();
        }
        FrameType::HelloErr => {
            let e: HelloErrPayload = frame.json_payload().unwrap_or_else(|_| HelloErrPayload {
                code: "unknown".into(),
                message: String::new(),
            });
            bail!("HELLO rejected: {} ({})", e.code, e.message);
        }
        other => bail!("unexpected handshake frame {other:?}"),
    }

    let heartbeat = Duration::from_secs(state.heartbeat_sec.load(Ordering::Relaxed).max(1));
    let dead_after_ms = (heartbeat.as_secs() * 3).max(45) * 1000;
    let mut hb_ticker = tokio::time::interval(heartbeat);
    hb_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut stats_ticker = tokio::time::interval(Duration::from_secs(5));
    stats_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_rx = now_ms();

    loop {
        tokio::select! {
            _ = hb_ticker.tick() => {
                if now_ms().saturating_sub(last_rx) > dead_after_ms {
                    bail!("heartbeat timeout");
                }
                write_frame(&mut wr, &Frame::ping(&rand_u64().to_be_bytes())).await?;
            }
            _ = stats_ticker.tick() => {
                let payload = state.stats_payload();
                let f = Frame::json(FrameType::Stats, 0, &payload)?;
                write_frame(&mut wr, &f).await?;
            }
            r = reader.read_frame() => match r {
                Ok(frame) => {
                    last_rx = now_ms();
                    match frame.typ {
                        FrameType::Config => {
                            let p: ConfigPayload = frame.json_payload()?;
                            tracing::info!(tunnels = p.tunnels.len(), "received CONFIG");
                            state.set_tunnels(p.tunnels);
                        }
                        FrameType::NeedWork => {
                            let p: NeedWorkPayload = frame.json_payload()?;
                            tracing::debug!(count = p.count, "NEED_WORK");
                            state.work_notify.notify_waiters();
                        }
                        FrameType::Ping => {
                            write_frame(&mut wr, &Frame::pong(&frame.payload)).await?;
                        }
                        FrameType::Pong => {}
                        FrameType::GoAway => {
                            tracing::info!("server sent GOAWAY");
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

async fn pool_supervisor(state: Arc<State>) {
    state.wait_ready().await;
    if state.is_mux() {
        mux_supervisor(state).await;
        return;
    }
    // Wait for the first CONFIG frame (the server sends it right after
    // HELLO_OK): the tunnel table decides whether this client is in bound
    // direct mode, and spawning work connections with the wrong binding would
    // waste a whole pool generation.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1000);
    while !state.config_seen.load(Ordering::Acquire) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    pool_worker_supervisor(state).await;
}

// ---------------------------------------------------------------------------
// pool transport
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct WorkerSlot {
    idle: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    attached: Arc<AtomicBool>,
    ever_idle: Arc<AtomicBool>,
}

impl WorkerSlot {
    fn new() -> WorkerSlot {
        WorkerSlot {
            idle: Arc::new(AtomicBool::new(false)),
            done: Arc::new(AtomicBool::new(false)),
            attached: Arc::new(AtomicBool::new(false)),
            ever_idle: Arc::new(AtomicBool::new(false)),
        }
    }
}

async fn pool_worker_supervisor(state: Arc<State>) {
    let mut slots: Vec<WorkerSlot> = Vec::new();
    let mut backoff_ms: u64 = 0;
    let mut retry_at: u64 = 0;
    let mut generation = state.generation_id.load(Ordering::Relaxed);
    loop {
        let cur_generation = state.generation_id.load(Ordering::Relaxed);
        if cur_generation != generation {
            // Tunnel table changed: old workers are being cancelled, start over.
            generation = cur_generation;
            slots.clear();
            state.attached.store(0, Ordering::Relaxed);
            backoff_ms = 0;
            retry_at = 0;
        }
        let mut failed = 0u32;
        slots.retain(|s| {
            let finished = s.done.load(Ordering::Acquire) || s.attached.load(Ordering::Acquire);
            if finished && !s.ever_idle.load(Ordering::Acquire) {
                failed += 1;
            }
            !finished
        });
        if failed > 0 {
            backoff_ms = if backoff_ms == 0 {
                500
            } else {
                (backoff_ms * 2).min(30_000)
            };
            retry_at = now_ms() + backoff_ms;
        }

        // §10 ruling 7: idle + attached <= pool_max.
        let max = state.pool_max.load(Ordering::Relaxed).max(1);
        let attached = state.attached.load(Ordering::Relaxed);
        let target = state
            .pool_target
            .load(Ordering::Relaxed)
            .min(max.saturating_sub(attached));
        if slots.len() < target as usize && now_ms() >= retry_at {
            tracing::debug!(slots = slots.len(), attached, target, "spawning work conns");
            for _ in 0..(target as usize - slots.len()) {
                let slot = WorkerSlot::new();
                slots.push(slot.clone());
                let st = state.clone();
                tokio::spawn(async move { work_conn_loop(st, slot).await });
            }
        }
        let idle = slots.iter().filter(|s| s.idle.load(Ordering::Acquire)).count() as u32;
        if idle >= target && attached == 0 {
            backoff_ms = 0;
        }

        tokio::select! {
            _ = state.work_notify.notified() => {}
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
    }
}

async fn work_conn_loop(state: Arc<State>, slot: WorkerSlot) {
    if let Err(e) = work_conn_once(state.clone(), slot.clone()).await {
        tracing::debug!(error = %e, "work connection failed");
    }
    slot.idle.store(false, Ordering::Release);
    slot.done.store(true, Ordering::Release);
    if slot.attached.load(Ordering::Acquire) {
        state.attached.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn work_conn_once(state: Arc<State>, slot: WorkerSlot) -> Result<()> {
    let stream = TcpStream::connect(&state.cfg.server)
        .await
        .map_err(|e| anyhow!("connect {}: {e}", state.cfg.server))?;
    let _ = stream.set_nodelay(true);
    crate::util::set_quickack(&stream);
    let (rd, mut wr) = tokio::io::split(stream);
    let mut reader = FrameReader::new(rd);

    let hello = state.hello("work");
    let bound = hello.tunnel.clone();
    write_frame(&mut wr, &Frame::json(FrameType::Hello, 0, &hello)?).await?;
    let frame = tokio::time::timeout(Duration::from_secs(5), reader.read_frame())
        .await
        .map_err(|_| anyhow!("handshake timeout"))??;
    let gen_token = state.generation_token();
    match frame.typ {
        FrameType::HelloOk => {
            let ok: HelloOkPayload = frame.json_payload()?;
            state.update_from_hello_ok(&ok);
        }
        FrameType::HelloErr => {
            let e: HelloErrPayload = frame.json_payload().unwrap_or_else(|_| HelloErrPayload {
                code: "unknown".into(),
                message: String::new(),
            });
            bail!("work HELLO rejected: {} ({})", e.code, e.message);
        }
        other => bail!("unexpected handshake frame {other:?}"),
    }

    if let Some(tunnel) = bound {
        return direct_relay(state, slot, tunnel, reader, wr, gen_token).await;
    }

    slot.ever_idle.store(true, Ordering::Release);
    slot.idle.store(true, Ordering::Release);

    // Idle in the pool: wait for ATTACH (or PING/GOAWAY).
    loop {
        let frame = tokio::select! {
            _ = gen_token.cancelled() => return Ok(()),
            r = reader.read_frame() => match r {
                Ok(f) => f,
                Err(_) => return Ok(()),
            },
        };
        match frame.typ {
            FrameType::Ping => {
                write_frame(&mut wr, &Frame::pong(&frame.payload)).await?;
            }
            FrameType::GoAway => return Ok(()),
            FrameType::Attach => {
                let p: AttachPayload = match frame.json_payload() {
                    Ok(p) => p,
                    Err(_) => return Ok(()),
                };
                slot.idle.store(false, Ordering::Release);
                state.attached.fetch_add(1, Ordering::Relaxed);
                slot.attached.store(true, Ordering::Release);
                // Optimistic attach (§1.2.B): dial now; bytes that arrived
                // meanwhile stay in the socket buffer / our leftover prefix.
                let local = match state.tunnel_local(&p.tunnel) {
                    Some(l) => l,
                    None => {
                        tracing::debug!(tunnel = %p.tunnel, "ATTACH for unknown tunnel, closing");
                        return Ok(());
                    }
                };
                let stats = state.tunnel_stats(&p.tunnel);
                let conn =
                    match tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(&local)).await {
                        Ok(Ok(c)) => c,
                        _ => {
                            stats.dial_errors.fetch_add(1, Ordering::Relaxed);
                            tracing::debug!(tunnel = %p.tunnel, local = %local, "dial local failed");
                            return Ok(());
                        }
                    };
                let _ = conn.set_nodelay(true);
                crate::util::set_quickack(&conn);
                tracing::debug!(tunnel = %p.tunnel, local = %local, mode = %p.mode, "attached");
                let (rd, leftover) = reader.into_parts();
                let io = PrefixedIo::new(leftover, rd, wr);
                let counted = LocalCounting { inner: conn, stats };
                let _ = copy_bidirectional_cancellable(counted, io, gen_token).await;
                return Ok(());
            }
            _ => {}
        }
    }
}

/// Bound direct mode: the local target is dialed before the server ever asks
/// for the connection, so the ready pool holds already-connected sockets.
async fn direct_relay(
    state: Arc<State>,
    slot: WorkerSlot,
    tunnel: String,
    reader: FrameReader<tokio::io::ReadHalf<TcpStream>>,
    wr: tokio::io::WriteHalf<TcpStream>,
    gen_token: tokio_util::sync::CancellationToken,
) -> Result<()> {
    let local = state
        .tunnel_local(&tunnel)
        .ok_or_else(|| anyhow!("unknown tunnel {tunnel}"))?;
    let stats = state.tunnel_stats(&tunnel);
    let conn = match tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(&local)).await {
        Ok(Ok(c)) => c,
        _ => {
            stats.dial_errors.fetch_add(1, Ordering::Relaxed);
            bail!("dial {local} failed");
        }
    };
    let _ = conn.set_nodelay(true);
    crate::util::set_quickack(&conn);
    slot.ever_idle.store(true, Ordering::Release);
    slot.idle.store(true, Ordering::Release);
    tracing::debug!(tunnel = %tunnel, "ready conn dialed local");

    let (rd, leftover) = reader.into_parts();
    let mut io = PrefixedIo::new(leftover, rd, wr);

    // Phase 1: the connection sits in the ready pool. The server may send
    // PING frames while it is idle; answer them with PONG. The first non-PING
    // bytes are the raw payload and switch us to pure byte relay.
    let mut pre = bytes::BytesMut::with_capacity(256);
    loop {
        if !pre.is_empty() && pre[0] != 0x14 {
            break;
        }
        if pre.len() >= 18 {
            let is_ping =
                pre[0] == 0x14 && u32::from_be_bytes([pre[6], pre[7], pre[8], pre[9]]) == 8;
            if is_ping {
                let payload = bytes::Bytes::copy_from_slice(&pre[10..18]);
                pre.advance(18);
                write_frame(&mut io, &Frame::pong(&payload)).await?;
                continue;
            }
            break;
        }
        use tokio::io::AsyncReadExt;
        let n = tokio::select! {
            _ = gen_token.cancelled() => return Ok(()),
            r = io.read_buf(&mut pre) => r?,
        };
        if n == 0 {
            bail!("tunnel closed");
        }
    }

    tracing::debug!(tunnel = %tunnel, pre = pre.len(), "direct relay starting");
    slot.idle.store(false, Ordering::Release);
    state.attached.fetch_add(1, Ordering::Relaxed);
    slot.attached.store(true, Ordering::Release);
    let (r, w) = tokio::io::split(io);
    let io2 = PrefixedIo::new(pre.freeze(), r, w);
    let counted = LocalCounting { inner: conn, stats };
    let _ = copy_bidirectional_cancellable(counted, io2, gen_token).await;
    Ok(())
}

/// Counts bytes on the local (backend) socket: read → `rx_bytes`, write → `tx_bytes`.
struct LocalCounting<S> {
    inner: S,
    stats: Arc<ClientTunnelStats>,
}

impl<S: AsyncRead + Unpin> AsyncRead for LocalCounting<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &r {
            let n = buf.filled().len() - before;
            if n > 0 {
                self.stats.rx_bytes.fetch_add(n as u64, Ordering::Relaxed);
            }
        }
        r
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for LocalCounting<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &r {
            if *n > 0 {
                self.stats.tx_bytes.fetch_add(*n as u64, Ordering::Relaxed);
            }
        }
        r
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

// ---------------------------------------------------------------------------
// mux transport (optional)
// ---------------------------------------------------------------------------

async fn mux_supervisor(state: Arc<State>) {
    let mut workers: Vec<tokio_util::sync::CancellationToken> = Vec::new();
    loop {
        let want = state.pool_target.load(Ordering::Relaxed).max(1) as usize;
        while workers.len() < want {
            let cancel = tokio_util::sync::CancellationToken::new();
            workers.push(cancel.clone());
            let st = state.clone();
            tokio::spawn(async move { mux_session_loop(st, cancel).await });
        }
        while workers.len() > want {
            if let Some(c) = workers.pop() {
                c.cancel();
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn mux_session_loop(state: Arc<State>, cancel: tokio_util::sync::CancellationToken) {
    let mut backoff = 1u64;
    loop {
        if cancel.is_cancelled() {
            return;
        }
        if let Err(e) = mux_session_once(state.clone(), cancel.clone()).await {
            tracing::debug!(error = %e, "mux session failed");
        }
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_secs(backoff)) => {}
        }
        backoff = (backoff * 2).min(30);
    }
}

async fn mux_session_once(
    state: Arc<State>,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<()> {
    let stream = TcpStream::connect(&state.cfg.server)
        .await
        .map_err(|e| anyhow!("connect {}: {e}", state.cfg.server))?;
    let _ = stream.set_nodelay(true);
    let (rd, mut wr) = tokio::io::split(stream);
    let mut reader = FrameReader::new(rd);
    let hello = state.hello("work");
    write_frame(&mut wr, &Frame::json(FrameType::Hello, 0, &hello)?).await?;
    let frame = tokio::time::timeout(Duration::from_secs(5), reader.read_frame())
        .await
        .map_err(|_| anyhow!("handshake timeout"))??;
    match frame.typ {
        FrameType::HelloOk => {
            let ok: HelloOkPayload = frame.json_payload()?;
            state.update_from_hello_ok(&ok);
        }
        FrameType::HelloErr => {
            let e: HelloErrPayload = frame.json_payload().unwrap_or_else(|_| HelloErrPayload {
                code: "unknown".into(),
                message: String::new(),
            });
            bail!("mux HELLO rejected: {} ({})", e.code, e.message);
        }
        other => bail!("unexpected handshake frame {other:?}"),
    }
    let (rd, leftover) = reader.into_parts();
    let io = PrefixedIo::new(leftover, rd, wr);
    let window = state.stream_window.load(Ordering::Relaxed);
    let (ctl, mut incoming) = mux::spawn(io, MuxConfig::client(window));
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                ctl.goaway("client shutting down");
                break;
            }
            inc = incoming.recv() => match inc {
                Some(inc) => {
                    let st = state.clone();
                    tokio::spawn(async move { handle_open(st, inc).await });
                }
                None => break,
            },
            _ = ctl.wait_closed() => break,
        }
    }
    Ok(())
}

async fn handle_open(state: Arc<State>, inc: IncomingStream) {
    let IncomingStream {
        id,
        tunnel,
        proto,
        stream,
    } = inc;
    let local = match state.tunnel_local(&tunnel) {
        Some(l) => l,
        None => {
            tracing::debug!(stream = id, tunnel = %tunnel, "OPEN for unknown tunnel");
            drop(stream);
            return;
        }
    };
    let stats = state.tunnel_stats(&tunnel);
    let conn = match tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(&local)).await {
        Ok(Ok(c)) => c,
        _ => {
            stats.dial_errors.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(stream = id, tunnel = %tunnel, local = %local, "dial local failed");
            drop(stream);
            return;
        }
    };
    let _ = conn.set_nodelay(true);
    let counted = LocalCounting {
        inner: conn,
        stats: stats.clone(),
    };
    if let Err(e) = copy_bidirectional_idle(counted, stream, FOREVER).await {
        tracing::debug!(error = %e, stream = id, tunnel = %tunnel, proto = %proto, "stream closed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_contract_client_toml() {
        let toml_str = r#"
server    = "127.0.0.1:7000"
client_id = "home"
token     = "abc"
transport = "pool"
pool      = 32
pool_max  = 128

[[tunnels]]
name  = "web1"
mode  = "https"
local = "127.0.0.1:8080"
"#;
        let cfg = parse_client_config(toml_str).unwrap();
        assert_eq!(cfg.server, "127.0.0.1:7000");
        assert_eq!(cfg.client_id, "home");
        assert_eq!(cfg.token, "abc");
        assert_eq!(cfg.pool, Some(32));
        assert_eq!(cfg.pool_max, Some(128));
        assert_eq!(cfg.transport.as_deref(), Some("pool"));
        assert_eq!(cfg.tunnels.len(), 1);
        assert_eq!(cfg.tunnels[0].name, "web1");
        assert_eq!(cfg.tunnels[0].mode, "https");
        assert_eq!(cfg.tunnels[0].local, "127.0.0.1:8080");
    }

    #[test]
    fn pool_transport_is_the_default() {
        let cfg = parse_client_config("server = \"127.0.0.1:7000\"\nclient_id = \"home\"\n").unwrap();
        let st = State::new(cfg);
        assert!(!st.is_mux());
        assert_eq!(st.pool_target.load(Ordering::Relaxed), 32);
        assert_eq!(st.pool_max.load(Ordering::Relaxed), 128);
    }

    #[test]
    fn missing_server_is_an_error() {
        assert!(parse_client_config("client_id = \"home\"").is_err());
    }

    #[test]
    fn tunnel_table_follows_config_frames() {
        let cfg =
            parse_client_config("server = \"127.0.0.1:7000\"\nclient_id = \"home\"\n").unwrap();
        let st = State::new(cfg);
        assert!(st.tunnel_local("web1").is_none());
        st.set_tunnels(vec![ConfigTunnel {
            name: "web1".into(),
            mode: "https".into(),
            local: "127.0.0.1:8080".into(),
        }]);
        assert_eq!(st.tunnel_local("web1").as_deref(), Some("127.0.0.1:8080"));
        st.set_tunnels(vec![]);
        assert!(st.tunnel_local("web1").is_none());
    }

    #[test]
    fn hello_ok_switches_transport_and_pool_size() {
        let cfg =
            parse_client_config("server = \"127.0.0.1:7000\"\nclient_id = \"home\"\n").unwrap();
        let st = State::new(cfg);
        st.update_from_hello_ok(&HelloOkPayload {
            session: "x".into(),
            heartbeat_sec: 15,
            transport: "pool".into(),
            pool_target: 8,
            stream_window: 4194304,
        });
        assert_eq!(st.pool_target.load(Ordering::Relaxed), 8);
        assert!(!st.is_mux());
        st.update_from_hello_ok(&HelloOkPayload {
            session: "x".into(),
            heartbeat_sec: 15,
            transport: "mux".into(),
            pool_target: 2,
            stream_window: 4194304,
        });
        assert!(st.is_mux());
        assert_eq!(st.stream_window.load(Ordering::Relaxed), 4194304);
    }
}
