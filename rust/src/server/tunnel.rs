//! Tunnel protocol: HELLO handshake, control connections and work connections
//! (raw 1:1 relay over the shared [`crate::server::pool::Pool`]). Connections
//! arrive from a tunnel-role entry listener: plaintext ones classified by their
//! first byte `0x01`, TLS ones via ALPN `pierce/1`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::BytesMut;
use tokio::io::{ReadHalf, WriteHalf};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use crate::auth;
use crate::io::Stream;
use crate::proto::{
    write_frame, AttachPayload, AuthPayload, ChallengePayload, Frame, FrameReader, FrameType,
    HelloErrPayload, HelloOkPayload, HelloPayload, StatsPayload,
};
use crate::server::pool::{RawWorkConn, WorkCmd};
use crate::server::{ActiveConfig, ServerState};
use crate::util::{now_ms, rand_u64, random_hex16};

/// Handshake must complete within this long (§10 ruling 5).
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// The client must answer `CHALLENGE` within this long (auth v2).
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);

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

/// Entry point for both tunnel forms: a plaintext connection on a tunnel entry
/// address and a TLS connection that negotiated ALPN `pierce/1`.
pub async fn serve_tunnel(io: Box<dyn Stream>, peer: SocketAddr, state: Arc<ServerState>) {
    let (rd, mut wr) = tokio::io::split(io);
    let mut reader: FrameReader<ReadHalf<Box<dyn Stream>>> = FrameReader::new(rd);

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
    if hello.magic != HelloPayload::MAGIC {
        reject(&mut wr, "bad_request", "unsupported magic").await;
        return;
    }
    let role = hello.role.as_str();
    if role != "control" && role != "work" {
        reject(&mut wr, "bad_request", "role must be control or work").await;
        return;
    }
    let active = state.active();
    match hello.version {
        HelloPayload::VERSION_HMAC => {
            if hello.auth != auth::AUTH_HMAC_SHA256 {
                reject(&mut wr, "bad_request", "unsupported auth method").await;
                return;
            }
            let Some(token) = active.tokens.get(&hello.client_id).cloned() else {
                tracing::warn!(client = %hello.client_id, %peer, "unknown client id");
                reject(&mut wr, "auth_failed", "unknown client").await;
                return;
            };
            let nonce = auth::new_nonce();
            let challenge = match Frame::json(
                FrameType::Challenge,
                0,
                &ChallengePayload {
                    nonce: nonce.clone(),
                },
            ) {
                Ok(f) => f,
                Err(_) => return,
            };
            if write_frame(&mut wr, &challenge).await.is_err() {
                return;
            }
            let auth_frame = match timeout(AUTH_TIMEOUT, reader.read_frame()).await {
                Ok(Ok(f)) => f,
                Ok(Err(e)) => {
                    tracing::debug!(error = %e, %peer, "AUTH read failed");
                    return;
                }
                Err(_) => {
                    tracing::debug!(%peer, "AUTH timeout");
                    reject(&mut wr, "auth_failed", "authentication timeout").await;
                    return;
                }
            };
            if auth_frame.typ != FrameType::Auth {
                reject(&mut wr, "auth_failed", "expected AUTH").await;
                return;
            }
            let auth_payload: AuthPayload = match auth_frame.json_payload() {
                Ok(p) => p,
                Err(e) => {
                    reject(&mut wr, "auth_failed", &format!("bad AUTH payload: {e}")).await;
                    return;
                }
            };
            let message = auth::hmac_message(&hello.client_id, role, &nonce);
            if !auth::verify_hmac_hex(&token, &message, &auth_payload.mac) {
                tracing::warn!(client = %hello.client_id, %peer, "HMAC authentication failed");
                reject(&mut wr, "auth_failed", "invalid mac").await;
                return;
            }
        }
        HelloPayload::VERSION_TOKEN => {
            let Some(tok) = active.tokens.get(&hello.client_id).cloned() else {
                tracing::warn!(client = %hello.client_id, %peer, "unknown client id");
                reject(&mut wr, "auth_failed", "unknown client").await;
                return;
            };
            if !auth::verify_plain_token(active.allow_plain_token, &tok, &hello.token) {
                if active.allow_plain_token {
                    tracing::warn!(client = %hello.client_id, %peer, "token mismatch");
                    reject(&mut wr, "auth_failed", "invalid token").await;
                } else {
                    tracing::warn!(
                        client = %hello.client_id,
                        %peer,
                        "plaintext token HELLO rejected (allow_plain_token=false)"
                    );
                    reject(
                        &mut wr,
                        "auth_failed",
                        "plaintext token authentication is disabled",
                    )
                    .await;
                }
                return;
            }
            static WARN_PLAIN_TOKEN: std::sync::Once = std::sync::Once::new();
            WARN_PLAIN_TOKEN.call_once(|| {
                tracing::warn!(
                    client = %hello.client_id,
                    "legacy plaintext-token HELLO accepted; upgrade the client to auth v2"
                );
            });
        }
        other => {
            reject(
                &mut wr,
                "bad_request",
                &format!("unsupported version {other}"),
            )
            .await;
            return;
        }
    }

    let hello_ok = match Frame::json(
        FrameType::HelloOk,
        0,
        &HelloOkPayload {
            session: random_hex16(),
            heartbeat_sec: active.heartbeat_sec,
            pool_target: active.pool_target_for(&hello.client_id),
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
    if state.pool.work_conns(&hello.client_id) >= active.pool_max_for(&hello.client_id) {
        tracing::warn!(client = %hello.client_id, %peer, "too many work connections");
        reject(&mut wr, "too_many", "too many work connections").await;
        return;
    }

    run_pool_work(reader, wr, state, active, hello, hello_ok).await;
}

async fn run_control(
    mut reader: FrameReader<ReadHalf<Box<dyn Stream>>>,
    mut wr: WriteHalf<Box<dyn Stream>>,
    state: Arc<ServerState>,
    active: Arc<ActiveConfig>,
    hello: HelloPayload,
    hello_ok: Frame,
    peer: SocketAddr,
) {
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
    if let Ok(frame) = Frame::json(FrameType::Config, 0, &active.config_payload_for(&client_id)) {
        let _ = tx.send(frame);
    }

    let handle = state.pool.register_control(
        &client_id,
        &peer.to_string(),
        &hello.client_version,
        tx.clone(),
    );
    tracing::info!(client = %client_id, %peer, "control connection established");

    let heartbeat = Duration::from_secs(active.heartbeat_sec.max(1));
    let dead_after_ms = crate::tuning::heartbeat_dead_after_ms(active.heartbeat_sec);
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
                                apply_client_stats(&state, &client_id, &p);
                            }
                        }
                        FrameType::GoAway => break,
                        FrameType::Challenge
                        | FrameType::Auth
                        | FrameType::Open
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

    state.pool.unregister_control(&client_id, handle.id);
    tracing::info!(client = %client_id, "control connection closed");
}

