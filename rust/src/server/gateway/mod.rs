//! Entry listeners: two disjoint protocol boundaries, one per port role.
//!
//! * **Tunnel ports** ([`run_tunnel_entry`]) accept pierce clients only: a
//!   plaintext `0x01` HELLO frame, or a TLS ClientHello that offers ALPN
//!   `pierce/1`. Anything else (normal HTTPS, other first bytes) is dropped
//!   without a response.
//! * **Public ports** ([`run_public_entry`]) accept browsers only: TLS whose
//!   ClientHello does *not* offer `pierce/1` (routed by SNI: tcp passthrough /
//!   https terminate+pass bytes / http terminate+L7 / unknown SNI with the
//!   default cert), or plaintext HTTP routed by `Host`. A TLS ClientHello
//!   offering `pierce/1` is dropped, and `0x01` is treated as invalid HTTP.

pub mod forward;
pub mod sniff;
pub mod tls;

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::BytesMut;
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use crate::io::{PrefixedStream, Stream};
use crate::proto::ALPN_TUNNEL;
use crate::relay::{relay, ByteCounter};
use crate::server::routing::RouteEntry;
use crate::server::ServerState;

/// How long a fresh connection may stay silent before its first byte before we
/// give up on it (keeps idle sockets from pinning a task).
const FIRST_BYTE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Per-connection "last real activity" clock used by the C2 idle permit TTL.
///
/// L7 requests/response bodies touch it; raw relays touch it per moved chunk.
/// h2 keep-alive PINGs do not touch it, so an idle h2 connection is still
/// reclaimed after the idle timeout.
#[derive(Debug)]
pub(crate) struct Activity {
    base: tokio::time::Instant,
    last_ms: AtomicU64,
}

impl Activity {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            base: tokio::time::Instant::now(),
            last_ms: AtomicU64::new(0),
        })
    }

    pub(crate) fn touch(&self) {
        let ms = self.base.elapsed().as_millis().min(u64::MAX as u128) as u64;
        self.last_ms.store(ms, Ordering::Relaxed);
    }

    pub(crate) fn elapsed(&self) -> Duration {
        let now = self.base.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let last = self.last_ms.load(Ordering::Relaxed);
        Duration::from_millis(now.saturating_sub(last))
    }
}

/// Sleep until `activity` has been quiet for `idle`. Recomputes the remaining
/// time after each wake, so it wakes at most once per idle window rather than
/// per byte.
pub(crate) async fn wait_idle(activity: Arc<Activity>, idle: Duration) {
    loop {
        let elapsed = activity.elapsed();
        if elapsed >= idle {
            return;
        }
        tokio::time::sleep(idle - elapsed).await;
    }
}

/// Byte counter wrapper that also marks the connection active (C2 raw relay).
struct IdleCounter {
    inner: Arc<crate::server::stats::TunnelStats>,
    activity: Arc<Activity>,
}

impl ByteCounter for IdleCounter {
    fn add_rx(&self, n: u64) {
        self.inner.add_rx(n);
        if n > 0 {
            self.activity.touch();
        }
    }

    fn add_tx(&self, n: u64) {
        self.inner.add_tx(n);
        if n > 0 {
            self.activity.touch();
        }
    }

    fn add_path(&self, splice: bool) {
        self.inner.add_path(splice);
    }
}

