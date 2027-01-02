//! `mode=http`: the Server terminates HTTP (h1 keep-alive or h2) and forwards
//! each request as HTTP/1.1 over a borrowed work connection.
//!
//! The upstream connection is kept alive across requests and parked in the
//! pool's reuse state, so a page of requests costs one backend TCP connection.

use std::convert::Infallible;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::{Body, Frame as BodyFrame, Incoming, SizeHint};
use hyper::client::conn::http1;
use hyper::header::{
    HeaderMap, HeaderName, HeaderValue, CONTENT_LENGTH, EXPECT, HOST, TRANSFER_ENCODING,
};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, Version};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::sync::CancellationToken;

use crate::io::PrefixedStream;
use crate::server::gateway::{wait_idle, Activity};
use crate::server::routing::RouteEntry;
use crate::server::stats::{StreamGuard, TunnelStats};
use crate::server::ServerState;
use crate::tuning::{
    H2_INITIAL_CONNECTION_WINDOW, H2_INITIAL_STREAM_WINDOW, H2_KEEP_ALIVE_INTERVAL,
    H2_MAX_FRAME_SIZE, H2_MAX_SEND_BUF_SIZE, H2_STREAMS_PER_POOL_SLOT, HEADER_READ_TIMEOUT,
    SMALL_REQUEST_BODY_MAX, SMALL_REQUEST_BODY_READ_TIMEOUT,
};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub type HttpBody = BoxBody<Bytes, BoxError>;
/// Upstream HTTP/1.1 connection handle kept in the pool's reuse state.
pub type HttpSender = http1::SendRequest<HttpBody>;

/// §10 ruling 5: an upstream that sends no response head within 60s is dead.
const UPSTREAM_HEADER_TIMEOUT: Duration = Duration::from_secs(60);
/// Wraps a tunnel pipe, counting traffic in the tunnel's `rx_bytes`/`tx_bytes`.
/// write() = bytes from the public side (rx), read() = bytes back to public (tx).
/// Per-upstream-connection byte counters.
///
/// Each connection has its own cache line; the connection task increments it
/// (uncontended) and the response path flushes it once when the response ends
/// or the connection closes. This avoids the old per-frame `fetch_add` on the
/// shared `TunnelStats` cache line while keeping stats observable per request.
#[derive(Debug, Default)]
pub struct ConnCounters {
    rx: AtomicU64,
    tx: AtomicU64,
}

impl ConnCounters {
    fn add_rx(&self, n: u64) {
        self.rx.fetch_add(n, Ordering::Relaxed);
    }

    fn add_tx(&self, n: u64) {
        self.tx.fetch_add(n, Ordering::Relaxed);
    }

    pub(crate) fn flush(&self, stats: &TunnelStats) {
        let rx = self.rx.swap(0, Ordering::Relaxed);
        let tx = self.tx.swap(0, Ordering::Relaxed);
        if rx > 0 {
            stats.rx_bytes.fetch_add(rx, Ordering::Relaxed);
        }
        if tx > 0 {
            stats.tx_bytes.fetch_add(tx, Ordering::Relaxed);
        }
    }
}

pub(crate) struct CountingStream<S> {
    inner: S,
    stats: Arc<TunnelStats>,
    counters: Arc<ConnCounters>,
    _guard: StreamGuard,
    enabled: bool,
}

impl<S> CountingStream<S> {
    pub(crate) fn new(
        inner: S,
        stats: Arc<TunnelStats>,
        guard: StreamGuard,
        counters: Arc<ConnCounters>,
    ) -> CountingStream<S> {
        CountingStream {
            inner,
            stats,
            counters,
            _guard: guard,
            enabled: crate::tuning::stats_enabled(),
        }
    }
}

