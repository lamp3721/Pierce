//! The single public port: sniff → route → move bytes.
//!
//! The edge never parses HTTP unless the matched tunnel is `mode=http`. For
//! `mode=tcp` the ClientHello is passed through untouched, for `mode=https` it
//! is terminated (ALPN `http/1.1` only) and the plaintext bytes are relayed,
//! and a ClientHello offering ALPN `pierce/1` is a tunnel entry for the client
//! itself (same port, §1 frames inside TLS).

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

pub async fn run_gateway(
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
                        handle_gateway_conn(stream, peer, st).await;
                    });
                }
                Err(e) => {
                    tracing::warn!(error = %e, "gateway accept failed");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
    }
    tracing::debug!("gateway listener stopped");
}

async fn handle_gateway_conn(stream: TcpStream, peer: SocketAddr, state: Arc<ServerState>) {
    let _ = stream.set_nodelay(true);
    crate::util::set_quickack(&stream);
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

async fn handle_tls(mut stream: TcpStream, peer: SocketAddr, state: Arc<ServerState>) {
    let active = state.active();
    let (buf, info) = match sniff::read_client_hello(&mut stream).await {
        Some(v) => v,
        None => return,
    };
    let sni = info.sni.clone().unwrap_or_default();

    // 0. Same-port tunnel entry: ALPN `pierce/1` takes priority over everything.
    if info.wants_tunnel() {
        let Some(pair) = active.certs.tunnel_profile(&sni) else {
            return;
        };
        let public = PrefixedStream::new(buf.freeze(), Box::new(stream));
        if let Some(tls_stream) = tls::accept(public, pair.tunnel).await {
            tracing::debug!(%peer, "tunnel entry via ALPN {ALPN_TUNNEL}");
            let boxed: Box<dyn Stream> = Box::new(tls_stream);
            crate::server::tunnel::serve_tunnel(boxed, peer, state).await;
        }
        return;
    }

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
    let entry = active.routes.lookup(&host, &path).cloned();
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
    let borrowed = match state.acquire_live(client_id, tunnel, mode).await {
        Ok(b) => b,
        Err(e) => {
            stats.errors.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(error = %e, tunnel, "attach failed");
            return Some(public);
        }
    };
    state.maybe_replenish(client_id, false);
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
