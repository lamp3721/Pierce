//! Public gateway (:8443): single-port sniffing, then
//! * `mode=tcp`   → SNI passthrough (end-to-end TLS, raw bytes)
//! * `mode=https` → terminate TLS (ALPN `http/1.1` only), then raw bytes to the backend
//! * `mode=http`  → terminate TLS (ALPN `h2`/`http/1.1`) and forward at L7
//!
//! The edge never parses HTTP unless the tunnel explicitly asks for `mode=http`.

use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::{Body, Frame as BodyFrame, Incoming, SizeHint};
use hyper::client::conn::http1;
use hyper::header::{HeaderMap, HeaderName, HeaderValue, HOST};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, Version};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf, ReadHalf, WriteHalf,
};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use crate::mux::MuxStream;
use crate::server::registry::{AttachedWork, WorkLease};
use crate::server::routing::RouteEntry;
use crate::server::stats::{StreamGuard, TunnelStats};
use crate::server::ServerState;
use crate::util::{copy_bidirectional_cancellable, copy_bidirectional_idle, PrefixedIo};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub type HttpBody = BoxBody<Bytes, BoxError>;

/// Idle lifetime of an attached, keep-alive HTTP stream in the tunnel reuse pool.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Passthrough tunnels have no idle timeout (the endpoints decide).
const FOREVER: Duration = Duration::from_secs(365 * 24 * 3600);
/// How long we wait for the first request head / ClientHello when sniffing (§10).
const SNIFF_TIMEOUT: Duration = Duration::from_secs(5);
/// Upstream response header timeout for `mode=http` (§10 ruling 5).
const UPSTREAM_HEADER_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a request waits for a fresh work connection when the idle pool is
/// momentarily empty (the client refills within milliseconds).
const ATTACH_WAIT: Duration = Duration::from_secs(2);
/// Max bytes we buffer while sniffing.
const MAX_HEAD: usize = 64 * 1024;

pub async fn run_gateway(listener: TcpListener, state: Arc<ServerState>, cancel: CancellationToken) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            res = listener.accept() => match res {
                Ok((stream, peer)) => {
                    let st = state.clone();
                    tokio::spawn(async move {
                        handle_gateway_conn(stream, peer, st).await;
                    });
                }
                Err(e) => {
                    tracing::warn!(error = %e, "gateway accept failed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }
    tracing::debug!("gateway listener stopped");
}

// ---------------------------------------------------------------------------
// Tunnel I/O: one raw byte pipe per work connection (pool) or one mux stream
// ---------------------------------------------------------------------------

/// A raw byte pipe to the client's local service. Dropping it closes the work
/// connection (pool) and releases the registry slot.
pub enum TunnelIo {
    Raw {
        io: PrefixedIo<ReadHalf<TcpStream>, WriteHalf<TcpStream>>,
        _lease: WorkLease,
        cancel: CancellationToken,
    },
    Mux(MuxStream, CancellationToken),
}

impl TunnelIo {
    fn raw(a: AttachedWork) -> TunnelIo {
        TunnelIo::Raw {
            io: PrefixedIo::new(a.conn.leftover, a.conn.rd, a.conn.wr),
            _lease: a.lease,
            cancel: a.session_cancel,
        }
    }

    fn cancelled(&self) -> bool {
        match self {
            TunnelIo::Raw { cancel, .. } => cancel.is_cancelled(),
            TunnelIo::Mux(_, cancel) => cancel.is_cancelled(),
        }
    }
}

fn cancelled_err() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::ConnectionAborted, "client session ended")
}

