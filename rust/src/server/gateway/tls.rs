//! TLS at the Server entry: pick the certificate/ALPN profile for a ClientHello and
//! perform the handshake.
//!
//! Three ALPN profiles exist (preference `pierce/1` > `h2` > `http/1.1`):
//! * `pierce/1` — the connection becomes a tunnel entry (§1 frames inside TLS),
//! * `h2` + `http/1.1` — `mode=http`: the Server parses HTTP,
//! * `http/1.1` only — `mode=https` / `default_cert`: bytes are passed through.

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};

use crate::server::tls::{CertPair, TLS_BUF_LIMIT};

/// Handshake timeout (§10 ruling 5).
const TLS_TIMEOUT: Duration = Duration::from_secs(10);

/// Run the server side of a TLS handshake with a fixed profile.
pub async fn accept<S: AsyncRead + AsyncWrite + Unpin>(
    io: S,
    cfg: Arc<rustls::ServerConfig>,
) -> Option<tokio_rustls::server::TlsStream<S>> {
    let acceptor = tokio_rustls::TlsAcceptor::from(cfg);
    // `accept_with` configures the ServerConnection before the handshake; this
    // is where rustls 0.23 accepts a send-buffer limit.
    let accept = acceptor.accept_with(io, |conn| conn.set_buffer_limit(Some(TLS_BUF_LIMIT)));
    match tokio::time::timeout(TLS_TIMEOUT, accept).await {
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

/// Which profile to use for a ClientHello that asked for `pierce/1`.
pub fn tunnel_profile(pair: &CertPair) -> Arc<rustls::ServerConfig> {
    pair.tunnel.clone()
}

/// ALPN preference order used when the client offers several protocols.
pub const ALPN_PREFERENCE: [&str; 3] = ["pierce/1", "h2", "http/1.1"];
