//! Work-connection pool supervisor and dial/relay loops.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::mpsc;

use crate::io::{PrefixedStream, Stream};
use crate::proto::{write_frame, AttachPayload, Frame, FrameReader, FrameType};
use crate::relay::relay;
use crate::util::now_ms;

use super::control_loop::open_authed;
use super::state::State;

/// Local dial timeout after `ATTACH` (§1.2.B).
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);
/// Cap on per-peer connected UDP sockets inside one UDP session. Past this a
/// new public peer is dropped (and counted) instead of exhausting fds.
const UDP_MAX_PEERS: usize = 4096;

pub(super) async fn pool_supervisor(state: Arc<State>) {
    state.wait_ready().await;
    // Wait for the first CONFIG frame (sent right after HELLO_OK): the tunnel
    // table decides whether this client is in bound direct mode, and spawning
    // work connections with the wrong binding would waste a whole generation.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1000);
    while !state.config_seen.load(Ordering::Acquire) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    pool_worker_supervisor(state).await;
}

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
                next_work_backoff(backoff_ms)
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
        // Bound-direct connections have no frame signal for `Take`, so the
        // client cannot tell a still-ready socket from one the server already
        // borrowed. `NEED_WORK{count}` is the server's explicit answer: add
        // that many on top of the local target, capped by `pool_max`.
        let asked = state.need_work.swap(0, Ordering::Relaxed) as usize;
        let shortfall = (target as usize).saturating_sub(slots.len());
        // Server NEED_WORK is the extra demand beyond the local target for
        // multi-tunnel clients (and the full demand for bound-direct, whose
        // local shortfall is normally zero). Add it to the local shortfall,
        // then cap by pool_max - attached - existing slots.
        let want = shortfall.saturating_add(asked);
        let urgent = asked > 0;
        if want > 0 && (urgent || now_ms() >= retry_at) {
            let room = (max as usize)
                .saturating_sub(attached as usize)
                .saturating_sub(slots.len());
            for _ in 0..want.min(room) {
                let slot = WorkerSlot::new();
                slots.push(slot.clone());
                let st = state.clone();
                tokio::spawn(async move { work_conn_loop(st, slot).await });
            }
        }
        let idle = slots
            .iter()
            .filter(|s| s.idle.load(Ordering::Acquire))
            .count() as u32;
        if idle >= target && attached == 0 {
            backoff_ms = 0;
        }

        tokio::select! {
            _ = state.shutdown.cancelled() => return,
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
    // The slot is free again: refill without waiting for the fallback tick.
    state.work_notify.notify_one();
}