fn apply_client_stats(state: &ServerState, client_id: &str, payload: &StatsPayload) {
    for (name, st) in &payload.tunnels {
        if let Some(ts) = state.stats.get(name) {
            ts.dial_errors
                .store(st.dial_errors, std::sync::atomic::Ordering::Relaxed);
        }
    }
    state.note_client_meta(client_id, &payload.deploy, &payload.target);
    if let Some(report) = &payload.update {
        state.note_client_update(client_id, report);
    }
}

// ---------------------------------------------------------------------------
// idle work connection (pool)
// ---------------------------------------------------------------------------

enum WorkEvent {
    Cmd(Option<WorkCmd>),
    Frame(Result<Frame, crate::proto::ProtoError>),
}

/// Cap on the raw bytes a bound-direct socket may buffer before handover.
/// Past this we stop reading (the relay continues after `Take`) so a peer that
/// floods before the first browser connection cannot grow memory without bound.
const BOUND_LEFTOVER_MAX: usize = 64 * 1024;

async fn run_pool_work(
    reader: FrameReader<ReadHalf<Box<dyn Stream>>>,
    mut wr: WriteHalf<Box<dyn Stream>>,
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
    let (work_id, cmd_rx) = state.pool.register_work(&client_id, bound.clone());
    match &bound {
        Some(tunnel) => tracing::debug!(
            client = %client_id, work_id, tunnel = %tunnel,
            "bound-direct work connection in pool"
        ),
        None => tracing::debug!(client = %client_id, work_id, "work connection in pool"),
    }

    match bound {
        // Bound direct: HELLO_OK is the last frame. The socket is raw bytes
        // from here on, so the pool monitors EOF/errors with a plain read and
        // hands the bytes + socket to the gateway on Take.
        Some(_) => run_bound_work(reader, wr, state, client_id, work_id, cmd_rx).await,
        // Multi-tunnel: still frame-coded until ATTACH is written.
        None => run_attach_work(reader, wr, state, client_id, work_id, cmd_rx).await,
    }
}

