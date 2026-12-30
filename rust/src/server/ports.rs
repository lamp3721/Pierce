//! `mode=port`: exclusive public port with 1:1 raw byte forwarding.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::server::gateway::{open_tunnel_io, CountingStream};
use crate::server::ServerState;
use crate::util::copy_bidirectional_cancellable;

pub struct PortListener {
    pub addr: String,
    pub cancel: CancellationToken,
    pub handle: JoinHandle<()>,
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

pub fn spawn_port_listener(
    listener: TcpListener,
    state: Arc<ServerState>,
    tunnel: String,
    client_id: String,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        run(listener, state, tunnel, client_id, cancel).await;
    })
}

async fn run(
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
    let _ = stream.set_nodelay(true);
    crate::util::set_quickack(&stream);
    let stats = state.stats.get_or_create(&tunnel);
    let guard = stats.stream_guard();
    let io = match open_tunnel_io(&state, &client_id, &tunnel, "port").await {
        Ok(io) => io,
        Err(e) => {
            stats.errors.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(error = %e, tunnel = %tunnel, "port attach failed");
            return;
        }
    };
    state.maybe_replenish(&client_id, false);
    let cancel = state
        .registry
        .session_token(&client_id)
        .unwrap_or_default();
    let counted = CountingStream::new(io, stats.clone(), guard);
    let _ = copy_bidirectional_cancellable(stream, counted, cancel).await;
    state.maybe_replenish(&client_id, false);
}
