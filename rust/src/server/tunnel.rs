//! Tunnel listener (:7000): HELLO handshake, control connections and work
//! connections (pool = raw 1:1 relay, mux = multiplexed sessions).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::mux::{self, MuxConfig};
use crate::proto::{
    write_frame, AttachPayload, ConfigPayload, ConfigTunnel, Frame, FrameReader, FrameType,
    HelloErrPayload, HelloOkPayload, HelloPayload, StatsPayload,
};
use crate::server::registry::{RawWorkConn, WorkCmd};
use crate::server::{ActiveConfig, ServerState};
use crate::util::{now_ms, rand_u64, random_hex16, PrefixedIo};

/// Handshake must complete within this long (§10 ruling 5).
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// Idle work connection: keep-alive PING after 55s, close after 90s (§1.2.5).
const IDLE_PING_MS: u64 = 55_000;
const IDLE_MAX_MS: u64 = 90_000;
/// mux mode: number of mux sessions requested by default (§1.3).
const MUX_SESSIONS: u32 = 2;

pub async fn run_tunnel(listener: TcpListener, state: Arc<ServerState>, cancel: CancellationToken) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            res = listener.accept() => match res {
                Ok((stream, peer)) => {
                    let st = state.clone();
                    tokio::spawn(async move {
                        handle_conn(stream, peer, st).await;
                    });
                }
                Err(e) => {
                    tracing::warn!(error = %e, "tunnel accept failed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }
    tracing::debug!("tunnel listener stopped");
}

async fn reject<W: tokio::io::AsyncWrite + Unpin>(wr: &mut W, code: &str, message: &str) {
    let frame = Frame::json(
        FrameType::HelloErr,
        0,
        &HelloErrPayload {
            code: code.to_string(),
            message: message.to_string(),
        },
    );
    if let Ok(f) = frame {
        let _ = write_frame(wr, &f).await;
    }
}

async fn handle_conn(stream: TcpStream, peer: SocketAddr, state: Arc<ServerState>) {
    let _ = stream.set_nodelay(true);
    let (rd, mut wr) = tokio::io::split(stream);
    let mut reader = FrameReader::new(rd);

    let frame = match timeout(HELLO_TIMEOUT, reader.read_frame()).await {
        Ok(Ok(f)) => f,
        Ok(Err(e)) => {
            tracing::debug!(error = %e, %peer, "handshake read failed");
            return;
        }
        Err(_) => {
            tracing::debug!(%peer, "handshake timeout");
            return;
        }
    };
    if frame.typ != FrameType::Hello {
        reject(&mut wr, "bad_request", "expected HELLO").await;
        return;
    }
    let hello: HelloPayload = match frame.json_payload() {
        Ok(h) => h,
        Err(e) => {
            reject(&mut wr, "bad_request", &format!("bad HELLO payload: {e}")).await;
            return;
        }
    };
    if hello.magic != HelloPayload::MAGIC || hello.version != HelloPayload::VERSION {
        reject(&mut wr, "bad_request", "unsupported magic or version").await;
        return;
    }
    let role = hello.role.as_str();
    if role != "control" && role != "work" {
        reject(&mut wr, "bad_request", "role must be control or work").await;
        return;
    }
    let active = state.active();
    match active.tokens.get(&hello.client_id).cloned() {
        None => {
            tracing::warn!(client = %hello.client_id, %peer, "unknown client id");
            reject(&mut wr, "auth_failed", "unknown client").await;
            return;
        }
        Some(tok) => {
            if tok != hello.token {
                tracing::warn!(client = %hello.client_id, %peer, "token mismatch");
                reject(&mut wr, "auth_failed", "invalid token").await;
                return;
            }
        }
    }

    let mux_mode = active.transport == "mux";
    let hello_ok = match Frame::json(
        FrameType::HelloOk,
        0,
        &HelloOkPayload {
            session: random_hex16(),
            heartbeat_sec: active.heartbeat_sec,
            transport: active.transport.clone(),
            pool_target: if mux_mode {
                MUX_SESSIONS
            } else {
                active.pool_target
            },
            stream_window: active.stream_window,
        },
    ) {
        Ok(f) => f,
        Err(_) => return,
    };

    if role == "control" {
        run_control(reader, wr, state, active, hello, hello_ok, peer).await;
        return;
    }

    // §10 ruling 9: more than `pool_max` work connections -> HELLO_ERR too_many.
    if state.registry.work_conns(&hello.client_id) >= active.pool_max {
        tracing::warn!(client = %hello.client_id, %peer, "too many work connections");
        reject(&mut wr, "too_many", "too many work connections").await;
        return;
    }

    if mux_mode {
        run_mux_work(reader, wr, state, active, hello, hello_ok).await;
    } else {
        run_pool_work(reader, wr, state, active, hello, hello_ok).await;
    }
}

async fn run_control<R, W>(
    mut reader: FrameReader<R>,
    mut wr: W,
    state: Arc<ServerState>,
    active: Arc<ActiveConfig>,
    hello: HelloPayload,
    hello_ok: Frame,
    peer: SocketAddr,
) where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let client_id = hello.client_id.clone();
    let (tx, mut rx) = mpsc::unbounded_channel::<Frame>();
    tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if write_frame(&mut wr, &frame).await.is_err() {
                break;
            }
        }
    });

    let _ = tx.send(hello_ok);
    let tunnels: Vec<ConfigTunnel> = active
        .tunnels
        .iter()
        .filter(|t| t.client_id == client_id && t.enabled)
        .map(|t| ConfigTunnel {
            name: t.name.clone(),
            mode: t.mode.clone(),
            local: t.local.clone(),
        })
        .collect();
    if let Ok(frame) = Frame::json(FrameType::Config, 0, &ConfigPayload { tunnels }) {
        let _ = tx.send(frame);
    }

    let handle = state
        .registry
        .register_control(&client_id, &peer.to_string(), &hello.client_version, tx.clone());
    tracing::info!(client = %client_id, %peer, "control connection established");

    let heartbeat = Duration::from_secs(active.heartbeat_sec.max(1));
    let dead_after_ms = (active.heartbeat_sec.max(1) * 3).max(45) * 1000;
    let mut ticker = tokio::time::interval(heartbeat);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_rx = now_ms();

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let _ = tx.send(Frame::ping(&rand_u64().to_be_bytes()));
                if now_ms().saturating_sub(last_rx) > dead_after_ms {
                    tracing::warn!(client = %client_id, "control connection heartbeat timeout");
                    break;
                }
            }
            r = reader.read_frame() => match r {
                Ok(frame) => {
                    last_rx = now_ms();
                    match frame.typ {
                        FrameType::Ping => { let _ = tx.send(Frame::pong(&frame.payload)); }
                        FrameType::Pong => {}
                        FrameType::Stats => {
                            if let Ok(p) = frame.json_payload::<StatsPayload>() {
                                apply_client_stats(&state, &p);
                            }
                        }
                        FrameType::GoAway => break,
                        FrameType::Open
                        | FrameType::Data
                        | FrameType::Window
                        | FrameType::Close
                        | FrameType::Attach
                        | FrameType::AttachOk
                        | FrameType::AttachErr
                        | FrameType::NeedWork => {
                            tracing::warn!(typ = frame.typ.name(), client = %client_id,
                                "wrong-mode frame on control connection");
                            let _ = tx.send(
                                Frame::goaway("wrong_mode_frame").unwrap_or_else(|_| Frame::empty(FrameType::GoAway)),
                            );
                            break;
                        }
                        _ => {}
                    }
                }
                Err(_) => break,
            }
        }
    }

    state.registry.unregister_control(&client_id, handle.id);
    tracing::info!(client = %client_id, "control connection closed");
}

