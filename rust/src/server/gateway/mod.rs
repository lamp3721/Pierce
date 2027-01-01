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
use std::sync::atomic::Ordering;
use std::sync::Arc;

use bytes::BytesMut;
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use crate::io::{PrefixedStream, Stream};
use crate::proto::ALPN_TUNNEL;
use crate::relay::relay;
use crate::server::routing::RouteEntry;
use crate::server::ServerState;

/// How long a fresh connection may stay silent before its first byte before we
/// give up on it (keeps idle sockets from pinning a task).
const FIRST_BYTE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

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
pub async fn run_public_entry(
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
                        handle_public_entry_conn(stream, peer, st).await;
                    });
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

    let entries = active.routes.entries_for_host(&sni);
    let tcp_entry = entries.iter().find(|e| e.is_tcp()).map(|e| (*e).clone());
    let https_entry = entries
        .iter()
        .find(|e| !e.is_tcp() && !e.is_http())
        .map(|e| (*e).clone());
    let http_entry = entries.iter().find(|e| e.is_http()).map(|e| (*e).clone());
    let public = PrefixedStream::new(buf.freeze(), Box::new(stream));

    // 1. mode=tcp: never terminate, pass the ClientHello through untouched.
    if let Some(entry) = tcp_entry {
        passthrough(public, entry, state, false).await;
        return;
    }

    // 2. mode=https: terminate (ALPN http/1.1 only) then relay bytes.
    if let Some(entry) = https_entry {
        let Some(pair) = active.certs.for_domain(&sni) else {
            tracing::debug!(sni = %sni, "no certificate for https tunnel, dropping");
            return;
        };
        if let Some(tls_stream) = tls::accept(public, pair.h1).await {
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

    // 3. mode=http: terminate with h2/h1 and forward at L7.
    if let Some(_entry) = http_entry {
        let Some(pair) = active.certs.for_domain(&sni) else {
            tracing::debug!(sni = %sni, "no certificate for http tunnel, dropping");
            return;
        };
        if let Some(tls_stream) = tls::accept(public, pair.l7).await {
            forward::serve_l7(tls_stream, state, Some(sni), "https", peer.ip()).await;
        }
        return;
    }

    // 4. Unknown SNI: default cert (h1 only), then route by the Host header.
    let Some(pair) = active.certs.default_config() else {
        tracing::debug!(sni = %sni, "unknown SNI and no default_cert, dropping");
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
    // Plaintext HTTP: prefer a non-`tcp` tunnel for this host (the same domain
    // may also have a tcp tunnel for TLS passthrough on 443).
    let entry = active.routes.lookup_plain(&host, &path).cloned();
    let public = PrefixedStream::new(buf.freeze(), io);
    match entry {
        Some(e) if e.is_http() => forward::serve_l7(public, state, sni, tls_scheme, peer_ip).await,
        Some(e) => passthrough(public, e, state, true).await,
        None => {
            let mut public = public;
            sniff::write_404(&mut public).await;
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
) -> Option<PrefixedStream> {
    let stats = state.stats.get_or_create(tunnel);
    let _guard = stats.stream_guard();
    let borrowed = match state.acquire_live(client_id, tunnel, mode, "").await {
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
    if let Err(e) = relay(public, io, cancel, stats.clone()).await {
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
    if let Some(mut leftover) =
        serve_raw(&state, &entry.client_id, &entry.tunnel, &entry.mode, public).await
    {
        if http_fallback {
            // §10 ruling 8: a failed attach maps to HTTP 502.
            sniff::write_simple_response(&mut leftover, "502 Bad Gateway", "bad gateway\n").await;
        }
    }
}
