//! Shared TLS helpers: process-wide crypto provider, no-verify client verifier
//! and the per-connection rustls send-buffer limit.
//!
//! This module is the neutral dependency for both the data plane (`server`) and
//! the application layer (`client` / `client_update`), so clients never depend
//! on server modules.

use std::sync::Arc;

/// rustls send-buffer limit per connection (ProxyDeck `TLS_BUF_LIMIT`).
///
/// rustls defaults to 64 KiB: a bulk TLS write becomes one syscall per 64 KiB
/// and then waits for the socket to drain (throughput capped at 64 KiB / RTT).
/// 512 KiB lets one pump batch several TLS records before the syscall.
/// rustls 0.23 exposes the limit on `ConnectionCommon`, so the handshake
/// helpers apply it via `accept_with` / `connect_with`, not on the config.
pub const TLS_BUF_LIMIT: usize = 512 * 1024;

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
