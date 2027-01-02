//! `kind=port`: exclusive public port with 1:1 raw byte forwarding (TCP) or
//! datagram relay with source-address preservation (UDP).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::io::PrefixedStream;
use crate::proto::{write_frame, Frame, FrameReader, FrameType};
use crate::server::ServerState;

pub struct PortListener {
    pub addr: String,
    /// `"tcp"` or `"udp"`; a proto change on the same address restarts it.
    pub proto: String,
    pub cancel: CancellationToken,
    pub handle: JoinHandle<()>,
}

/// A freshly bound `kind=port` listener (TCP stream or UDP datagram socket).
pub enum PortBind {
    Tcp(TcpListener),
    Udp(UdpSocket),
}

impl PortBind {
    pub fn proto(&self) -> &'static str {
        match self {
            PortBind::Tcp(_) => "tcp",
            PortBind::Udp(_) => "udp",
        }
    }
}

/// Parse `"10000-20000"` into `(lo, hi)`. Empty/None means unrestricted.
pub fn parse_port_range(range: &Option<String>) -> Result<Option<(u16, u16)>, String> {
    let Some(s) = range else {
        return Ok(None);
    };
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let (a, b) = s
        .split_once('-')
        .ok_or_else(|| format!("invalid port_range {s:?}"))?;
    let lo: u16 = a
        .trim()
        .parse()
        .map_err(|_| format!("invalid port_range {s:?}"))?;
    let hi: u16 = b
        .trim()
        .parse()
        .map_err(|_| format!("invalid port_range {s:?}"))?;
    if lo == 0 || lo > hi {
        return Err(format!("invalid port_range {s:?}"));
    }
    Ok(Some((lo, hi)))
}

pub fn bind_port_listener(addr: &str) -> std::io::Result<TcpListener> {
    crate::util::bind_listener_socket(addr, 4096, false)
}

/// Bind a `kind=port` listener: TCP stream by default, UDP datagram socket
/// when `proto=udp`.
pub fn bind_port(addr: &str, udp: bool) -> std::io::Result<PortBind> {
    if udp {
        let std_sock = std::net::UdpSocket::bind(addr)?;
        std_sock.set_nonblocking(true)?;
        let sock = UdpSocket::from_std(std_sock)?;
        tracing::debug!(addr = %addr, "UDP port listener bound");
        Ok(PortBind::Udp(sock))
    } else {
        Ok(PortBind::Tcp(bind_port_listener(addr)?))
    }
}

/// Spawn the accept/recv loop for one `kind=port` listener.
pub fn spawn_port_listener(
    addr: String,
    bind: PortBind,
    state: Arc<ServerState>,
    tunnel: String,
    client_id: String,
    cancel: CancellationToken,
) -> PortListener {
    let proto = bind.proto().to_string();
    let handle = match bind {
        PortBind::Tcp(listener) => {
            let c = cancel.clone();
            tokio::spawn(async move { run_tcp(listener, state, tunnel, client_id, c).await })
        }
        PortBind::Udp(socket) => {
            let c = cancel.clone();
            tokio::spawn(async move { run_udp(socket, state, tunnel, client_id, c).await })
        }
    };
    PortListener {
        addr,
        proto,
        cancel,
        handle,
    }
}

