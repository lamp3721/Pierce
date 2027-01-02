//! Certificate store: one `rustls::ServerConfig` per configured domain.

use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::sync::{Arc, OnceLock};

use anyhow::{anyhow, Context, Result};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::ServerConfig as TlsServerConfig;

use crate::config::{CertFiles, ServerConfig};
use crate::server::routing::normalize_host;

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

fn load_certs(path: &str) -> Result<Vec<CertificateDer<'static>>> {
    let f = File::open(path).with_context(|| format!("open cert file {path}"))?;
    let mut rd = BufReader::new(f);
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut rd)
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("parse cert file {path}"))?;
    if certs.is_empty() {
        return Err(anyhow!("no certificates found in {path}"));
    }
    Ok(certs)
}

fn load_key(path: &str) -> Result<PrivateKeyDer<'static>> {
    let f = File::open(path).with_context(|| format!("open key file {path}"))?;
    let mut rd = BufReader::new(f);
    rustls_pemfile::private_key(&mut rd)
        .with_context(|| format!("parse key file {path}"))?
        .ok_or_else(|| anyhow!("no private key found in {path}"))
}

pub use crate::tuning::TLS_BUF_LIMIT;

#[allow(deprecated)] // `ServerConfig::builder()` resolves the installed provider
fn build_base(cert_file: &str, key_file: &str) -> Result<TlsServerConfig> {
    init_crypto_provider();
    let certs = load_certs(cert_file)?;
    let key = load_key(key_file)?;
    let mut cfg = TlsServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .with_context(|| format!("invalid cert/key pair {cert_file} / {key_file}"))?;
    // Session resumption: TLS1.2 session ids + TLS1.3 tickets.
    cfg.session_storage = rustls::server::ServerSessionMemoryCache::new(256);
    match rustls::crypto::ring::Ticketer::new() {
        Ok(t) => cfg.ticketer = t,
        Err(e) => {
            tracing::warn!(error = %e, "tls ticketer unavailable, TLS1.3 resumption disabled")
        }
    }
    Ok(cfg)
}

/// One certificate, three ALPN profiles:
/// * `l7` advertises `h2` + `http/1.1` (used by `mode=http`, where the Server
///   parses HTTP and can speak h2 to the browser).
/// * `h1` advertises only `http/1.1` (used by `mode=https` / default cert,
///   where the decrypted bytes are passed through verbatim to the backend).
/// * `tunnel` advertises only `pierce/1`: the connection is a tunnel entry and
///   speaks the §1 frame protocol inside TLS.
#[derive(Clone)]
pub struct CertPair {
    pub l7: Arc<TlsServerConfig>,
    pub h1: Arc<TlsServerConfig>,
    pub tunnel: Arc<TlsServerConfig>,
}

fn profiles(base: TlsServerConfig) -> CertPair {
    let mut l7 = base.clone();
    l7.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let mut h1 = base.clone();
    h1.alpn_protocols = vec![b"http/1.1".to_vec()];
    let mut tunnel = base;
    tunnel.alpn_protocols = vec![crate::proto::ALPN_TUNNEL.as_bytes().to_vec()];
    CertPair {
        l7: Arc::new(l7),
        h1: Arc::new(h1),
        tunnel: Arc::new(tunnel),
    }
}

fn build_config(cert_file: &str, key_file: &str) -> Result<CertPair> {
    Ok(profiles(build_base(cert_file, key_file)?))
}

/// Self-signed fallback so a fresh install can serve the ALPN `pierce/1` tunnel
/// entry (and default-cert TLS) without any certificate on disk (§2).
#[allow(deprecated)] // see `init_crypto_provider`
fn self_signed() -> Result<CertPair> {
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
    tracing::info!(fingerprint = %hex, "generated self-signed certificate (no default_cert configured)");
    let key = PrivateKeyDer::try_from(ck.key_pair.serialize_der())
        .map_err(|e| anyhow!("self-signed key: {e}"))?;
    let certs = vec![CertificateDer::from(der)];
    let mut base = TlsServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("self-signed cert rejected")?;
    base.session_storage = rustls::server::ServerSessionMemoryCache::new(256);
    if let Ok(t) = rustls::crypto::ring::Ticketer::new() {
        base.ticketer = t;
    }
    Ok(profiles(base))
}