impl<S> Drop for CountingStream<S> {
    fn drop(&mut self) {
        if self.enabled {
            self.counters.flush(&self.stats);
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
            if self.enabled && n > 0 {
                self.counters.add_tx(n as u64);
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
            if self.enabled && *n > 0 {
                self.counters.add_rx(*n as u64);
            }
        }
        r
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        if let Poll::Ready(Ok(n)) = &r {
            if self.enabled && *n > 0 {
                self.counters.add_rx(*n as u64);
            }
        }
        r
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Response body that returns the upstream connection to the reuse pool once
/// it has been read completely (and drops it otherwise: a half-read body would
/// desynchronise the next request on that connection).
struct PooledBody {
    inner: Incoming,
    state: Arc<ServerState>,
    /// Reuse-pool key: tunnel + upstream (keep-alive is per upstream).
    reuse_key: Arc<str>,
    sender: Option<HttpSender>,
    finished: bool,
    errored: bool,
    /// Touched for every response body frame (C2 idle permit TTL).
    activity: Arc<Activity>,
    /// Per-tunnel upstream quota permit (C3), held for the active request and
    /// released when the body finishes/drops (before the connection parks).
    _permit: Option<tokio::sync::OwnedSemaphorePermit>,
    /// Per-connection byte counters, flushed once when this response ends.
    counters: Arc<ConnCounters>,
    stats: Arc<TunnelStats>,
}

impl Body for PooledBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<BodyFrame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(f))) => {
                this.activity.touch();
                Poll::Ready(Some(Ok(f)))
            }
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
        // Flush this response's bytes once, before the connection is parked.
        self.counters.flush(&self.stats);
        if let Some(sender) = self.sender.take() {
            let clean = !self.errored && (self.finished || self.inner.is_end_stream());
            if clean && !sender.is_closed() {
                let active = self.state.active();
                self.state.pool.put_reuse(
                    &self.reuse_key,
                    sender,
                    self.counters.clone(),
                    active.reuse_max as usize,
                );
            }
        }
    }
}

fn empty_body() -> HttpBody {
    let e: Empty<Bytes> = Empty::new();
    e.map_err(|never: Infallible| -> BoxError { match never {} })
        .boxed()
}

pub(crate) fn plain_response(status: StatusCode, msg: &str) -> Response<HttpBody> {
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
    host: &HeaderValue,
    scheme: &str,
) -> Request<HttpBody> {
    let mut req = Request::new(body);
    *req.method_mut() = parts.method.clone();
    let pq = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");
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
        headers.insert(HOST, host.clone());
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
    headers.insert("x-forwarded-host", host.clone());
    headers.insert("via", HeaderValue::from_static("1.1 pierce"));
    req
}

/// Why `checkout` could not produce an upstream connection.
enum CheckoutError {
    /// No work connection / tunnel is offline: HTTP 502.
    Offline,
    /// The per-tunnel upstream quota stayed exhausted past its wait budget:
    /// HTTP 503 `upstream busy` (counted separately from 502).
    Busy,
    /// `side=http backend=tls`: the TLS handshake with the intranet failed or
    /// timed out: HTTP 502 (never reuses the broken connection).
    Tls,
}

/// Outbound TLS parameters for an L7 upstream (`side=http backend=tls`).
#[derive(Clone, Copy)]
struct UpstreamTls<'a> {
    verify: bool,
    sni: Option<&'a str>,
}

/// Host part of an upstream `host:port` (or IPv6 `[addr]:port`). `unix:` has
/// no host name; an SNI override is then required.
fn upstream_host(upstream: &str) -> Option<&str> {
    if upstream.starts_with("unix:") {
        return None;
    }
    if let Some(rest) = upstream.strip_prefix('[') {
        return rest.split(']').next();
    }
    match upstream.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            Some(host)
        }
        _ => Some(upstream),
    }
}