async fn run_tcp(
    listener: TcpListener,
    state: Arc<ServerState>,
    tunnel: String,
    client_id: String,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            res = listener.accept() => match res {
                Ok((stream, _peer)) => {
                    let st = state.clone();
                    let t = tunnel.clone();
                    let c = client_id.clone();
                    tokio::spawn(async move {
                        handle_conn(stream, st, c, t).await;
                    });
                }
                Err(e) => {
                    tracing::warn!(error = %e, tunnel = %tunnel, "port listener accept failed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }
    tracing::debug!(tunnel = %tunnel, "port listener stopped");
}

async fn handle_conn(
    stream: TcpStream,
    state: Arc<ServerState>,
    client_id: String,
    tunnel: String,
) {
    crate::util::tune_tcp(&stream);
    // Exclusive port: no sniffing, no routing — borrow and relay. A failed
    // attach has nowhere to write an error, so the connection just closes.
    let public = PrefixedStream::boxed(Box::new(stream));
    crate::server::gateway::serve_raw(&state, &client_id, &tunnel, "port", public, None, None)
        .await;
}

// ---------------------------------------------------------------------------
// UDP: one work connection per public peer, datagrams framed as UDP_DATAGRAM
// ---------------------------------------------------------------------------

/// A peer session stays open this long after its last datagram.
const UDP_SESSION_IDLE: Duration = Duration::from_secs(60);
/// Queued datagrams per peer before new ones are dropped.
const UDP_SESSION_QUEUE: usize = 64;

/// Write one server → client datagram frame.
async fn send_udp_in<W: tokio::io::AsyncWrite + Unpin>(
    wr: &mut W,
    peer: SocketAddr,
    data: &[u8],
) -> Result<(), crate::proto::ProtoError> {
    // Binary frame only: no base64/JSON envelope on the wire any more.
    let frame = Frame::udp_bin(&peer.to_string(), data)?;
    write_frame(wr, &frame).await
}

type UdpSessions = Arc<Mutex<HashMap<SocketAddr, (u64, mpsc::Sender<Vec<u8>>)>>>;

async fn run_udp(
    socket: UdpSocket,
    state: Arc<ServerState>,
    tunnel: String,
    client_id: String,
    cancel: CancellationToken,
) {
    let socket = Arc::new(socket);
    let sessions: UdpSessions = Arc::new(Mutex::new(HashMap::new()));
    let mut next_session: u64 = 0;
    let mut buf = vec![0u8; 65_535];
    loop {
        let (n, peer) = tokio::select! {
            _ = cancel.cancelled() => break,
            res = socket.recv_from(&mut buf) => match res {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(error = %e, tunnel = %tunnel, "UDP port recv failed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
        };
        let data = buf[..n].to_vec();
        let (is_new, tx) = {
            let mut map = sessions.lock().unwrap_or_else(|e| e.into_inner());
            match map.get(&peer) {
                Some((_id, tx)) if !tx.is_closed() => (false, tx.clone()),
                _ => {
                    next_session += 1;
                    let id = next_session;
                    let (tx, rx) = mpsc::channel::<Vec<u8>>(UDP_SESSION_QUEUE);
                    map.insert(peer, (id, tx.clone()));
                    let st = state.clone();
                    let tn = tunnel.clone();
                    let cid = client_id.clone();
                    let sock = socket.clone();
                    let all = sessions.clone();
                    let c = cancel.clone();
                    let first = data.clone();
                    tokio::spawn(async move {
                        run_udp_session(st, cid, tn, sock, peer, id, rx, first, all, c).await;
                    });
                    (true, tx)
                }
            }
        };
        if !is_new && tx.try_send(data).is_err() {
            tracing::debug!(tunnel = %tunnel, peer = %peer,
                "UDP session queue full, dropping datagram");
        }
    }
    tracing::debug!(tunnel = %tunnel, "UDP port listener stopped");
}

#[allow(clippy::too_many_arguments)]
async fn run_udp_session(
    state: Arc<ServerState>,
    client_id: String,
    tunnel: String,
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    session_id: u64,
    rx: mpsc::Receiver<Vec<u8>>,
    first: Vec<u8>,
    sessions: UdpSessions,
    cancel: CancellationToken,
) {
    udp_session_inner(state, &client_id, &tunnel, &socket, peer, rx, first, cancel).await;
    // Remove this peer's session if it is still the current one.
    let mut map = sessions.lock().unwrap_or_else(|e| e.into_inner());
    if map.get(&peer).map(|(id, _)| *id) == Some(session_id) {
        map.remove(&peer);
    }
    tracing::debug!(tunnel = %tunnel, peer = %peer, "UDP session closed");
}

#[allow(clippy::too_many_arguments)]
async fn udp_session_inner(
    state: Arc<ServerState>,
    client_id: &str,
    tunnel: &str,
    socket: &UdpSocket,
    peer: SocketAddr,
    mut rx: mpsc::Receiver<Vec<u8>>,
    first: Vec<u8>,
    cancel: CancellationToken,
) {
    let borrowed = match state.acquire(client_id, tunnel, "port", "udp", None).await {
        Ok(b) => b,
        Err(e) => {
            tracing::debug!(tunnel = %tunnel, peer = %peer, error = %e,
                "UDP session has no work connection");
            return;
        }
    };
    let stats = state.stats.get_or_create(tunnel);
    let _guard = stats.stream_guard();
    let crate::server::pool::Borrowed {
        io,
        lease,
        cancel: sess_cancel,
    } = borrowed;
    let (rd, mut wr) = tokio::io::split(io);
    let mut reader = FrameReader::new(rd);

    if send_udp_in(&mut wr, peer, &first).await.is_err() {
        drop(lease);
        return;
    }
    stats
        .rx_bytes
        .fetch_add(first.len() as u64, std::sync::atomic::Ordering::Relaxed);

    let idle = tokio::time::sleep(UDP_SESSION_IDLE);
    tokio::pin!(idle);
    let reset = || tokio::time::Instant::now() + UDP_SESSION_IDLE;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = sess_cancel.cancelled() => break,
            _ = &mut idle => {
                tracing::debug!(tunnel = %tunnel, peer = %peer, "UDP session idle timeout");
                break;
            }
            maybe = rx.recv() => match maybe {
                Some(data) => {
                    if send_udp_in(&mut wr, peer, &data).await.is_err() {
                        break;
                    }
                    stats.rx_bytes.fetch_add(data.len() as u64,
                        std::sync::atomic::Ordering::Relaxed);
                    idle.as_mut().reset(reset());
                }
                None => break,
            },
            r = reader.read_frame() => match r {
                Ok(frame)
                    if frame.typ == FrameType::UdpDatagram
                        || frame.typ == FrameType::UdpDatagramBin =>
                {
                    // Read both flavours (old clients still send JSON); the
                    // reply itself is a plain `send_to` back to the peer.
                    let Ok((dst, data)) = frame.udp_datagram() else { continue };
                    match dst.parse::<SocketAddr>() {
                        Ok(dst) => {
                            if let Err(e) = socket.send_to(&data, dst).await {
                                tracing::debug!(tunnel = %tunnel, dst = %dst, error = %e,
                                    "UDP reply to public peer failed");
                            } else {
                                stats.tx_bytes.fetch_add(data.len() as u64,
                                    std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                        Err(_) => tracing::debug!(tunnel = %tunnel, dst = %dst,
                            "UDP reply has an unparsable destination"),
                    }
                    idle.as_mut().reset(reset());
                }
                Ok(frame) if frame.typ == FrameType::Ping => {
                    let _ = write_frame(&mut wr, &Frame::pong(&frame.payload)).await;
                }
                Ok(frame) if frame.typ == FrameType::GoAway => break,
                Ok(_) => {}
                Err(_) => break,
            },
        }
    }
    drop(lease);
    drop(reader);
}