impl AsyncRead for TunnelIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.cancelled() {
            return Poll::Ready(Err(cancelled_err()));
        }
        match this {
            TunnelIo::Raw { io, .. } => Pin::new(io).poll_read(cx, buf),
            TunnelIo::Mux(s, _) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TunnelIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if this.cancelled() {
            return Poll::Ready(Err(cancelled_err()));
        }
        match this {
            TunnelIo::Raw { io, .. } => Pin::new(io).poll_write(cx, buf),
            TunnelIo::Mux(s, _) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.cancelled() {
            return Poll::Ready(Err(cancelled_err()));
        }
        match this {
            TunnelIo::Raw { io, .. } => Pin::new(io).poll_flush(cx),
            TunnelIo::Mux(s, _) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        match this {
            TunnelIo::Raw { io, .. } => Pin::new(io).poll_shutdown(cx),
            TunnelIo::Mux(s, _) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Borrow one work connection for `tunnel`: an idle pool connection (pool
/// transport) or a new mux stream (mux transport).
pub async fn open_tunnel_io(
    state: &Arc<ServerState>,
    client_id: &str,
    tunnel: &str,
    mode: &str,
) -> Result<TunnelIo, PoolError> {
    let active = state.active();
    if active.transport == "mux" {
        let ctl = state.registry.pick_mux(client_id).ok_or(PoolError::Offline)?;
        let stream = ctl.open_stream_named(tunnel, mode)?;
        Ok(TunnelIo::Mux(stream, ctl.cancel_token()))
    } else {
        // Take an idle work connection. During a burst the client may still be
        // refilling its pool: wait briefly and nudge it with NEED_WORK.
        let deadline = Instant::now() + ATTACH_WAIT;
        loop {
            match state.registry.acquire(client_id, tunnel, mode).await {
                Ok(attached) => return Ok(TunnelIo::raw(attached)),
                Err(crate::server::registry::AttachError::NoIdle) => {
                    if Instant::now() >= deadline {
                        return Err(PoolError::Attach("no idle work connection".into()));
                    }
                    state.maybe_replenish(client_id, true);
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                Err(e) => {
                    state.maybe_replenish(client_id, true);
                    return Err(PoolError::Attach(e.to_string()));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Upstream stream pool for `mode=http` (keeps local-side HTTP/1.1 keep-alive)
// ---------------------------------------------------------------------------

pub struct TunnelPool {
    tunnel: String,
    stats: Arc<TunnelStats>,
    state: Weak<ServerState>,
    max_idle: usize,
    idle: std::sync::Mutex<Vec<IdleConn>>,
}

struct IdleConn {
    sender: http1::SendRequest<HttpBody>,
    since: Instant,
}

#[derive(Debug, thiserror::Error)]
pub enum PoolError {
    #[error("client offline")]
    Offline,
    #[error("attach failed: {0}")]
    Attach(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("hyper: {0}")]
    Hyper(#[from] hyper::Error),
}

impl TunnelPool {
    pub fn new(
        tunnel: &str,
        stats: Arc<TunnelStats>,
        state: Weak<ServerState>,
        max_idle: usize,
    ) -> TunnelPool {
        TunnelPool {
            tunnel: tunnel.to_string(),
            stats,
            state,
            max_idle: max_idle.max(1),
            idle: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn checkin(&self, sender: http1::SendRequest<HttpBody>) {
        if sender.is_closed() {
            return;
        }
        let mut idle = self.idle.lock().unwrap();
        idle.retain(|c| c.since.elapsed() < IDLE_TIMEOUT && !c.sender.is_closed());
        if idle.len() < self.max_idle {
            idle.push(IdleConn {
                sender,
                since: Instant::now(),
            });
        }
    }

    /// Reuse an attached keep-alive stream if possible, otherwise borrow a new
    /// work connection for this tunnel.
    pub async fn checkout(&self, client_id: &str) -> Result<http1::SendRequest<HttpBody>, PoolError> {
        loop {
            let cand = {
                let mut idle = self.idle.lock().unwrap();
                idle.retain(|c| c.since.elapsed() < IDLE_TIMEOUT && !c.sender.is_closed());
                idle.pop()
            };
            match cand {
                Some(c) => {
                    if c.sender.is_closed() {
                        continue;
                    }
                    return Ok(c.sender);
                }
                None => break,
            }
        }
        let state = self.state.upgrade().ok_or(PoolError::Offline)?;
        let io = open_tunnel_io(&state, client_id, &self.tunnel, "http").await?;
        state.maybe_replenish(client_id, false);
        let guard = self.stats.stream_guard();
        let counted = CountingStream::new(io, self.stats.clone(), guard);
        let (sender, conn) = http1::handshake(TokioIo::new(counted)).await?;
        tokio::spawn(async move {
            if let Err(e) = conn.with_upgrades().await {
                tracing::debug!(error = %e, "upstream http/1.1 connection closed");
            }
        });
        Ok(sender)
    }
}

/// Wraps a tunnel pipe, counting traffic in the tunnel's `rx_bytes`/`tx_bytes`.
/// write() = bytes from the public side (rx), read() = bytes back to public (tx).
pub(crate) struct CountingStream<S> {
    inner: S,
    stats: Arc<TunnelStats>,
    _guard: StreamGuard,
}

impl<S> CountingStream<S> {
    pub(crate) fn new(inner: S, stats: Arc<TunnelStats>, guard: StreamGuard) -> CountingStream<S> {
        CountingStream {
            inner,
            stats,
            _guard: guard,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for CountingStream<S> {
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
                self.stats.tx_bytes.fetch_add(n as u64, Ordering::Relaxed);
            }
        }
        r
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for CountingStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &r {
            if *n > 0 {
                self.stats.rx_bytes.fetch_add(*n as u64, Ordering::Relaxed);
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

/// Response body that returns the upstream sender to the pool once fully read.
struct PooledBody {
    inner: Incoming,
    pool: Arc<TunnelPool>,
    sender: Option<http1::SendRequest<HttpBody>>,
    finished: bool,
    errored: bool,
}

impl Body for PooledBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<BodyFrame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(f))) => Poll::Ready(Some(Ok(f))),
            Poll::Ready(Some(Err(e))) => {
                this.errored = true;
                Poll::Ready(Some(Err(Box::new(e))))
            }
            Poll::Ready(None) => {
                this.finished = true;
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for PooledBody {
    fn drop(&mut self) {
        if let Some(sender) = self.sender.take() {
            let clean = !self.errored && (self.finished || self.inner.is_end_stream());
            if clean && !sender.is_closed() {
                self.pool.checkin(sender);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Connection sniffing
// ---------------------------------------------------------------------------

async fn handle_gateway_conn(mut stream: TcpStream, peer: SocketAddr, state: Arc<ServerState>) {
    let _ = stream.set_nodelay(true);
    let mut first = [0u8; 1];
    match stream.peek(&mut first).await {
        Ok(1) => {}
        _ => return,
    }
    if first[0] == 0x16 {
        handle_tls(stream, peer, state).await;
    } else {
        handle_plain(stream, peer, state).await;
    }
}

/// Parsed interesting bits of a TLS ClientHello.
#[derive(Debug, Clone, Default)]
pub struct ClientHelloInfo {
    pub sni: Option<String>,
    pub alpn: Vec<String>,
}

/// Parse a TLS record containing a ClientHello. Returns `None` if malformed
/// or not a ClientHello.
pub fn parse_client_hello(record: &[u8]) -> Option<ClientHelloInfo> {
    if record.len() < 5 || record[0] != 0x16 {
        return None;
    }
    let rec_len = u16::from_be_bytes([record[3], record[4]]) as usize;
    if record.len() < 5 + rec_len {
        return None;
    }
    let msg = &record[5..5 + rec_len];
    if msg.len() < 4 || msg[0] != 0x01 {
        return None;
    }
    let hs_len = ((msg[1] as usize) << 16) | ((msg[2] as usize) << 8) | (msg[3] as usize);
    if msg.len() < 4 + hs_len {
        return None;
    }
    let body = &msg[4..4 + hs_len];
    let mut info = ClientHelloInfo::default();
    if body.len() < 34 {
        return None;
    }
    let mut p = 34usize; // version(2) + random(32)
    if p >= body.len() {
        return Some(info);
    }
    let sid_len = body[p] as usize;
    p += 1;
    if p + sid_len > body.len() {
        return None;
    }
    p += sid_len;
    if p + 2 > body.len() {
        return None;
    }
    let cs_len = u16::from_be_bytes([body[p], body[p + 1]]) as usize;
    p += 2;
    if p + cs_len > body.len() {
        return None;
    }
    p += cs_len;
    if p + 1 > body.len() {
        return None;
    }
    let comp_len = body[p] as usize;
    p += 1;
    if p + comp_len > body.len() {
        return None;
    }
    p += comp_len;
    if p + 2 > body.len() {
        return Some(info);
    }
    let ext_len = u16::from_be_bytes([body[p], body[p + 1]]) as usize;
    p += 2;
    let end = (p + ext_len).min(body.len());
    while p + 4 <= end {
        let etype = u16::from_be_bytes([body[p], body[p + 1]]);
        let elen = u16::from_be_bytes([body[p + 2], body[p + 3]]) as usize;
        p += 4;
        if p + elen > end {
            break;
        }
        let edata = &body[p..p + elen];
        match etype {
            0x0000 => {
                // server_name
                if edata.len() >= 2 {
                    let list_len = u16::from_be_bytes([edata[0], edata[1]]) as usize;
                    let list_end = (2 + list_len).min(edata.len());
                    let list = &edata[2..list_end];
                    let mut q = 0usize;
                    while q + 3 <= list.len() {
                        let ntype = list[q];
                        let nlen = u16::from_be_bytes([list[q + 1], list[q + 2]]) as usize;
                        q += 3;
                        if q + nlen > list.len() {
                            break;
                        }
                        if ntype == 0 {
                            if let Ok(s) = std::str::from_utf8(&list[q..q + nlen]) {
                                if !s.is_empty() {
                                    info.sni = Some(s.to_ascii_lowercase());
                                }
                            }
                            break;
                        }
                        q += nlen;
                    }
                }
            }
            0x0010 => {
                // ALPN
                if edata.len() >= 2 {
                    let list_len = u16::from_be_bytes([edata[0], edata[1]]) as usize;
                    let list_end = (2 + list_len).min(edata.len());
                    let list = &edata[2..list_end];
                    let mut q = 0usize;
                    while q < list.len() {
                        let l = list[q] as usize;
                        q += 1;
                        if q + l > list.len() {
                            break;
                        }
                        if let Ok(s) = std::str::from_utf8(&list[q..q + l]) {
                            info.alpn.push(s.to_string());
                        }
                        q += l;
                    }
                }
            }
            _ => {}
        }
        p += elen;
    }
    Some(info)
}

async fn read_client_hello(stream: &mut TcpStream) -> Option<(BytesMut, ClientHelloInfo)> {
    let mut buf = BytesMut::with_capacity(4096);
    let deadline = Instant::now() + SNIFF_TIMEOUT;
    loop {
        if buf.len() >= 5 {
            let rec_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
            if buf.len() >= 5 + rec_len {
                let hello = parse_client_hello(&buf[..5 + rec_len])?;
                return Some((buf, hello));
            }
        }
        if buf.len() > MAX_HEAD {
            return None;
        }
        let remaining = deadline.checked_duration_since(Instant::now())?;
        match tokio::time::timeout(remaining, stream.read_buf(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => {}
            _ => return None,
        }
    }
}

/// Read the request head (`\r\n\r\n` terminated) without consuming it.
async fn read_http_head<S: AsyncRead + Unpin>(
    io: &mut S,
    buf: &mut BytesMut,
    t: Duration,
) -> Option<()> {
    let deadline = Instant::now() + t;
    loop {
        if find_head_end(buf).is_some() {
            return Some(());
        }
        if buf.len() > MAX_HEAD {
            return None;
        }
        let remaining = deadline.checked_duration_since(Instant::now())?;
        match tokio::time::timeout(remaining, io.read_buf(buf)).await {
            Ok(Ok(n)) if n > 0 => {}
            _ => return None,
        }
    }
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn head_str(buf: &[u8]) -> String {
    let end = find_head_end(buf).map(|i| i + 4).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).to_string()
}

/// `Host:` header value from a raw request head.
fn parse_host_header(buf: &[u8]) -> Option<String> {
    for line in head_str(buf).lines() {
        let low = line.to_ascii_lowercase();
        if let Some(v) = low.strip_prefix("host:") {
            let _ = v;
            // take the original casing from the raw line
            let raw = line.splitn(2, ':').nth(1).unwrap_or("").trim().to_string();
            if !raw.is_empty() {
                return Some(raw);
            }
        }
    }
    None
}

/// Request path from the request line.
fn parse_request_path(buf: &[u8]) -> Option<String> {
    let head = head_str(buf);
    let line = head.lines().next()?;
    let mut parts = line.split_whitespace();
    let _method = parts.next()?;
    let target = parts.next()?;
    // strip query
    Some(target.split('?').next().unwrap_or("/").to_string())
}

async fn write_simple_response<S: AsyncWrite + Unpin>(io: &mut S, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = io.write_all(resp.as_bytes()).await;
    let _ = io.flush().await;
    let _ = io.shutdown().await;
}

async fn tls_accept<S: AsyncRead + AsyncWrite + Unpin>(
    io: S,
    cfg: Arc<rustls::ServerConfig>,
) -> Option<tokio_rustls::server::TlsStream<S>> {
    let acceptor = tokio_rustls::TlsAcceptor::from(cfg);
    match tokio::time::timeout(Duration::from_secs(10), acceptor.accept(io)).await {
        Ok(Ok(t)) => Some(t),
        Ok(Err(e)) => {
            tracing::debug!(error = %e, "tls handshake failed");
            None
        }
        Err(_) => {
            tracing::debug!("tls handshake timed out");
            None
        }
    }
}

async fn handle_tls(mut stream: TcpStream, peer: SocketAddr, state: Arc<ServerState>) {
    let active = state.active();
    let (buf, info) = match read_client_hello(&mut stream).await {
        Some(v) => v,
        None => return,
    };
    let sni = info.sni.unwrap_or_default();
    let entries = active.routes.entries_for_host(&sni);
    let tcp_entry = entries.iter().find(|e| e.is_tcp()).map(|e| (*e).clone());
    let https_entry = entries
        .iter()
        .find(|e| !e.is_tcp() && !e.is_http())
        .map(|e| (*e).clone());
    let http_entry = entries.iter().find(|e| e.is_http()).map(|e| (*e).clone());

    let (rd, wr) = tokio::io::split(stream);
    let io = PrefixedIo::new(buf.freeze(), rd, wr);

    // 1. mode=tcp: never terminate, just pass the bytes through.
    if let Some(entry) = tcp_entry {
        passthrough(io, entry, state, false).await;
        return;
    }

    // 2. mode=https: terminate TLS (http/1.1 only) then pass bytes through.
    if let Some(entry) = https_entry {
        let Some(pair) = active.certs.for_domain(&sni) else {
            tracing::debug!(sni = %sni, "no certificate for https tunnel, dropping");
            return;
        };
        if let Some(tls) = tls_accept(io, pair.h1).await {
            passthrough(tls, entry, state, true).await;
        }
        return;
    }

    // 3. mode=http: terminate TLS with h2/h1 and forward at L7.
    if let Some(entry) = http_entry {
        let _ = entry;
        let Some(pair) = active.certs.for_domain(&sni) else {
            tracing::debug!(sni = %sni, "no certificate for http tunnel, dropping");
            return;
        };
        if let Some(tls) = tls_accept(io, pair.l7).await {
            serve_l7(tls, state, Some(sni), "https", peer.ip()).await;
        }
        return;
    }

    // 4. Unknown SNI: use default_cert (h1 only), then route by Host header.
    let Some(pair) = active.certs.default_config() else {
        tracing::debug!(sni = %sni, "unknown SNI and no default_cert, dropping");
        return;
    };
    let Some(tls) = tls_accept(io, pair.h1).await else {
        return;
    };
    dispatch_by_host(tls, Some(sni), peer.ip(), state).await;
}

async fn handle_plain(mut stream: TcpStream, peer: SocketAddr, state: Arc<ServerState>) {
    let active = state.active();
    let mut buf = BytesMut::with_capacity(4096);
    if read_http_head(&mut stream, &mut buf, SNIFF_TIMEOUT).await.is_none() {
        return;
    }
    let host = parse_host_header(&buf).unwrap_or_default();
    let path = parse_request_path(&buf).unwrap_or_else(|| "/".to_string());
    let entry = active.routes.lookup(&host, &path).cloned();
    let (rd, wr) = tokio::io::split(stream);
    let io = PrefixedIo::new(buf.freeze(), rd, wr);
    match entry {
        Some(e) if e.is_http() => serve_l7(io, state, None, "http", peer.ip()).await,
        Some(e) => passthrough(io, e, state, true).await,
        None => {
            let mut io = io;
            write_simple_response(&mut io, "404 Not Found", "not found\n").await;
        }
    }
}

/// After TLS termination with the default cert: sniff the Host header and
/// either forward at L7 (`mode=http`) or pass bytes through.
async fn dispatch_by_host<S>(
    mut io: S,
    sni: Option<String>,
    peer_ip: IpAddr,
    state: Arc<ServerState>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let active = state.active();
    let mut buf = BytesMut::with_capacity(4096);
    if read_http_head(&mut io, &mut buf, SNIFF_TIMEOUT).await.is_none() {
        return;
    }
    let host = parse_host_header(&buf).unwrap_or_default();
    let path = parse_request_path(&buf).unwrap_or_else(|| "/".to_string());
    let entry = active.routes.lookup(&host, &path).cloned();
    let (rd, wr) = tokio::io::split(io);
    let io = PrefixedIo::new(buf.freeze(), rd, wr);
    match entry {
        Some(e) if e.is_http() => serve_l7(io, state, sni, "https", peer_ip).await,
        Some(e) => passthrough(io, e, state, true).await,
        None => {
            let mut io = io;
            write_simple_response(&mut io, "404 Not Found", "not found\n").await;
        }
    }
}

/// `mode=https` / `mode=tcp`: one browser connection borrows one work
/// connection and the bytes flow untouched in both directions. No HTTP
/// parsing, no rewriting, no idle timeout, `requests` stays 0.
async fn passthrough<S>(
    mut io: S,
    entry: RouteEntry,
    state: Arc<ServerState>,
    http_fallback: bool,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let stats = state.stats.get_or_create(&entry.tunnel);
    let guard = stats.stream_guard();
    let tunnel_io = match open_tunnel_io(&state, &entry.client_id, &entry.tunnel, &entry.mode).await {
        Ok(io) => io,
        Err(e) => {
            stats.errors.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(error = %e, tunnel = %entry.tunnel, "attach failed");
            if http_fallback {
                // §10 ruling 8: ATTACH_ERR maps to HTTP 502.
                write_simple_response(&mut io, "502 Bad Gateway", "bad gateway\n").await;
            }
            return;
        }
    };
    state.maybe_replenish(&entry.client_id, false);
    let cancel = state
        .registry
        .session_token(&entry.client_id)
        .unwrap_or_default();
    let counted = CountingStream::new(tunnel_io, stats.clone(), guard);
    if let Err(e) = copy_bidirectional_cancellable(io, counted, cancel).await {
        tracing::debug!(error = %e, tunnel = %entry.tunnel, "passthrough ended");
    }
    state.maybe_replenish(&entry.client_id, false);
}

/// Terminate the browser connection with hyper (h1 keep-alive or h2).
async fn serve_l7<S>(
    io: S,
    state: Arc<ServerState>,
    sni: Option<String>,
    scheme: &'static str,
    peer_ip: IpAddr,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let st = state.clone();
    let svc = service_fn(move |req| {
        let st = st.clone();
        let sni = sni.clone();
        async move {
            let resp = handle_http(req, st, sni, scheme, peer_ip).await;
            Ok::<Response<HttpBody>, Infallible>(resp)
        }
    });
    let builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    if let Err(e) = builder
        .serve_connection_with_upgrades(TokioIo::new(io), svc)
        .await
    {
        tracing::debug!(error = %e, "http connection ended");
    }
}

// ---------------------------------------------------------------------------
// HTTP forwarding (mode=http only)
// ---------------------------------------------------------------------------

fn empty_body() -> HttpBody {
    let e: Empty<Bytes> = Empty::new();
    e.map_err(|never: Infallible| -> BoxError { match never {} })
        .boxed()
}

fn plain_response(status: StatusCode, msg: &str) -> Response<HttpBody> {
    let body = Full::new(Bytes::from(format!("{msg}\n")))
        .map_err(|never: Infallible| -> BoxError { match never {} })
        .boxed();
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp
}

fn connection_tokens(headers: &HeaderMap) -> Vec<String> {
    let mut out = Vec::new();
    for v in headers.get_all(hyper::header::CONNECTION).iter() {
        if let Ok(s) = v.to_str() {
            for tok in s.split(',') {
                let t = tok.trim().to_ascii_lowercase();
                if !t.is_empty() {
                    out.push(t);
                }
            }
        }
    }
    out
}

fn is_hop_by_hop(name: &HeaderName, conn_tokens: &[String]) -> bool {
    let n = name.as_str();
    matches!(
        n,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    ) || conn_tokens.iter().any(|t| t == n)
}

fn make_upstream_request(
    parts: &hyper::http::request::Parts,
    body: HttpBody,
    peer_ip: IpAddr,
    host: &str,
    scheme: &str,
) -> Request<HttpBody> {
    let mut req = Request::new(body);
    *req.method_mut() = parts.method.clone();
    let pq = parts.uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    if let Ok(uri) = pq.parse::<hyper::Uri>() {
        *req.uri_mut() = uri;
    }
    *req.version_mut() = Version::HTTP_11;
    let headers = req.headers_mut();
    let conn_tokens = connection_tokens(&parts.headers);
    for (name, value) in parts.headers.iter() {
        if is_hop_by_hop(name, &conn_tokens) {
            continue;
        }
        headers.append(name.clone(), value.clone());
    }
    if !headers.contains_key(HOST) {
        if let Ok(v) = HeaderValue::from_str(host) {
            headers.insert(HOST, v);
        }
    }
    let xff = match headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        Some(existing) if !existing.is_empty() => format!("{existing}, {peer_ip}"),
        _ => peer_ip.to_string(),
    };
    if let Ok(v) = HeaderValue::from_str(&xff) {
        headers.insert("x-forwarded-for", v);
    }
    if let Ok(v) = HeaderValue::from_str(scheme) {
        headers.insert("x-forwarded-proto", v);
    }
    if let Ok(v) = HeaderValue::from_str(host) {
        headers.insert("x-forwarded-host", v);
    }
    headers.insert("via", HeaderValue::from_static("1.1 pierce"));
    req
}

async fn handle_http(
    mut req: Request<Incoming>,
    state: Arc<ServerState>,
    sni: Option<String>,
    scheme: &'static str,
    peer_ip: IpAddr,
) -> Response<HttpBody> {
    let active = state.active();
    let host_header = req
        .headers()
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let route_host = host_header.clone().or_else(|| sni.clone()).unwrap_or_default();
    let path = req.uri().path().to_string();
    let entry = match active.routes.lookup(&route_host, &path) {
        Some(e) if e.is_http() => (*e).clone(),
        _ => return plain_response(StatusCode::NOT_FOUND, "not found"),
    };

    let stats = state.stats.get_or_create(&entry.tunnel);
    stats.requests.fetch_add(1, Ordering::Relaxed);

    let pool = match state.pool(&entry.tunnel) {
        Some(p) => p,
        None => {
            stats.errors.fetch_add(1, Ordering::Relaxed);
            return plain_response(StatusCode::BAD_GATEWAY, "tunnel unavailable");
        }
    };

    let on_upgrade = hyper::upgrade::on(&mut req);
    let (parts, body) = req.into_parts();
    let can_retry =
        (parts.method == Method::GET || parts.method == Method::HEAD) && body.is_end_stream();
    let original_host = host_header.clone().unwrap_or_else(|| route_host.clone());

    let mut body_opt = Some(body);
    let mut attempt = 0u32;
    let (sender, resp) = loop {
        let mut s = match pool.checkout(&entry.client_id).await {
            Ok(s) => s,
            Err(e) => {
                stats.errors.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(error = %e, tunnel = %entry.tunnel, "upstream checkout failed");
                return plain_response(StatusCode::BAD_GATEWAY, "tunnel offline");
            }
        };
        let body: HttpBody = match body_opt.take() {
            Some(incoming) => incoming.map_err(|e| -> BoxError { Box::new(e) }).boxed(),
            None => empty_body(),
        };
        let upstream = make_upstream_request(&parts, body, peer_ip, &original_host, scheme);
        let send_result = match tokio::time::timeout(
            UPSTREAM_HEADER_TIMEOUT,
            s.send_request(upstream),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => {
                // §10: 60s without response headers -> 504.
                stats.errors.fetch_add(1, Ordering::Relaxed);
                return plain_response(StatusCode::GATEWAY_TIMEOUT, "upstream timeout");
            }
        };
        match send_result {
            Ok(resp) => break (s, resp),
            Err(e) => {
                tracing::debug!(error = %e, tunnel = %entry.tunnel, attempt, "upstream request failed");
                drop(s);
                if attempt == 0 && can_retry {
                    attempt = 1;
                    continue;
                }
                stats.errors.fetch_add(1, Ordering::Relaxed);
                return plain_response(StatusCode::BAD_GATEWAY, "upstream request failed");
            }
        }
    };

    let status = resp.status();
    if status == StatusCode::SWITCHING_PROTOCOLS {
        let headers = resp.headers().clone();
        let upstream_upgrade = hyper::upgrade::on(resp);
        // The upstream stream is no longer an HTTP/1.1 keep-alive connection.
        drop(sender);
        tokio::spawn(async move {
            let browser = match tokio::time::timeout(Duration::from_secs(10), on_upgrade).await {
                Ok(Ok(io)) => io,
                _ => return,
            };
            let upstream =
                match tokio::time::timeout(Duration::from_secs(10), upstream_upgrade).await {
                    Ok(Ok(io)) => io,
                    _ => return,
                };
            let a = TokioIo::new(browser);
            let b = TokioIo::new(upstream);
            let _ = copy_bidirectional_idle(a, b, FOREVER).await;
        });
        let mut builder = Response::builder().status(status);
        *builder.headers_mut().unwrap() = headers;
        return builder
            .body(empty_body())
            .unwrap_or_else(|_| plain_response(StatusCode::BAD_GATEWAY, "upgrade response failed"));
    }

    let (resp_parts, resp_body) = resp.into_parts();
    let mut builder = Response::builder().status(resp_parts.status);
    {
        let headers = builder.headers_mut().unwrap();
        let conn_tokens = connection_tokens(&resp_parts.headers);
        for (name, value) in resp_parts.headers.iter() {
            if is_hop_by_hop(name, &conn_tokens) {
                continue;
            }
            headers.append(name.clone(), value.clone());
        }
    }
    let pooled = PooledBody {
        inner: resp_body,
        pool: pool.clone(),
        sender: Some(sender),
        finished: false,
        errored: false,
    };
    builder
        .body(pooled.boxed())
        .unwrap_or_else(|_| plain_response(StatusCode::BAD_GATEWAY, "response build failed"))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn build_client_hello(sni: Option<&str>, alpn: &[&str]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&[0x03, 0x03]);
        body.extend_from_slice(&[0x11u8; 32]);
        body.push(0);
        body.extend_from_slice(&[0x00, 0x02, 0x13, 0x01]);
        body.push(1);
        body.push(0);
        let mut ext = Vec::new();
        if let Some(name) = sni {
            let n = name.as_bytes();
            let mut sn = Vec::new();
            sn.extend_from_slice(&((n.len() + 3) as u16).to_be_bytes());
            sn.push(0);
            sn.extend_from_slice(&(n.len() as u16).to_be_bytes());
            sn.extend_from_slice(n);
            ext.extend_from_slice(&0x0000u16.to_be_bytes());
            ext.extend_from_slice(&(sn.len() as u16).to_be_bytes());
            ext.extend_from_slice(&sn);
        }
        if !alpn.is_empty() {
            let mut list = Vec::new();
            for p in alpn {
                list.push(p.len() as u8);
                list.extend_from_slice(p.as_bytes());
            }
            let mut al = Vec::new();
            al.extend_from_slice(&(list.len() as u16).to_be_bytes());
            al.extend_from_slice(&list);
            ext.extend_from_slice(&0x0010u16.to_be_bytes());
            ext.extend_from_slice(&(al.len() as u16).to_be_bytes());
            ext.extend_from_slice(&al);
        }
        body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
        body.extend_from_slice(&ext);

        let mut hs = vec![0x01];
        let l = body.len();
        hs.push(((l >> 16) & 0xff) as u8);
        hs.push(((l >> 8) & 0xff) as u8);
        hs.push((l & 0xff) as u8);
        hs.extend_from_slice(&body);

        let mut rec = vec![0x16, 0x03, 0x01];
        rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
        rec.extend_from_slice(&hs);
        rec
    }

    #[test]
    fn parses_sni_and_alpn_from_client_hello() {
        let rec = build_client_hello(Some("app.example.com"), &["h2", "http/1.1"]);
        let info = parse_client_hello(&rec).unwrap();
        assert_eq!(info.sni.as_deref(), Some("app.example.com"));
        assert_eq!(info.alpn, vec!["h2".to_string(), "http/1.1".to_string()]);
    }

    #[test]
    fn parses_hello_without_sni() {
        let rec = build_client_hello(None, &["http/1.1"]);
        let info = parse_client_hello(&rec).unwrap();
        assert!(info.sni.is_none());
        assert_eq!(info.alpn, vec!["http/1.1".to_string()]);
    }

    #[test]
    fn rejects_garbage_and_truncated_hellos() {
        assert!(parse_client_hello(&[0x16, 0x03, 0x01]).is_none());
        assert!(parse_client_hello(&[0x17, 0, 0, 0, 1, 0]).is_none());
        let rec = build_client_hello(Some("a.example.com"), &["h2"]);
        for cut in 0..rec.len() {
            assert!(parse_client_hello(&rec[..cut]).is_none(), "cut={cut}");
        }
    }

    #[test]
    fn hop_by_hop_headers_are_identified() {
        let mut h = HeaderMap::new();
        h.insert(
            hyper::header::CONNECTION,
            HeaderValue::from_static("keep-alive, x-custom"),
        );
        let tokens = connection_tokens(&h);
        assert!(is_hop_by_hop(&HeaderName::from_static("connection"), &tokens));
        assert!(is_hop_by_hop(&HeaderName::from_static("keep-alive"), &tokens));
        assert!(is_hop_by_hop(&HeaderName::from_static("transfer-encoding"), &tokens));
        assert!(is_hop_by_hop(&HeaderName::from_static("upgrade"), &tokens));
        assert!(is_hop_by_hop(&HeaderName::from_static("x-custom"), &tokens));
        assert!(!is_hop_by_hop(&HeaderName::from_static("content-length"), &tokens));
        assert!(!is_hop_by_hop(&HeaderName::from_static("x-forwarded-for"), &tokens));
    }

    #[test]
    fn parses_request_head() {
        let raw = b"GET /a/b?x=1 HTTP/1.1\r\nHost: App.Example.com:8443\r\nUser-Agent: t\r\n\r\n";
        assert_eq!(parse_host_header(raw).as_deref(), Some("App.Example.com:8443"));
        assert_eq!(parse_request_path(raw).as_deref(), Some("/a/b"));
        assert!(find_head_end(raw).is_some());
    }
}