/// Build the rustls server name: explicit `tls_sni` override, else the
/// upstream host (IP literals are checked as IP SANs).
fn upstream_server_name(
    sni: Option<&str>,
    upstream: &str,
) -> Result<rustls::pki_types::ServerName<'static>, CheckoutError> {
    let raw = match sni.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => s.to_string(),
        None => match upstream_host(upstream) {
            Some(h) => h.to_string(),
            None => {
                tracing::warn!(
                    upstream,
                    "upstream tls needs tls_sni when the target has no host name"
                );
                return Err(CheckoutError::Tls);
            }
        },
    };
    rustls::pki_types::ServerName::try_from(raw.clone()).map_err(|e| {
        tracing::warn!(upstream, sni = %raw, error = %e, "invalid upstream tls server name");
        CheckoutError::Tls
    })
}

/// Borrow an upstream HTTP/1.1 connection: reuse a parked one when possible,
/// otherwise acquire the per-tunnel upstream quota, take a live work
/// connection from the pool and handshake on it.
///
/// Uses `acquire_live` so a pooled connection the peer closed while idle is
/// detected by `probe_now`, dropped and re-borrowed once (including POSTs),
/// instead of surfacing as a handshake/request failure. Any bytes read by the
/// probe stay in the returned `PrefixedStream`.
async fn checkout(
    state: &Arc<ServerState>,
    client_id: &str,
    tunnel: &str,
    upstream: &str,
    reuse_key: &str,
    tls: Option<UpstreamTls<'_>>,
) -> Result<
    (
        HttpSender,
        tokio::sync::OwnedSemaphorePermit,
        Arc<ConnCounters>,
    ),
    CheckoutError,
> {
    let stats = state.stats.get_or_create(tunnel);

    // C3: one permit per active upstream request, per (client, tunnel). It is
    // acquired before the reuse check / work borrow and travels with the
    // response body, so a finished response releases it as its connection is
    // parked for reuse. (If the permit were held by an idle parked connection,
    // waiters could never reach `take_reuse` and the tunnel would deadlock.)
    let sem = state.pool.upstream_semaphore(client_id, tunnel);
    let permit = match tokio::time::timeout(
        crate::tuning::upstream_permit_wait(),
        sem.acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        _ => {
            tracing::debug!(tunnel, "upstream quota wait timed out");
            return Err(CheckoutError::Busy);
        }
    };

    // Keep-alive connections are tied to one upstream: `/api` and `/` must
    // never share a parked connection. The key is precomputed at route build.
    if let Some((sender, counters)) = state.pool.take_reuse(reuse_key) {
        stats.reuse_hits.fetch_add(1, Ordering::Relaxed);
        return Ok((sender, permit, counters));
    }

    let borrowed = match state
        .acquire_live(client_id, tunnel, "http", "", Some(upstream))
        .await
    {
        Ok(b) => b,
        Err(crate::error::PierceError::Busy) => {
            tracing::debug!(tunnel, "pool busy (waiter cap or pool_max reached)");
            return Err(CheckoutError::Busy);
        }
        Err(e) => {
            tracing::debug!(error = %e, tunnel, "no work connection");
            return Err(CheckoutError::Offline);
        }
    };
    let crate::server::pool::Borrowed { io, lease, cancel } = borrowed;
    stats.reuse_misses.fetch_add(1, Ordering::Relaxed);
    // Watermark prefetch (A4): only nudge the client when the unattached pool
    // is below target, instead of on every request.
    let target = state.active().pool_target_for(client_id);
    if state.pool.need_prefetch(client_id, target) {
        state.maybe_replenish(client_id, true);
    }
    let guard = stats.stream_guard();
    let counters = Arc::new(ConnCounters::default());
    let counted = CountingStream::new(io, stats.clone(), guard, counters.clone());
    // `cancel` fires when the client's control connection dies; the io wrapper
    // watches it, so the pooled sender dies with the session too.
    let io = CancellableIo {
        inner: counted,
        cancel,
    };
    let sender = match tls {
        None => {
            let (sender, conn) = match http1::handshake(TokioIo::new(io)).await {
                Ok(v) => v,
                Err(_) => {
                    // `permit`/`lease` drop here: an early handshake failure
                    // releases the quota immediately and cannot starve the
                    // tunnel.
                    return Err(CheckoutError::Offline);
                }
            };
            tokio::spawn(async move {
                // The work lease lives for the whole connection lifetime; the
                // quota permit lives with the response body instead.
                let _lease = lease;
                if let Err(e) = conn.with_upgrades().await {
                    tracing::debug!(error = %e, "upstream http/1.1 connection closed");
                }
            });
            sender
        }
        Some(t) => {
            // L7 re-encryption to the intranet: wrap the borrowed work
            // connection in a rustls client session. A failed handshake drops
            // `lease`/`permit` here and never enters the reuse pool.
            let name = upstream_server_name(t.sni, upstream)?;
            let cfg = crate::server::tls::upstream_client_config(t.verify);
            let connector = tokio_rustls::TlsConnector::from(cfg);
            let connect = connector.connect_with(name, io, |conn| {
                conn.set_buffer_limit(Some(crate::server::tls::TLS_BUF_LIMIT))
            });
            let tls_io =
                match tokio::time::timeout(crate::tuning::UPSTREAM_TLS_HANDSHAKE_TIMEOUT, connect)
                    .await
                {
                    Ok(Ok(s)) => s,
                    Ok(Err(e)) => {
                        tracing::warn!(
                            tunnel,
                            upstream,
                            error = %e,
                            "upstream tls handshake failed"
                        );
                        return Err(CheckoutError::Tls);
                    }
                    Err(_) => {
                        tracing::warn!(tunnel, upstream, "upstream tls handshake timed out");
                        return Err(CheckoutError::Tls);
                    }
                };
            let (sender, conn) = match http1::handshake(TokioIo::new(tls_io)).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::debug!(tunnel, upstream, error = %e, "upstream tls http handshake failed");
                    return Err(CheckoutError::Offline);
                }
            };
            tokio::spawn(async move {
                let _lease = lease;
                if let Err(e) = conn.with_upgrades().await {
                    tracing::debug!(error = %e, "upstream https/1.1 connection closed");
                }
            });
            sender
        }
    };
    Ok((sender, permit, counters))
}

