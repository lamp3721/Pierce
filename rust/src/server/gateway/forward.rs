//! `mode=http`: terminate HTTP at the edge (h1 keep-alive or h2) and forward
//! each request as HTTP/1.1 over a borrowed work connection.
//!
//! The upstream connection is kept alive across requests and parked in the
//! pool's reuse state, so a page of requests costs one backend TCP connection.

use std::convert::Infallible;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::{Body, Frame as BodyFrame, Incoming, SizeHint};
use hyper::client::conn::http1;
use hyper::header::{HeaderMap, HeaderName, HeaderValue, HOST};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, Version};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::sync::CancellationToken;

use crate::io::PrefixedStream;
use crate::server::routing::RouteEntry;
use crate::server::stats::{StreamGuard, TunnelStats};
use crate::server::ServerState;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub type HttpBody = BoxBody<Bytes, BoxError>;
/// Upstream HTTP/1.1 connection handle kept in the pool's reuse state.
pub type HttpSender = http1::SendRequest<HttpBody>;

/// §10 ruling 5: an upstream that sends no response head within 60s is dead.
const UPSTREAM_HEADER_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a request waits for a fresh work connection during a burst.
const ATTACH_WAIT: Duration = Duration::from_secs(2);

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

/// Response body that returns the upstream connection to the reuse pool once
/// it has been read completely (and drops it otherwise: a half-read body would
/// desynchronise the next request on that connection).
struct PooledBody {
    inner: Incoming,
    state: Arc<ServerState>,
    /// Reuse-pool key: tunnel + upstream (keep-alive is per upstream).
    reuse_key: String,
    sender: Option<HttpSender>,
    finished: bool,
    errored: bool,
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
                let active = self.state.active();
                self.state.pool.put_reuse(
                    &self.reuse_key,
                    sender,
                    active.http_idle_per_tunnel as usize,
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
    host: &str,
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

/// Borrow an upstream HTTP/1.1 connection: reuse a parked one when possible,
/// otherwise take a work connection from the pool and handshake on it.
async fn checkout(
    state: &Arc<ServerState>,
    client_id: &str,
    tunnel: &str,
    upstream: &str,
) -> Option<HttpSender> {
    let stats = state.stats.get_or_create(tunnel);
    // Keep-alive connections are tied to one upstream: `/api` and `/` must
    // never share a parked connection.
    let reuse_key = format!("{tunnel}\u{0}{upstream}");
    if let Some(sender) = state.pool.take_reuse(&reuse_key) {
        stats.reuse_hits.fetch_add(1, Ordering::Relaxed);
        return Some(sender);
    }
    // During a burst the client may still be refilling its pool: wait briefly
    // and nudge it with NEED_WORK instead of failing the request.
    let deadline = tokio::time::Instant::now() + ATTACH_WAIT;
    let wait_started = tokio::time::Instant::now();
    let borrowed = loop {
        match state
            .pool
            .borrow(client_id, tunnel, "http", "", Some(upstream))
            .await
        {
            Ok(b) => {
                if wait_started.elapsed() > Duration::from_millis(1) {
                    state
                        .pool
                        .note_borrow_wait(client_id, wait_started.elapsed().as_micros() as u64);
                } else {
                    state.pool.note_borrow_hit(client_id);
                }
                break b;
            }
            Err(e) => {
                if tokio::time::Instant::now() >= deadline {
                    state
                        .pool
                        .note_borrow_wait(client_id, wait_started.elapsed().as_micros() as u64);
                    state.pool.note_borrow_timeout(client_id);
                    tracing::debug!(error = %e, tunnel, "no work connection");
                    return None;
                }
                state.maybe_replenish(client_id, true);
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        }
    };
    stats.reuse_misses.fetch_add(1, Ordering::Relaxed);
    // Bound-direct clients cannot observe `Take`; ask for a replacement now.
    state.maybe_replenish(client_id, true);
    let guard = stats.stream_guard();
    let counted = CountingStream::new(borrowed.io, stats.clone(), guard);
    // `borrowed.cancel` fires when the client's control connection dies; the
    // io wrapper watches it, so the pooled sender dies with the session too.
    let io = CancellableIo {
        inner: counted,
        cancel: borrowed.cancel,
    };
    let (sender, conn) = http1::handshake(TokioIo::new(io)).await.ok()?;
    tokio::spawn(async move {
        if let Err(e) = conn.with_upgrades().await {
            tracing::debug!(error = %e, "upstream http/1.1 connection closed");
        }
    });
    Some(sender)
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

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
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
    let st = state.clone();
    let entry = Arc::new(entry);
    let svc = service_fn(move |req| {
        let st = st.clone();
        let sni = sni.clone();
        let entry = entry.clone();
        async move {
            let resp = handle_http(req, st, entry, sni, scheme, peer_ip).await;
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

async fn handle_http(
    mut req: Request<Incoming>,
    state: Arc<ServerState>,
    entry: Arc<RouteEntry>,
    sni: Option<String>,
    scheme: &'static str,
    peer_ip: IpAddr,
) -> Response<HttpBody> {
    let host_header = req
        .headers()
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let route_host = host_header
        .clone()
        .or_else(|| sni.clone())
        .unwrap_or_default();
    let path = req.uri().path().to_string();
    // v3 §2.1: this L7 line splits by `paths`; a path with no match is a 404.
    let Some(upstream) = entry.upstream_for(&path) else {
        return plain_response(StatusCode::NOT_FOUND, "not found");
    };

    let stats = state.stats.get_or_create(&entry.tunnel);
    stats.requests.fetch_add(1, Ordering::Relaxed);

    let on_upgrade = hyper::upgrade::on(&mut req);
    let (parts, body) = req.into_parts();
    let can_retry =
        (parts.method == Method::GET || parts.method == Method::HEAD) && body.is_end_stream();
    let original_host = host_header.clone().unwrap_or_else(|| route_host.clone());

    let mut body_opt = Some(body);
    let mut attempt = 0u32;
    let (sender, resp) = loop {
        let mut s = match checkout(&state, &entry.client_id, &entry.tunnel, &upstream).await {
            Some(s) => s,
            None => {
                stats.errors.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(tunnel = %entry.tunnel, "no upstream connection");
                return plain_response(StatusCode::BAD_GATEWAY, "tunnel offline");
            }
        };
        let body: HttpBody = match body_opt.take() {
            Some(incoming) => incoming.map_err(|e| -> BoxError { Box::new(e) }).boxed(),
            None => empty_body(),
        };
        let upstream = make_upstream_request(&parts, body, peer_ip, &original_host, scheme);
        let sent = tokio::time::timeout(UPSTREAM_HEADER_TIMEOUT, s.send_request(upstream)).await;
        let result = match sent {
            Ok(r) => r,
            Err(_) => {
                stats.errors.fetch_add(1, Ordering::Relaxed);
                return plain_response(StatusCode::GATEWAY_TIMEOUT, "upstream timeout");
            }
        };
        match result {
            Ok(resp) => break (s, resp),
            Err(e) => {
                tracing::debug!(error = %e, tunnel = %entry.tunnel, attempt, "upstream request failed");
                drop(s);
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
    let pooled = PooledBody {
        inner: resp_body,
        state: state.clone(),
        reuse_key: format!("{}\u{0}{}", entry.tunnel, upstream),
        sender: Some(sender),
        finished: false,
        errored: false,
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
