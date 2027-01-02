//! TLS for the tunnel transport entry (ALPN `pierce/1`) and shared crypto
//! setup.
//!
//! Business traffic is never terminated here: public TLS is SNI passthrough
//! and carries the intranet service's own certificate untouched.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::ServerConfig as TlsServerConfig;
use tokio::io::{AsyncRead, AsyncWrite};

pub use crate::tuning::TLS_BUF_LIMIT;

/// Handshake timeout for the tunnel transport TLS entry (§10 ruling 5).
const TLS_TIMEOUT: Duration = Duration::from_secs(10);

/// Install the process-wide crypto provider exactly once.
///
/// `ring` is deprecated upstream in favour of `aws-lc-rs`, but ring keeps the
/// dependency tree small (no C/asm build) and is the provider this crate ships.
#[allow(deprecated)]
pub fn init_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Self-signed server config for the tunnel transport entry: only ALPN
/// `pierce/1` is accepted, and clients verify it via `ca_file` or the
/// no-CA compatibility path.
#[allow(deprecated)] // `ServerConfig::builder()` resolves the installed provider
pub fn tunnel_server_config() -> Result<Arc<TlsServerConfig>> {
    init_crypto_provider();
    let ck = rcgen::generate_simple_self_signed(vec![
        "pierce.local".to_string(),
        "localhost".to_string(),
    ])
    .map_err(|e| anyhow!("generate self-signed certificate: {e}"))?;
    let der = ck.cert.der().to_vec();
    let fingerprint = ring::digest::digest(&ring::digest::SHA256, &der);
    let hex: String = fingerprint
        .as_ref()
        .iter()
        .fold(String::new(), |mut acc, b| {
            acc.push_str(&format!("{b:02x}"));
            acc
        });
    tracing::info!(fingerprint = %hex, "generated self-signed tunnel transport certificate");
    let key = PrivateKeyDer::try_from(ck.key_pair.serialize_der())
        .map_err(|e| anyhow!("self-signed key: {e}"))?;
    let certs = vec![CertificateDer::from(der)];
    let mut cfg = TlsServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("self-signed cert rejected")?;
    cfg.session_storage = rustls::server::ServerSessionMemoryCache::new(256);
    if let Ok(t) = rustls::crypto::ring::Ticketer::new() {
        cfg.ticketer = t;
    }
    cfg.alpn_protocols = vec![crate::proto::ALPN_TUNNEL.as_bytes().to_vec()];
    Ok(Arc::new(cfg))
}

/// Run the server side of the tunnel transport TLS handshake.
pub async fn accept_tunnel<S: AsyncRead + AsyncWrite + Unpin>(
    io: S,
    cfg: Arc<TlsServerConfig>,
) -> Option<tokio_rustls::server::TlsStream<S>> {
    let acceptor = tokio_rustls::TlsAcceptor::from(cfg);
    // `accept_with` configures the ServerConnection before the handshake; this
    // is where rustls 0.23 accepts a send-buffer limit.
    let accept = acceptor.accept_with(io, |conn| conn.set_buffer_limit(Some(TLS_BUF_LIMIT)));
    match tokio::time::timeout(TLS_TIMEOUT, accept).await {
        Ok(Ok(t)) => Some(t),
        Ok(Err(e)) => {
            tracing::debug!(error = %e, "tunnel tls handshake failed");
            None
        }
        Err(_) => {
            tracing::debug!("tunnel tls handshake timed out");
            None
        }
    }
}

/// Accepts any server certificate (used by tunnel clients without `ca_file`).
#[derive(Debug)]
pub(crate) struct NoVerifier {
    provider: Arc<rustls::crypto::CryptoProvider>,
}

#[allow(deprecated)] // ring provider, see `init_crypto_provider`
impl NoVerifier {
    pub(crate) fn new() -> NoVerifier {
        NoVerifier {
            provider: Arc::new(rustls::crypto::ring::default_provider()),
        }
    }
}

impl rustls::client::danger::ServerCertVerifier for NoVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}