/// Bound-direct pool entry: no frames, no idle heartbeat. Read raw bytes into a
/// bounded leftover buffer only to notice EOF/errors; hand everything over on
/// `Take`. TCP keepalive on the socket keeps the path alive while it waits.
async fn run_bound_work(
    reader: FrameReader<ReadHalf<Box<dyn Stream>>>,
    wr: WriteHalf<Box<dyn Stream>>,
    state: Arc<ServerState>,
    client_id: String,
    work_id: u64,
    mut cmd_rx: mpsc::UnboundedReceiver<WorkCmd>,
) {
    use tokio::io::AsyncReadExt;
    // Keep any bytes the HELLO FrameReader already buffered: they are payload.
    let (mut rd, hello_leftover) = reader.into_parts();
    let mut leftover = BytesMut::from(&hello_leftover[..]);
    let mut keep_reading = leftover.len() < BOUND_LEFTOVER_MAX;
    let mut buf = vec![0u8; 16 * 1024];
    let mut handoff: Option<oneshot::Sender<RawWorkConn>> = None;

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => match cmd {
                Some(WorkCmd::Take { reply }) => {
                    tracing::debug!(client = %client_id, work_id, "direct handover");
                    handoff = Some(reply);
                    break;
                }
                Some(WorkCmd::Attach { .. }) => {
                    tracing::warn!(client = %client_id, work_id,
                        "ATTACH on a bound-direct socket, closing");
                    break;
                }
                Some(WorkCmd::Close) | None => break,
            },
            r = async {
                if keep_reading {
                    rd.read(&mut buf).await
                } else {
                    std::future::pending().await
                }
            } => match r {
                Ok(0) => {
                    tracing::debug!(client = %client_id, work_id,
                        "bound work socket closed while idle in the pool");
                    break;
                }
                Ok(n) => {
                    leftover.extend_from_slice(&buf[..n]);
                    if leftover.len() >= BOUND_LEFTOVER_MAX {
                        keep_reading = false;
                    }
                }
                Err(e) => {
                    tracing::debug!(client = %client_id, work_id, error = %e,
                        "bound work socket read failed");
                    break;
                }
            },
        }
    }

    if let Some(reply) = handoff {
        let io = rd.unsplit(wr);
        tracing::debug!(client = %client_id, work_id, leftover = leftover.len(),
            "bound-direct handover");
        let _ = reply.send(RawWorkConn {
            io,
            leftover: leftover.freeze(),
        });
        return;
    }
    state.pool.work_closed(&client_id, work_id);
    state.maybe_replenish(&client_id, false);
}

/// Multi-tunnel pool entry: frame-coded until ATTACH. No PING/PONG and no idle
/// timeout — transport keepalive is the only liveness mechanism.
async fn run_attach_work(
    mut reader: FrameReader<ReadHalf<Box<dyn Stream>>>,
    mut wr: WriteHalf<Box<dyn Stream>>,
    state: Arc<ServerState>,
    client_id: String,
    work_id: u64,
    mut cmd_rx: mpsc::UnboundedReceiver<WorkCmd>,
) {
    let mut handoff: Option<oneshot::Sender<RawWorkConn>> = None;
    loop {
        let ev = tokio::select! {
            cmd = cmd_rx.recv() => WorkEvent::Cmd(cmd),
            r = reader.read_frame() => WorkEvent::Frame(r),
        };
        match ev {
            WorkEvent::Cmd(None) | WorkEvent::Cmd(Some(WorkCmd::Close)) => break,
            // Defensive: an unbound connection is normally only handed over
            // after ATTACH.
            WorkEvent::Cmd(Some(WorkCmd::Take { reply })) => {
                tracing::debug!(client = %client_id, work_id,
                    "direct handover on an unbound work connection");
                handoff = Some(reply);
                break;
            }
            WorkEvent::Cmd(Some(WorkCmd::Attach {
                tunnel,
                mode,
                proto,
                upstream,
                reply,
            })) => {
                let frame = Frame::json(
                    FrameType::Attach,
                    0,
                    &AttachPayload {
                        tunnel: tunnel.clone(),
                        mode,
                        proto: proto.clone(),
                        upstream: upstream.clone().unwrap_or_default(),
                    },
                );
                let frame = match frame {
                    Ok(f) => f,
                    Err(_) => break,
                };
                if write_frame(&mut wr, &frame).await.is_err() {
                    break;
                }
                tracing::debug!(client = %client_id, work_id, tunnel = %tunnel,
                    "optimistic attach");
                handoff = Some(reply);
                break;
            }
            WorkEvent::Frame(Ok(frame)) => match frame.typ {
                FrameType::GoAway => break,
                FrameType::Challenge
                | FrameType::Auth
                | FrameType::Open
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
                // PING/PONG are control-connection only now: ignore them here
                // rather than paying an application-level heartbeat.
                _ => {}
            },
            WorkEvent::Frame(Err(_)) => break,
        }
    }

    if let Some(reply) = handoff {
        let (rd, leftover) = reader.into_parts();
        let io = rd.unsplit(wr);
        let _ = reply.send(RawWorkConn { io, leftover });
        return;
    }
    state.pool.work_closed(&client_id, work_id);
    state.maybe_replenish(&client_id, false);
}