/// Ends the connection as soon as the owning client's session goes away.
struct CancellableIo<S> {
    inner: S,
    cancel: CancellationToken,
}

impl<S: AsyncRead + Unpin> AsyncRead for CancellableIo<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.cancel.is_cancelled() {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "client session ended",
            )));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for CancellableIo<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if this.cancel.is_cancelled() {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "client session ended",
            )));
        }
        Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if this.cancel.is_cancelled() {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "client session ended",
            )));
        }
        Pin::new(&mut this.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Wrapper that marks connection activity whenever a body frame is produced.
/// Used for both request uploads and response downloads so an active stream
/// never trips the idle TTL, while an idle keep-alive/h2 connection does.
struct ActivityBody<B> {
    inner: B,
    activity: Arc<Activity>,
}

impl<B> ActivityBody<B> {
    fn new(inner: B, activity: Arc<Activity>) -> Self {
        Self { inner, activity }
    }
}

impl<B: Body + Unpin> Body for ActivityBody<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<BodyFrame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.inner).poll_frame(cx);
        if matches!(&r, Poll::Ready(Some(Ok(_)))) {
            this.activity.touch();
        }
        r
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Serve one browser connection at L7.
pub async fn serve_l7<S>(
    io: S,
    state: Arc<ServerState>,
    entry: RouteEntry,
    sni: Option<String>,
    scheme: &'static str,
    peer_ip: IpAddr,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let pool_max = state.active().pool_max_for(&entry.client_id);
    let max_streams = (pool_max / H2_STREAMS_PER_POOL_SLOT).max(1);
    let activity = Activity::new();
    let st = state.clone();
    let entry = Arc::new(entry);
    let svc_activity = activity.clone();
    let svc = service_fn(move |req| {
        let st = st.clone();
        let sni = sni.clone();
        let entry = entry.clone();
        let act = svc_activity.clone();
        async move {
            let resp = handle_http(req, st, entry, sni, scheme, peer_ip, act).await;
            Ok::<Response<HttpBody>, Infallible>(resp)
        }
    });
    let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    // B2: timers are required for the h1 header timeout and the h2 keep-alive
    // PING; without them hyper either panics (h1 timeout + no timer) or never
    // probes the peer.
    builder
        .http1()
        .timer(TokioTimer::default())
        .header_read_timeout(HEADER_READ_TIMEOUT);
    // B3: HTTP/2 windows/frame/send-buffer tuned for high-RTT, multi-stream
    // L7 responses (ProxyDeck values, see tuning.rs).
    builder
        .http2()
        .timer(TokioTimer::default())
        .keep_alive_interval(H2_KEEP_ALIVE_INTERVAL)
        .max_concurrent_streams(max_streams)
        .initial_stream_window_size(H2_INITIAL_STREAM_WINDOW)
        .initial_connection_window_size(H2_INITIAL_CONNECTION_WINDOW)
        .max_frame_size(H2_MAX_FRAME_SIZE)
        .max_send_buf_size(H2_MAX_SEND_BUF_SIZE);
    let conn = builder.serve_connection_with_upgrades(TokioIo::new(io), svc);
    tokio::pin!(conn);
    match crate::tuning::public_idle_timeout() {
        Some(idle) if !idle.is_zero() => {
            tokio::select! {
                res = &mut conn => {
                    if let Err(e) = res {
                        tracing::debug!(error = %e, "http connection ended");
                    }
                }
                _ = wait_idle(activity, idle) => {
                    tracing::debug!(idle_sec = idle.as_secs(), "public http connection idle, closing");
                }
            }
        }
        _ => {
            if let Err(e) = conn.await {
                tracing::debug!(error = %e, "http connection ended");
            }
        }
    }
}