/// Accept loop for one tunnel-only entry address.
pub async fn run_tunnel_entry(
    listener: TcpListener,
    state: Arc<ServerState>,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            res = listener.accept() => match res {
                Ok((stream, peer)) => {
                    let st = state.clone();
                    tokio::spawn(async move {
                        handle_tunnel_entry_conn(stream, peer, st).await;
                    });
                }
                Err(e) => {
                    tracing::warn!(error = %e, "tunnel entry accept failed");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
    }
    tracing::debug!("tunnel entry listener stopped");
}

/// Accept loop for one public-only entry address.
///
/// C2: the downstream connection budget is acquired *before* `accept` so a
/// saturated server leaves excess connections in the kernel backlog. If no
/// permit can be obtained, the accepted connection is closed immediately and
/// counted in `stats.rejected` (no task/FD is kept). The permit travels with
/// the handler task and is released when the connection ends or is reaped for
/// being idle.
pub async fn run_public_entry(
    listener: TcpListener,
    state: Arc<ServerState>,
    cancel: CancellationToken,
) {
    loop {
        let permit = state.public_conns.clone().try_acquire_owned().ok();
        tokio::select! {
            _ = cancel.cancelled() => break,
            res = listener.accept() => match res {
                Ok((stream, peer)) => {
                    // If no permit was available before accept, re-check once:
                    // a connection may have finished while we waited.
                    let permit = match permit {
                        Some(p) => Some(p),
                        None => state.public_conns.clone().try_acquire_owned().ok(),
                    };
                    match permit {
                        Some(permit) => {
                            let st = state.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                handle_public_entry_conn(stream, peer, st).await;
                            });
                        }
                        None => {
                            state.public_rejected.fetch_add(1, Ordering::Relaxed);
                            tracing::debug!(
                                %peer,
                                "public connection rejected: max_public_conns exhausted"
                            );
                            drop(stream);
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "public entry accept failed");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
    }
    tracing::debug!("public entry listener stopped");
}

async fn peek_first_byte(stream: &TcpStream) -> Option<u8> {
    let mut first = [0u8; 1];
    match tokio::time::timeout(FIRST_BYTE_TIMEOUT, stream.peek(&mut first)).await {
        Ok(Ok(1)) => Some(first[0]),
        _ => None,
    }
}

/// Tunnel port: `0x01` plaintext tunnel frames, or `0x16` TLS that must offer
/// ALPN `pierce/1`. Everything else is disconnected.
pub async fn handle_tunnel_entry_conn(
    stream: TcpStream,
    peer: SocketAddr,
    state: Arc<ServerState>,
) {
    crate::util::tune_tcp(&stream);
    let Some(first) = peek_first_byte(&stream).await else {
        return;
    };
    match first {
        // Frame type 0x01 = HELLO: plaintext tunnel protocol.
        0x01 => crate::server::tunnel::serve_tunnel(Box::new(stream), peer, state).await,
        0x16 => handle_tunnel_tls(stream, peer, state).await,
        _ => {
            tracing::debug!(%peer, first, "tunnel entry dropped non-tunnel first byte");
        }
    }
}

/// Tunnel-port TLS: only a ClientHello offering ALPN `pierce/1` may enter the
/// tunnel. Normal HTTPS is disconnected without a handshake or HTTP reply.
async fn handle_tunnel_tls(mut stream: TcpStream, peer: SocketAddr, state: Arc<ServerState>) {
    let active = state.active();
    let (buf, info) = match sniff::read_client_hello(&mut stream).await {
        Some(v) => v,
        None => return,
    };
    if !info.wants_tunnel() {
        tracing::debug!(%peer, "tunnel entry rejected TLS without ALPN {ALPN_TUNNEL}");
        return;
    }
    let sni = info.sni.clone().unwrap_or_default();
    let Some(pair) = active.certs.tunnel_profile(&sni) else {
        return;
    };
    let public = PrefixedStream::new(buf.freeze(), Box::new(stream));
    if let Some(tls_stream) = tls::accept(public, pair.tunnel).await {
        tracing::debug!(%peer, "tunnel entry via ALPN {ALPN_TUNNEL}");
        let boxed: Box<dyn Stream> = Box::new(tls_stream);
        crate::server::tunnel::serve_tunnel(boxed, peer, state).await;
    }
}

/// Public port: `0x16` TLS (never `pierce/1`), anything else plaintext HTTP.
/// `0x01` tunnel frames are handled as malformed HTTP (400) and never reach
/// the tunnel protocol.
pub async fn handle_public_entry_conn(
    stream: TcpStream,
    peer: SocketAddr,
    state: Arc<ServerState>,
) {
    crate::util::tune_tcp(&stream);
    let Some(first) = peek_first_byte(&stream).await else {
        return;
    };
    if first == 0x16 {
        handle_public_tls(stream, peer, state).await;
    } else if first.is_ascii_alphabetic() {
        handle_plain(stream, peer, state).await;
    } else {
        // A tunnel frame (`0x01`) or any non-HTTP start: reject as bad HTTP.
        let mut stream = stream;
        sniff::write_simple_response(&mut stream, "400 Bad Request", "bad request\n").await;
    }
}

/// Public-port TLS: a ClientHello offering ALPN `pierce/1` is dropped (public
/// ports are browser-only); otherwise route by SNI across the four cases.
async fn handle_public_tls(mut stream: TcpStream, peer: SocketAddr, state: Arc<ServerState>) {
    let active = state.active();
    let (buf, info) = match sniff::read_client_hello(&mut stream).await {
        Some(v) => v,
        None => return,
    };
    if info.wants_tunnel() {
        tracing::debug!(%peer, "public entry rejected ALPN {ALPN_TUNNEL}");
        return;
    }
    let sni = info.sni.clone().unwrap_or_default();

    let public = PrefixedStream::new(buf.freeze(), Box::new(stream));

    // TLS side of this host (spec v3 §3): backend=tls passes the ClientHello
    // through; backend=plain terminates with that domain's managed certificate
    // (L7 only when the line splits by path).
    if let Some(entry) = active.routes.lookup_tls(&sni) {
        if entry.tls_unavailable {
            // The site declares an https side but it cannot be served (e.g.
            // cert_missing). Fail closed: never fall back to `default_cert` +
            // Host plaintext routing, which would serve the wrong content.
            tracing::debug!(sni = %sni, tunnel = %entry.tunnel, "declared https side unavailable, dropping");
            return;
        }
        if entry.backend_tls() {
            passthrough(public, entry, state, false).await;
            return;
        }
        let pair = active.certs.managed_for(&sni).or_else(|| {
            // Legacy v2 lines tolerated the default certificate; v3 native
            // lines require a managed one.
            if entry.legacy {
                active.certs.default_config()
            } else {
                None
            }
        });
        let Some(pair) = pair else {
            tracing::debug!(sni = %sni, "no managed certificate for site TLS side, dropping");
            return;
        };
        if entry.has_paths() {
            if let Some(tls_stream) = tls::accept(public, pair.l7).await {
                forward::serve_l7(tls_stream, state, entry, Some(sni), "https", peer.ip()).await;
            }
        } else if let Some(tls_stream) = tls::accept(public, pair.h1).await {
            passthrough(
                PrefixedStream::boxed(Box::new(tls_stream)),
                entry,
                state,
                true,
            )
            .await;
        }
        return;
    }

    // No TLS side for this SNI: terminate with the domain's managed certificate
    // (or the default one) and route the decrypted request by `Host`, which is
    // how an http-only site is reached over TLS (spec v3 §3).
    let Some(pair) = active
        .certs
        .managed_for(&sni)
        .or_else(|| active.certs.default_config())
    else {
        tracing::debug!(sni = %sni, "no certificate for TLS entry, dropping");
        return;
    };
    let Some(tls_stream) = tls::accept(public, pair.h1).await else {
        return;
    };
    let sni_opt = if sni.is_empty() { None } else { Some(sni) };
    dispatch(Box::new(tls_stream), sni_opt, "https", peer.ip(), state).await;
}

async fn handle_plain(stream: TcpStream, peer: SocketAddr, state: Arc<ServerState>) {
    dispatch(Box::new(stream), None, "http", peer.ip(), state).await;
}

/// Route one HTTP request by its `Host` header: sniff the head, look up the
/// route and forward at L7 (`mode=http`), relay raw bytes (`mode=https`/`tcp`)
/// or answer 404.
///
/// Both ways of arriving at an HTTP request use this: a plaintext one on the
/// gateway port (`handle_plain`) and one decrypted with the default cert after
/// TLS termination (`handle_tls` unknown-SNI branch).
async fn dispatch(
    mut io: Box<dyn Stream>,
    sni: Option<String>,
    tls_scheme: &'static str,
    peer_ip: IpAddr,
    state: Arc<ServerState>,
) {
    let active = state.active();
    let mut buf = BytesMut::with_capacity(4096);
    if sniff::read_http_head(&mut io, &mut buf, sniff::SNIFF_TIMEOUT)
        .await
        .is_none()
    {
        return;
    }
    let host = sniff::parse_host_header(&buf).unwrap_or_default();
    let path = sniff::parse_request_path(&buf).unwrap_or_else(|| "/".to_string());
    let head_only = sniff::parse_request_method(&buf)
        .map(|m| m.eq_ignore_ascii_case("HEAD"))
        .unwrap_or(false);
    // Plaintext HTTP only serves the `side=http` line; an https-only host (or
    // an unmatched path) is a 404 — never a fallback to a TLS-passthrough line.
    let route = active.routes.lookup_plain(&host, &path);
    let public = PrefixedStream::new(buf.freeze(), io);
    match route {
        Some(r) if r.entry.has_paths() || r.entry.outbound_tls() => {
            forward::serve_l7(public, state, r.entry, sni, tls_scheme, peer_ip).await
        }
        Some(r) => passthrough(public, r.entry, state, true).await,
        None => {
            let mut public = public;
            let target = match (host.trim().is_empty(), sni.as_deref()) {
                (false, Some(s)) if !s.is_empty() && !host.eq_ignore_ascii_case(s) => {
                    format!("{host}（SNI: {s}）")
                }
                (false, _) => host.clone(),
                (true, Some(s)) => s.to_string(),
                (true, None) => String::new(),
            };
            sniff::write_404(&mut public, &target, head_only).await;
        }
    }
}

/// Borrow a work connection for `tunnel` and move bytes until either side
/// closes or `cancel` fires. No HTTP parsing, no rewriting, no idle timeout.
///
/// Shared by `mode=https` / `mode=tcp` passthrough and the exclusive
/// `mode=port` listener, which differ only in how they fail: when the attach
/// fails the error counter is bumped and the untouched `public` stream is
/// handed back so the caller can answer in its own dialect (HTTP 502 on the
/// gateway, plain close on a port listener).
pub(crate) async fn serve_raw(
    state: &Arc<ServerState>,
    client_id: &str,
    tunnel: &str,
    mode: &str,
    public: PrefixedStream,
    idle: Option<Duration>,
) -> Option<PrefixedStream> {
    let stats = state.stats.get_or_create(tunnel);
    let _guard = stats.stream_guard();
    let borrowed = match state.acquire_live(client_id, tunnel, mode, "", None).await {
        Ok(b) => b,
        Err(e) => {
            stats.errors.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(error = %e, tunnel, "attach failed");
            return Some(public);
        }
    };
    // Bound-direct clients cannot observe `Take` (no frames), so tell them
    // right away that a ready connection left the pool.
    state.maybe_replenish(client_id, true);
    let crate::server::pool::Borrowed { io, lease, cancel } = borrowed;
    let result = match idle {
        Some(idle) if !idle.is_zero() => {
            let activity = Activity::new();
            let counter: Arc<dyn ByteCounter> = Arc::new(IdleCounter {
                inner: stats.clone(),
                activity: activity.clone(),
            });
            // Child token: cancelling it aborts this relay only, and lets the
            // relay run its cleanup path (copy/splice tasks are aborted there).
            let relay_cancel = cancel.child_token();
            let relay_fut = relay(public, io, relay_cancel.clone(), counter);
            tokio::pin!(relay_fut);
            let mut idle_fired = false;
            loop {
                tokio::select! {
                    r = &mut relay_fut => break r,
                    _ = wait_idle(activity.clone(), idle), if !idle_fired => {
                        tracing::debug!(tunnel, idle_sec = idle.as_secs(), "public relay idle, closing");
                        relay_cancel.cancel();
                        idle_fired = true;
                    }
                }
            }
        }
        _ => relay(public, io, cancel, stats.clone()).await,
    };
    if let Err(e) = result {
        tracing::debug!(error = %e, tunnel, "passthrough ended");
    }
    drop(lease);
    state.maybe_replenish(client_id, false);
    None
}

/// `mode=https` / `mode=tcp`: one browser connection borrows one work connection
/// and the bytes flow untouched in both directions. `requests` stays 0.
async fn passthrough(
    public: PrefixedStream,
    entry: RouteEntry,
    state: Arc<ServerState>,
    http_fallback: bool,
) {
    if let Some(mut leftover) = serve_raw(
        &state,
        &entry.client_id,
        &entry.tunnel,
        "site",
        public,
        crate::tuning::public_idle_timeout(),
    )
    .await
    {
        if http_fallback {
            // §10 ruling 8: a failed attach maps to HTTP 502.
            sniff::write_simple_response(&mut leftover, "502 Bad Gateway", "bad gateway\n").await;
        }
    }
}