async fn work_conn_once(state: Arc<State>, slot: WorkerSlot) -> Result<()> {
    let (mut reader, wr, _ok) = open_authed(&state, "work").await?;
    let bound = state.direct_tunnel();
    let gen_token = state.generation_token();

    if let Some(tunnel) = bound {
        return direct_relay(state, slot, tunnel, reader, wr, gen_token).await;
    }

    slot.ever_idle.store(true, Ordering::Release);
    slot.idle.store(true, Ordering::Release);

    // Idle in the pool: wait for ATTACH (or GOAWAY). No application-level
    // keepalive here: the socket's TCP keepalive keeps the path alive.
    loop {
        let frame = tokio::select! {
            _ = gen_token.cancelled() => return Ok(()),
            r = reader.read_frame() => match r {
                Ok(f) => f,
                Err(_) => return Ok(()),
            },
        };
        match frame.typ {
            FrameType::GoAway => return Ok(()),
            FrameType::Attach => {
                let p: AttachPayload = match frame.json_payload() {
                    Ok(p) => p,
                    Err(_) => return Ok(()),
                };
                slot.idle.store(false, Ordering::Release);
                state.attached.fetch_add(1, Ordering::Relaxed);
                slot.attached.store(true, Ordering::Release);
                // One connection left the idle pool: let the supervisor refill
                // right away instead of waiting for its fallback tick.
                state.work_notify.notify_one();
                // UDP port tunnels are connectionless: keep the frame stream
                // and relay datagrams instead of dialing a TCP/unix stream.
                if p.proto == "udp" {
                    return udp_relay(state, p.tunnel, reader, wr, gen_token).await;
                }
                // Optimistic attach (§1.2.B): dial now; bytes that arrived
                // meanwhile stay in the socket buffer / our leftover prefix.
                let Some(local) = state.attach_local(&p.tunnel, &p.upstream) else {
                    tracing::debug!(tunnel = %p.tunnel, "ATTACH for unknown tunnel, closing");
                    return Ok(());
                };
                let stats = state.tunnel_stats(&p.tunnel);
                let conn = match dial_local(&local).await {
                    Some(c) => c,
                    None => {
                        stats.dial_errors.fetch_add(1, Ordering::Relaxed);
                        tracing::debug!(tunnel = %p.tunnel, local = %local, "dial local failed");
                        return Ok(());
                    }
                };
                tracing::debug!(tunnel = %p.tunnel, local = %local, mode = %p.mode, "attached");
                let (rd, leftover) = reader.into_parts();
                let tunnel_io = PrefixedStream::new(leftover, rd.unsplit(wr));
                let local_io = PrefixedStream::boxed(conn);
                let _ = relay(local_io, tunnel_io, gen_token, stats).await;
                return Ok(());
            }
            _ => {}
        }
    }
}

/// Next work dial backoff: 0 → 500 ms → 1 → 2 → 4 → 5 s (capped at 5 s).
pub(super) fn next_work_backoff(current_ms: u64) -> u64 {
    if current_ms == 0 {
        500
    } else {
        current_ms
            .saturating_mul(2)
            .min(crate::tuning::WORK_RECONNECT_MAX_MS)
    }
}

/// Whether `local` names a unix socket rather than a `host:port` target.
///
/// Explicit `unix:` always wins; a bare path that is absolute, starts with
/// `./`, or ends in `.sock` is treated as a socket too.
pub(super) fn is_unix_local(local: &str) -> bool {
    let t = local.trim();
    if t.starts_with("unix:") {
        return true;
    }
    !t.is_empty() && (t.starts_with('/') || t.starts_with("./") || t.ends_with(".sock"))
}

/// Path part of a `local` (strips the optional `unix:` prefix).
pub(super) fn unix_target(local: &str) -> &str {
    local.trim().strip_prefix("unix:").unwrap_or(local.trim())
}

/// Dial the tunnel's local target: a TCP stream, or a unix stream when
/// `local` is a socket path. Both are streaming, so the same relay applies.
async fn dial_local(local: &str) -> Option<Box<dyn Stream>> {
    if is_unix_local(local) {
        let path = unix_target(local);
        #[cfg(unix)]
        {
            let conn = tokio::time::timeout(DIAL_TIMEOUT, UnixStream::connect(path))
                .await
                .ok()?
                .ok()?;
            tracing::debug!(local = %local, path = %path, "dialed unix socket");
            return Some(Box::new(conn));
        }
        #[cfg(not(unix))]
        {
            tracing::warn!(local = %local, "unix socket targets are not supported here");
            return None;
        }
    }
    let conn = tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(local))
        .await
        .ok()?
        .ok()?;
    crate::util::tune_tcp(&conn);
    Some(Box::new(conn))
}