fn apply_client_stats(state: &ServerState, payload: &StatsPayload) {
    for (name, st) in &payload.tunnels {
        if let Some(ts) = state.stats.get(name) {
            ts.dial_errors
                .store(st.dial_errors, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

// ---------------------------------------------------------------------------
// pool transport: idle work connection
// ---------------------------------------------------------------------------

enum WorkEvent {
    Cmd(Option<WorkCmd>),
    Frame(Result<Frame, crate::proto::ProtoError>),
    Tick,
}

/// Before handing a raw socket to the gateway, make sure no PONG is still in
/// flight (a PONG arriving after handover would be forwarded as payload).
async fn drain_pending_pong(
    reader: &mut FrameReader<ReadHalf<TcpStream>>,
    wr: &mut WriteHalf<TcpStream>,
    outstanding: &mut bool,
) {
    if !*outstanding {
        return;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    while *outstanding {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match timeout(remaining, reader.read_frame()).await {
            Ok(Ok(f)) if f.typ == FrameType::Pong => *outstanding = false,
            Ok(Ok(f)) if f.typ == FrameType::Ping => {
                let _ = write_frame(wr, &Frame::pong(&f.payload)).await;
            }
            Ok(Ok(_)) => {}
            _ => break,
        }
    }
    *outstanding = false;
}

async fn run_pool_work(
    mut reader: FrameReader<ReadHalf<TcpStream>>,
    mut wr: WriteHalf<TcpStream>,
    state: Arc<ServerState>,
    _active: Arc<ActiveConfig>,
    hello: HelloPayload,
    hello_ok: Frame,
) {
    let client_id = hello.client_id.clone();
    let bound = hello.tunnel.clone();
    if write_frame(&mut wr, &hello_ok).await.is_err() {
        return;
    }
    let (work_id, mut cmd_rx) = state.registry.register_work(&client_id, bound.clone());
    tracing::debug!(client = %client_id, work_id, bound = ?bound, "work connection in pool");

    let mut last_activity = now_ms();
    let mut last_ping = 0u64;
    let mut ping_outstanding = false;
    let mut ticker = tokio::time::interval(Duration::from_secs(5));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut handoff: Option<oneshot::Sender<RawWorkConn>> = None;

    loop {
        let ev = tokio::select! {
            cmd = cmd_rx.recv() => WorkEvent::Cmd(cmd),
            r = reader.read_frame() => WorkEvent::Frame(r),
            _ = ticker.tick() => WorkEvent::Tick,
        };
        match ev {
            WorkEvent::Tick => {
                let idle = now_ms().saturating_sub(last_activity);
                if idle > IDLE_MAX_MS {
                    tracing::debug!(client = %client_id, work_id, "idle work connection closed after 90s");
                    break;
                }
                if idle > IDLE_PING_MS && now_ms().saturating_sub(last_ping) > 10_000 {
                    last_ping = now_ms();
                    ping_outstanding = true;
                    if write_frame(&mut wr, &Frame::ping(&rand_u64().to_be_bytes()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
            WorkEvent::Frame(Ok(frame)) => {
                last_activity = now_ms();
                match frame.typ {
                    FrameType::Ping => {
                        let _ = write_frame(&mut wr, &Frame::pong(&frame.payload)).await;
                    }
                    FrameType::Pong => {
                        ping_outstanding = false;
                    }
                    FrameType::GoAway => break,
                    FrameType::Open
                    | FrameType::Data
                    | FrameType::Window
                    | FrameType::Close
                    | FrameType::AttachOk
                    | FrameType::AttachErr
                    | FrameType::NeedWork => {
                        tracing::warn!(typ = frame.typ.name(), client = %client_id,
                            "wrong-mode frame on pool work connection");
                        let _ = write_frame(
                            &mut wr,
                            &Frame::goaway("wrong_mode_frame")
                                .unwrap_or_else(|_| Frame::empty(FrameType::GoAway)),
                        )
                        .await;
                        break;
                    }
                    _ => {}
                }
            }
            WorkEvent::Frame(Err(_)) => break,
            WorkEvent::Cmd(None) | WorkEvent::Cmd(Some(WorkCmd::Close)) => break,
            WorkEvent::Cmd(Some(WorkCmd::Ping)) => {
                if write_frame(&mut wr, &Frame::ping(&rand_u64().to_be_bytes()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            // Bound direct mode: the client already dialed the local target, so
            // the socket can be handed over with zero frames (§1.2.A).
            WorkEvent::Cmd(Some(WorkCmd::Take { reply })) => {
                drain_pending_pong(&mut reader, &mut wr, &mut ping_outstanding).await;
                tracing::debug!(client = %client_id, work_id, "direct handover");
                handoff = Some(reply);
                break;
            }
            // Multi-tunnel: write ATTACH and hand over at once (optimistic).
            WorkEvent::Cmd(Some(WorkCmd::Attach {
                tunnel,
                mode,
                reply,
            })) => {
                let frame = Frame::json(
                    FrameType::Attach,
                    0,
                    &AttachPayload {
                        tunnel: tunnel.clone(),
                        mode,
                    },
                );
                let frame = match frame {
                    Ok(f) => f,
                    Err(_) => break,
                };
                if write_frame(&mut wr, &frame).await.is_err() {
                    break;
                }
                drain_pending_pong(&mut reader, &mut wr, &mut ping_outstanding).await;
                tracing::debug!(client = %client_id, work_id, tunnel = %tunnel, "optimistic attach");
                handoff = Some(reply);
                break;
            }
        }
    }

    if let Some(reply) = handoff {
        // Raw byte mode from here on: hand the socket halves to the gateway.
        let (rd, leftover) = reader.into_parts();
        let _ = reply.send(RawWorkConn { rd, wr, leftover });
        return;
    }

    state.registry.work_closed(&client_id, work_id);
    state.maybe_replenish(&client_id, false);
}

// ---------------------------------------------------------------------------
// mux transport (optional)
// ---------------------------------------------------------------------------

async fn run_mux_work<R, W>(
    reader: FrameReader<R>,
    mut wr: W,
    state: Arc<ServerState>,
    active: Arc<ActiveConfig>,
    hello: HelloPayload,
    hello_ok: Frame,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    if write_frame(&mut wr, &hello_ok).await.is_err() {
        return;
    }
    let (rd, leftover) = reader.into_parts();
    let io = PrefixedIo::new(leftover, rd, wr);
    let (ctl, _incoming) = mux::spawn(io, MuxConfig::server(active.stream_window));
    let work_id = state.registry.add_mux_conn(&hello.client_id, ctl.clone());
    tracing::debug!(client = %hello.client_id, work_id, "mux work connection established");
    ctl.wait_closed().await;
    state.registry.remove_mux_conn(&hello.client_id, work_id);
    tracing::debug!(client = %hello.client_id, work_id, "mux work connection closed");
}
