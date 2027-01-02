//! Update archive download (`http://` / `https://`) and integrity checks.

use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

/// Upper bound on a downloaded release archive.
const MAX_ARCHIVE: u64 = 512 * 1024 * 1024;

/// Download a release archive to memory (`http://` or `https://`). The bytes
/// are always verified against the directive `sha256` before installation, so
/// integrity does not depend on the transport.
pub async fn download(url: &str, timeout: Duration) -> Result<Vec<u8>> {
    fetch_download(url, timeout).await
}

/// sha256 hex digest of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    use ring::digest::{digest, SHA256};
    let d = digest(&SHA256, data);
    let mut out = String::with_capacity(d.as_ref().len() * 2);
    for b in d.as_ref() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Verify `data` against an expected lowercase hex sha256.
pub fn verify_sha256(data: &[u8], expected: &str) -> Result<()> {
    let got = sha256_hex(data);
    if !got.eq_ignore_ascii_case(expected.trim()) {
        bail!("sha256 mismatch: expected {expected}, got {got}");
    }
    Ok(())
}

/// Scheme of a parsed update URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UrlScheme {
    Http,
    Https,
}

#[derive(Debug)]
pub struct ParsedUrl {
    scheme: UrlScheme,
    host: String,
    port: u16,
    target: String,
}

/// Parse a release download URL (`http://` or `https://`).
fn parse_url(url: &str) -> Result<ParsedUrl> {
    let (scheme, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (UrlScheme::Https, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (UrlScheme::Http, rest)
    } else {
        bail!("update download url must use http:// or https://");
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (userinfo, hostport) = match authority.find('@') {
        Some(i) => (Some(&authority[..i]), &authority[i + 1..]),
        None => (None, authority),
    };
    if userinfo.is_some() {
        bail!("userinfo in update url is not supported");
    }
    let default_port = match scheme {
        UrlScheme::Https => 443,
        UrlScheme::Http => 80,
    };
    let (host, port) = match hostport.rfind(':') {
        Some(i) if hostport[i + 1..].parse::<u16>().is_ok() => {
            (&hostport[..i], hostport[i + 1..].parse::<u16>()?)
        }
        _ => (hostport, default_port),
    };
    if host.is_empty() {
        bail!("empty host in update url");
    }
    Ok(ParsedUrl {
        scheme,
        host: host.to_string(),
        port,
        target: path.to_string(),
    })
}

/// Archive download URL: `http://` or `https://`.
pub fn parse_download_url(url: &str) -> Result<ParsedUrl> {
    parse_url(url)
}

fn root_store() -> Result<RootCertStore> {
    crate::server::tls::init_crypto_provider();
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // A private mirror (and the local drill) may be signed by a CA that is not
    // in the public webpki bundle. The transport still has to be TLS; only the
    // trust anchor moves.
    if let Ok(path) = std::env::var("PIERCE_UPDATE_CA_FILE") {
        if !path.is_empty() {
            let pem = std::fs::read(&path).with_context(|| format!("read update CA {path}"))?;
            let mut rd = Cursor::new(pem);
            for cert in rustls_pemfile::certs(&mut rd) {
                roots
                    .add(cert.context("parse update CA")?)
                    .context("add update CA to the trust anchors")?;
            }
        }
    }
    Ok(roots)
}

/// One GET on an established connection; returns the whole body.
async fn http_get_body<IO>(io: IO, host: &str, target: &str) -> Result<Vec<u8>>
where
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .context("http handshake")?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(Method::GET)
        .uri(target.to_string())
        .header("host", host)
        .body(Empty::<Bytes>::new())
        .context("build request")?;
    let resp = sender.send_request(req).await.context("send request")?;
    if !resp.status().is_success() {
        bail!("update fetch {target}: HTTP {}", resp.status());
    }
    let body = resp
        .into_body()
        .collect()
        .await
        .context("read response body")?
        .to_bytes();
    if body.len() as u64 > MAX_ARCHIVE {
        bail!("update payload too large ({} bytes)", body.len());
    }
    Ok(body.to_vec())
}

async fn fetch_url(u: ParsedUrl, timeout: Duration) -> Result<Vec<u8>> {
    let fut = async move {
        let addr = format!("{}:{}", u.host, u.port);
        let tcp = TcpStream::connect(&addr)
            .await
            .with_context(|| format!("connect {addr}"))?;
        let host = u.host.clone();
        let target = u.target.clone();
        match u.scheme {
            UrlScheme::Https => {
                #[allow(deprecated)]
                // ring provider + builder, see server::tls::init_crypto_provider
                let tls_config = ClientConfig::builder()
                    .with_root_certificates(root_store()?)
                    .with_no_client_auth();
                let connector = TlsConnector::from(Arc::new(tls_config));
                let name = ServerName::try_from(host.clone())
                    .map_err(|e| anyhow!("bad update host {host}: {e}"))?;
                let tls = connector
                    .connect(name, tcp)
                    .await
                    .context("tls handshake")?;
                http_get_body(tls, &host, &target).await
            }
            UrlScheme::Http => http_get_body(tcp, &host, &target).await,
        }
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| anyhow!("update fetch timed out after {}s", timeout.as_secs()))?
}

/// Archive download: `http://` or `https://`.
async fn fetch_download(url: &str, timeout: Duration) -> Result<Vec<u8>> {
    fetch_url(parse_download_url(url)?, timeout).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_url_accepts_http_and_https() {
        let h = parse_download_url("http://127.0.0.1:8080/update/pierce-client.tar.gz")
            .expect("http download url");
        assert_eq!(h.scheme, UrlScheme::Http);
        assert_eq!(h.host, "127.0.0.1");
        assert_eq!(h.port, 8080);
        assert_eq!(h.target, "/update/pierce-client.tar.gz");

        let s = parse_download_url("https://example.test/a.tgz").expect("https download url");
        assert_eq!(s.scheme, UrlScheme::Https);
        assert_eq!(s.port, 443);
        assert_eq!(s.target, "/a.tgz");

        // Default ports follow the scheme.
        assert_eq!(
            parse_download_url("http://example.test/a.tgz")
                .unwrap()
                .port,
            80
        );
    }

    #[test]
    fn download_url_rejects_other_schemes_with_a_clear_error() {
        for url in [
            "ftp://example.test/a.tgz",
            "file:///tmp/a.tgz",
            "example.test/a",
        ] {
            let err = parse_download_url(url).expect_err("unsupported scheme");
            assert!(
                err.to_string().contains("http:// or https://"),
                "{url}: {err}"
            );
        }
    }
}