/// `proto=udp`: relay datagrams between the tunnel and the local UDP target.
///
/// The server sends `UDP_DATAGRAM(_BIN)` frames addressed by the public peer;
/// each peer owns one connected UDP socket to the local target plus a reader
/// task that pipes replies straight back over the tunnel. Receiving and
/// sending are fully decoupled (no stop-and-wait), replies go out as binary
/// `UDP_DATAGRAM_BIN` frames, and the socket map is capped at
/// [`UDP_MAX_PEERS`] peers (the server idles peer sessions out after 60 s).
async fn udp_relay(
    state: Arc<State>,
    tunnel: String,
    mut reader: FrameReader<tokio::io::ReadHalf<Box<dyn Stream>>>,
    wr: tokio::io::WriteHalf<Box<dyn Stream>>,
    gen_token: tokio_util::sync::CancellationToken,
) -> Result<()> {
    let Some(local) = state.tunnel_local(&tunnel) else {
        tracing::debug!(tunnel = %tunnel, "UDP ATTACH for unknown tunnel, closing");
        return Ok(());
    };
    let local = state.resolve_local(&local);
    let stats = state.tunnel_stats(&tunnel);
    if is_unix_local(&local) {
        stats.dial_errors.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(tunnel = %tunnel, local = %local, "UDP target must be host:port");
        return Ok(());
    }
    // One probe socket proves the local target is reachable before claiming
    // the session; per-peer sockets are created on demand below.
    let probe = UdpSocket::bind("0.0.0.0:0").await?;
    if let Err(e) = probe.connect(&local).await {
        stats.dial_errors.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(tunnel = %tunnel, local = %local, error = %e, "UDP connect local failed");
        return Ok(());
    }
    drop(probe);
    tracing::debug!(tunnel = %tunnel, local = %local, "UDP session attached");

    // The tunnel write half is shared by this loop (pongs) and every peer
    // reader task (datagram replies) through one outbound queue.
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Frame>();
    let writer = tokio::spawn(async move {
        let mut wr = wr;
        while let Some(frame) = out_rx.recv().await {
            if write_frame(&mut wr, &frame).await.is_err() {
                break;
            }
        }
    });

    struct CancelOnDrop(tokio_util::sync::CancellationToken);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.cancel();
        }
    }
    let session = CancelOnDrop(gen_token.child_token());

    let mut peers: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
    let dropped_peers = Arc::new(AtomicU64::new(0));
    let drop_warned = Arc::new(AtomicBool::new(false));
    loop {
        let frame = tokio::select! {
            _ = session.0.cancelled() => break,
            r = reader.read_frame() => match r {
                Ok(f) => f,
                Err(_) => break,
            },
        };
        match frame.typ {
            FrameType::UdpDatagram | FrameType::UdpDatagramBin => {
                let Ok((src, data)) = frame.udp_datagram() else {
                    continue;
                };
                let Ok(src_addr) = src.parse::<SocketAddr>() else {
                    tracing::debug!(tunnel = %tunnel, src = %src, "UDP datagram has an unparsable peer");
                    continue;
                };
                let sock = if let Some(sock) = peers.get(&src_addr) {
                    sock.clone()
                } else if peers.len() >= UDP_MAX_PEERS {
                    let n = dropped_peers.fetch_add(1, Ordering::Relaxed) + 1;
                    if !drop_warned.swap(true, Ordering::Relaxed) {
                        tracing::warn!(
                            tunnel = %tunnel,
                            cap = UDP_MAX_PEERS,
                            dropped = n,
                            "UDP peer socket cap reached; dropping new peers"
                        );
                    } else {
                        tracing::debug!(tunnel = %tunnel, dropped = n, "UDP peer dropped at cap");
                    }
                    continue;
                } else {
                    let sock = match UdpSocket::bind("0.0.0.0:0").await {
                        Ok(s) => Arc::new(s),
                        Err(e) => {
                            tracing::debug!(tunnel = %tunnel, error = %e, "UDP bind failed");
                            continue;
                        }
                    };
                    if let Err(e) = sock.connect(&local).await {
                        stats.dial_errors.fetch_add(1, Ordering::Relaxed);
                        tracing::debug!(tunnel = %tunnel, local = %local, error = %e, "UDP connect local failed");
                        continue;
                    }
                    let reader_sock = sock.clone();
                    let reader_out = out_tx.clone();
                    let reader_stats = stats.clone();
                    let reader_src = src_addr.to_string();
                    let reader_token = session.0.clone();
                    tokio::spawn(async move {
                        let mut rbuf = vec![0u8; 65_535];
                        loop {
                            tokio::select! {
                                _ = reader_token.cancelled() => break,
                                r = reader_sock.recv(&mut rbuf) => match r {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        reader_stats
                                            .tx_bytes
                                            .fetch_add(n as u64, Ordering::Relaxed);
                                        let frame = match Frame::udp_bin(&reader_src, &rbuf[..n]) {
                                            Ok(f) => f,
                                            Err(_) => break,
                                        };
                                        if reader_out.send(frame).is_err() {
                                            break;
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }
                        }
                    });
                    peers.insert(src_addr, sock.clone());
                    sock.clone()
                };
                if let Err(e) = sock.send(&data).await {
                    tracing::debug!(tunnel = %tunnel, error = %e, "UDP send to local failed");
                    continue;
                }
                stats
                    .rx_bytes
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
            }
            FrameType::Ping => {
                let _ = out_tx.send(Frame::pong(&frame.payload));
            }
            FrameType::Pong => {}
            FrameType::GoAway => break,
            other => tracing::debug!(tunnel = %tunnel, typ = other.name(),
                "ignoring frame on UDP session"),
        }
    }
    drop(peers);
    drop(out_tx);
    let _ = writer.await;
    Ok(())
}

/// Bound direct mode: the local target is dialed before the server ever asks
/// for the connection, so the ready pool holds already-connected sockets.
async fn direct_relay(
    state: Arc<State>,
    slot: WorkerSlot,
    tunnel: String,
    reader: FrameReader<tokio::io::ReadHalf<Box<dyn Stream>>>,
    wr: tokio::io::WriteHalf<Box<dyn Stream>>,
    gen_token: tokio_util::sync::CancellationToken,
) -> Result<()> {
    let local = state
        .tunnel_local(&tunnel)
        .ok_or_else(|| anyhow!("unknown tunnel {tunnel}"))?;
    let local = state.resolve_local(&local);
    let stats = state.tunnel_stats(&tunnel);
    let Some(conn) = dial_local(&local).await else {
        stats.dial_errors.fetch_add(1, Ordering::Relaxed);
        bail!("dial {local} failed");
    };
    // Bound direct: `HELLO_OK` is the last frame. From here on both directions
    // are raw bytes and the relay owns both sockets. A local banner is just
    // payload; a local close ends the relay and the server sees EOF.
    slot.ever_idle.store(true, Ordering::Release);
    slot.idle.store(true, Ordering::Release);
    let (rd, leftover) = reader.into_parts();
    let tunnel_io = PrefixedStream::new(leftover, rd.unsplit(wr));
    let local_io = PrefixedStream::boxed(conn);
    let _ = relay(local_io, tunnel_io, gen_token, stats).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::temp_dir;

    #[test]
    fn detects_unix_local_targets() {
        assert!(is_unix_local("unix:/run/app.sock"));
        assert!(is_unix_local("unix:relative/app.sock"));
        assert!(is_unix_local("/run/app.sock"));
        assert!(is_unix_local("./app.sock"));
        assert!(is_unix_local("app.sock"));
        assert!(!is_unix_local("127.0.0.1:8080"));
        assert!(!is_unix_local("localhost:80"));
        assert!(!is_unix_local("example.com:443"));
        assert_eq!(unix_target("unix:/run/app.sock"), "/run/app.sock");
        assert_eq!(unix_target("/run/app.sock"), "/run/app.sock");
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn dial_local_connects_a_unix_socket() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = temp_dir("unixdial");
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("echo.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 16];
            let n = conn.read(&mut buf).await.unwrap();
            conn.write_all(&buf[..n]).await.unwrap();
        });
        let mut io = dial_local(&format!("unix:{}", sock.display()))
            .await
            .expect("unix dial must succeed");
        io.write_all(b"ping").await.unwrap();
        let mut got = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(2), io.read_exact(&mut got))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&got, b"ping");
        let _ = server.await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
