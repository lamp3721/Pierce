//! Certificate store: one `rustls::ServerConfig` per configured domain.

use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::ServerConfig as TlsServerConfig;

use crate::config::{CertFiles, ServerConfig};
use crate::server::routing::normalize_host;

/// Install the process-wide crypto provider exactly once.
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
        Err(e) => tracing::warn!(error = %e, "tls ticketer unavailable, TLS1.3 resumption disabled"),
    }
    Ok(cfg)
}

/// One certificate, two ALPN profiles:
/// * `l7` advertises `h2` + `http/1.1` (used by `mode=http`, where the edge
///   parses HTTP and can speak h2 to the browser).
/// * `h1` advertises only `http/1.1` (used by `mode=https` / default cert,
///   where the decrypted bytes are passed through verbatim to the backend).
#[derive(Clone)]
pub struct CertPair {
    pub l7: Arc<TlsServerConfig>,
    pub h1: Arc<TlsServerConfig>,
}

fn build_config(cert_file: &str, key_file: &str) -> Result<CertPair> {
    let base = build_base(cert_file, key_file)?;
    let mut l7 = base.clone();
    l7.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let mut h1 = base;
    h1.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(CertPair {
        l7: Arc::new(l7),
        h1: Arc::new(h1),
    })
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
            None => None,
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

    pub fn default_config(&self) -> Option<CertPair> {
        self.default.clone()
    }

    pub fn has_domain(&self, domain: &str) -> bool {
        self.by_domain.contains_key(&normalize_host(domain))
    }

    pub fn is_empty(&self) -> bool {
        self.by_domain.is_empty() && self.default.is_none()
    }
}