/// Client config for `side=http backend=tls` upstream connections.
///
/// Trust anchors are the bundled Mozilla set (`webpki-roots`) so the server
/// needs no OS trust-store integration; `verify=false` accepts any certificate
/// (self-signed labs). Cached for the two modes: per-connection setup is just
/// a `TlsConnector::from` clone.
pub fn upstream_client_config(verify: bool) -> Arc<rustls::ClientConfig> {
    static VERIFY: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    static NO_VERIFY: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    if verify {
        VERIFY.get_or_init(build_verify_client).clone()
    } else {
        NO_VERIFY.get_or_init(build_no_verify_client).clone()
    }
}

#[allow(deprecated)] // `ClientConfig::builder()` resolves the installed provider
fn build_verify_client() -> Arc<rustls::ClientConfig> {
    init_crypto_provider();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(cfg)
}

#[allow(deprecated)] // `ClientConfig::builder()` resolves the installed provider
fn build_no_verify_client() -> Arc<rustls::ClientConfig> {
    init_crypto_provider();
    let mut cfg = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerifier::new()))
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(cfg)
}

/// Accepts any server certificate (only used when verification is disabled).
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

#[derive(Default, Clone)]
pub struct CertStore {
    by_domain: HashMap<String, CertPair>,
    default: Option<CertPair>,
}

impl CertStore {
    pub fn build(cfg: &ServerConfig) -> Result<CertStore> {
        let mut by_domain = HashMap::new();
        for c in &cfg.certs {
            let domain = normalize_host(&c.domain);
            if domain.is_empty() {
                continue;
            }
            let tls = build_config(&c.cert_file, &c.key_file)
                .with_context(|| format!("cert for domain {domain}"))?;
            by_domain.insert(domain, tls);
        }
        let default = match &cfg.default_cert {
            Some(CertFiles {
                cert_file,
                key_file,
            }) => Some(build_config(cert_file, key_file).context("default_cert")?),
            // §2: with no `default_cert` we still need *some* certificate for
            // the ALPN `pierce/1` tunnel entry on the gateway port.
            None => Some(self_signed()?),
        };
        Ok(CertStore { by_domain, default })
    }

    /// Certificate config for a SNI value: exact, then wildcard, then default.
    pub fn for_domain(&self, domain: &str) -> Option<CertPair> {
        let d = normalize_host(domain);
        if let Some(c) = self.by_domain.get(&d) {
            return Some(c.clone());
        }
        let parts: Vec<&str> = d.split('.').collect();
        for i in 1..parts.len() {
            let cand = format!("*.{}", parts[i..].join("."));
            if let Some(c) = self.by_domain.get(&cand) {
                return Some(c.clone());
            }
        }
        self.default.clone()
    }

    /// Is there a managed certificate for this domain (exact or wildcard)?
    /// Unlike [`Self::for_domain`] this never falls back to `default_cert`.
    pub fn has_managed(&self, domain: &str) -> bool {
        let d = normalize_host(domain);
        if self.by_domain.contains_key(&d) {
            return true;
        }
        let parts: Vec<&str> = d.split('.').collect();
        for i in 1..parts.len() {
            if self
                .by_domain
                .contains_key(&format!("*.{}", parts[i..].join(".")))
            {
                return true;
            }
        }
        false
    }

    /// Managed certificate only (no `default_cert` fallback).
    pub fn managed_for(&self, domain: &str) -> Option<CertPair> {
        let d = normalize_host(domain);
        if let Some(c) = self.by_domain.get(&d) {
            return Some(c.clone());
        }
        let parts: Vec<&str> = d.split('.').collect();
        for i in 1..parts.len() {
            if let Some(c) = self.by_domain.get(&format!("*.{}", parts[i..].join("."))) {
                return Some(c.clone());
            }
        }
        None
    }

    pub fn default_config(&self) -> Option<CertPair> {
        self.default.clone()
    }

    /// Certificate profile used for the ALPN `pierce/1` tunnel entry.
    pub fn tunnel_profile(&self, domain: &str) -> Option<CertPair> {
        self.for_domain(domain).or_else(|| self.default.clone())
    }

    pub fn has_domain(&self, domain: &str) -> bool {
        self.by_domain.contains_key(&normalize_host(domain))
    }

    pub fn is_empty(&self) -> bool {
        self.by_domain.is_empty() && self.default.is_none()
    }
}