async fn handle_http(
    mut req: Request<Incoming>,
    state: Arc<ServerState>,
    entry: Arc<RouteEntry>,
    sni: Option<String>,
    scheme: &'static str,
    peer_ip: IpAddr,
    activity: Arc<Activity>,
) -> Response<HttpBody> {
    activity.touch();
    // HeaderValue clones are cheap refcount clones; only convert to a string
    // when a Host value is actually missing (SNI fallback).
    let host_header = req.headers().get(HOST).cloned();
    let original_host = host_header.clone().unwrap_or_else(|| {
        sni.as_deref()
            .and_then(|s| HeaderValue::from_str(s).ok())
            .unwrap_or_else(|| HeaderValue::from_static(""))
    });
    // v3 §2.1: this L7 line splits by `paths`; a path with no match is a 404.
    let path = req.uri().path();
    let Some((upstream, reuse_key)) = entry.upstream_ref(path) else {
        return plain_response(StatusCode::NOT_FOUND, "not found");
    };

    let stats = state.stats.get_or_create(&entry.tunnel);
    stats.requests.fetch_add(1, Ordering::Relaxed);

    let on_upgrade = hyper::upgrade::on(&mut req);
    let (parts, body) = req.into_parts();
    let can_retry =
        (parts.method == Method::GET || parts.method == Method::HEAD) && body.is_end_stream();

    // D3: a small, length-delimited body without `Expect: 100-continue` is
    // read once and sent as a single frame. Chunked / unknown-length / large
    // bodies keep the streaming path, so semantics are unchanged.
    let small_request = parts
        .headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n > 0 && *n <= SMALL_REQUEST_BODY_MAX)
        .filter(|_| !parts.headers.contains_key(TRANSFER_ENCODING))
        .filter(|_| !parts.headers.contains_key(EXPECT));
    let mut body_opt = Some(body);
    let buffered_body: Option<Bytes> = match small_request {
        Some(_) => {
            let incoming = body_opt.take().expect("request body is present");
            match tokio::time::timeout(SMALL_REQUEST_BODY_READ_TIMEOUT, incoming.collect()).await {
                Ok(Ok(collected)) => Some(collected.to_bytes()),
                Ok(Err(_)) => {
                    stats.errors.fetch_add(1, Ordering::Relaxed);
                    return plain_response(StatusCode::BAD_REQUEST, "bad request body");
                }
                Err(_) => {
                    stats.errors.fetch_add(1, Ordering::Relaxed);
                    return plain_response(StatusCode::REQUEST_TIMEOUT, "request body timeout");
                }
            }
        }
        None => None,
    };
    let mut attempt = 0u32;
    let (sender, resp, permit, counters) = loop {
        let tls = entry.outbound_tls().then_some(UpstreamTls {
            verify: entry.tls_verify,
            sni: entry.tls_sni.as_deref(),
        });
        let (mut s, permit, counters) = match checkout(
            &state,
            &entry.client_id,
            &entry.tunnel,
            upstream,
            &reuse_key,
            tls,
        )
        .await
        {
            Ok(v) => v,
            Err(CheckoutError::Offline) => {
                stats.errors.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(tunnel = %entry.tunnel, "no upstream connection");
                return plain_response(StatusCode::BAD_GATEWAY, "tunnel offline");
            }
            Err(CheckoutError::Busy) => {
                stats.busy.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(tunnel = %entry.tunnel, "upstream quota busy");
                return plain_response(StatusCode::SERVICE_UNAVAILABLE, "upstream busy");
            }
            Err(CheckoutError::Tls) => {
                stats.errors.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(tunnel = %entry.tunnel, upstream, "upstream tls failed");
                return plain_response(StatusCode::BAD_GATEWAY, "upstream tls handshake failed");
            }
        };
        let body: HttpBody = match body_opt.take() {
            Some(incoming) => incoming.map_err(|e| -> BoxError { Box::new(e) }).boxed(),
            None => match &buffered_body {
                Some(bytes) => Full::new(bytes.clone())
                    .map_err(|never: Infallible| -> BoxError { match never {} })
                    .boxed(),
                None => empty_body(),
            },
        };
        // Upload frames count as connection activity for the idle TTL.
        let body: HttpBody = ActivityBody::new(body, activity.clone()).boxed();
        let upstream = make_upstream_request(&parts, body, peer_ip, &original_host, scheme);
        let sent = tokio::time::timeout(UPSTREAM_HEADER_TIMEOUT, s.send_request(upstream)).await;
        let result = match sent {
            Ok(r) => r,
            Err(_) => {
                counters.flush(&stats);
                stats.errors.fetch_add(1, Ordering::Relaxed);
                return plain_response(StatusCode::GATEWAY_TIMEOUT, "upstream timeout");
            }
        };
        match result {
            Ok(resp) => break (s, resp, permit, counters),
            Err(e) => {
                tracing::debug!(error = %e, tunnel = %entry.tunnel, attempt, "upstream request failed");
                counters.flush(&stats);
                drop(s);
                drop(permit);
                if attempt == 0 && can_retry {
                    // A pooled connection may have been closed by the backend;
                    // GET/HEAD without a body is safe to replay once.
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
        counters.flush(&stats);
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
            let _ =
                crate::util::copy_bidirectional_cancellable(a, b, CancellationToken::new()).await;
        });
        let mut builder = Response::builder().status(status);
        if let Some(h) = builder.headers_mut() {
            *h = headers;
        }
        return builder.body(empty_body()).unwrap_or_else(|_| {
            plain_response(StatusCode::BAD_GATEWAY, "upgrade response failed")
        });
    }

    let (resp_parts, resp_body) = resp.into_parts();
    let mut builder = Response::builder().status(resp_parts.status);
    if let Some(headers) = builder.headers_mut() {
        let conn_tokens = connection_tokens(&resp_parts.headers);
        for (name, value) in resp_parts.headers.iter() {
            if is_hop_by_hop(name, &conn_tokens) {
                continue;
            }
            headers.append(name.clone(), value.clone());
        }
    }
    activity.touch();
    let pooled = PooledBody {
        inner: resp_body,
        state: state.clone(),
        reuse_key,
        sender: Some(sender),
        finished: false,
        errored: false,
        activity,
        _permit: Some(permit),
        counters,
        stats: stats.clone(),
    };
    builder
        .body(pooled.boxed())
        .unwrap_or_else(|_| plain_response(StatusCode::BAD_GATEWAY, "response build failed"))
}

/// Wrap a stream so the L7 forwarder can consume it without knowing the type.
pub fn boxed_stream(io: PrefixedStream) -> Box<dyn crate::io::Stream> {
    Box::new(io)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NullIo;

    impl AsyncRead for NullIo {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for NullIo {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// Manual microbenchmark: `cargo test --release --lib stats_microbench -- --ignored --nocapture`.
    #[test]
    #[ignore = "manual 16-thread stats overhead microbenchmark"]
    fn stats_microbench() {
        use std::task::Waker;
        const THREADS: usize = 16;
        const N: usize = 2_000_000;
        let run = |enabled: bool| {
            crate::tuning::set_stats_enabled(enabled);
            let start = std::time::Instant::now();
            let mut handles = Vec::new();
            for _ in 0..THREADS {
                handles.push(std::thread::spawn(|| {
                    let stats = Arc::new(TunnelStats::default());
                    let guard = stats.stream_guard();
                    let counters = Arc::new(ConnCounters::default());
                    let mut stream = CountingStream::new(NullIo, stats, guard, counters);
                    let waker = Waker::noop();
                    let mut cx = Context::from_waker(waker);
                    let buf = [0u8; 64 * 1024];
                    for _ in 0..N {
                        let r = Pin::new(std::hint::black_box(&mut stream))
                            .poll_write(&mut cx, std::hint::black_box(&buf[..]));
                        let _ = std::hint::black_box(r);
                    }
                }));
            }
            for h in handles {
                h.join().unwrap();
            }
            start.elapsed()
        };
        let mut on = Vec::new();
        let mut off = Vec::new();
        for i in 0..6 {
            if i % 2 == 0 {
                on.push(run(true));
            } else {
                off.push(run(false));
            }
        }
        crate::tuning::set_stats_enabled(true);
        on.sort();
        off.sort();
        let per = (THREADS * N) as f64;
        println!(
            "stats microbench: {THREADS} threads x {N}: on min={:?} median={:?}; off min={:?} median={:?}",
            on[0], on[on.len() / 2], off[0], off[off.len() / 2],
        );
        println!(
            "  ns/op (min): on={:.1} off={:.1}",
            on[0].as_nanos() as f64 / per,
            off[0].as_nanos() as f64 / per,
        );
    }

    #[test]
    fn hop_by_hop_headers_are_identified() {
        let mut h = HeaderMap::new();
        h.insert(
            hyper::header::CONNECTION,
            HeaderValue::from_static("keep-alive, x-custom"),
        );
        let tokens = connection_tokens(&h);
        assert!(is_hop_by_hop(
            &HeaderName::from_static("connection"),
            &tokens
        ));
        assert!(is_hop_by_hop(
            &HeaderName::from_static("keep-alive"),
            &tokens
        ));
        assert!(is_hop_by_hop(
            &HeaderName::from_static("transfer-encoding"),
            &tokens
        ));
        assert!(is_hop_by_hop(&HeaderName::from_static("upgrade"), &tokens));
        assert!(is_hop_by_hop(&HeaderName::from_static("x-custom"), &tokens));
        assert!(!is_hop_by_hop(
            &HeaderName::from_static("content-length"),
            &tokens
        ));
        assert!(!is_hop_by_hop(
            &HeaderName::from_static("x-forwarded-for"),
            &tokens
        ));
    }
}
