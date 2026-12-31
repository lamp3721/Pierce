//! Sniffing helpers: TLS ClientHello (SNI + ALPN) and the plaintext HTTP head.
//!
//! The edge must classify a connection before it knows what it is, so both
//! sniffers read the smallest possible prefix and hand the consumed bytes back
//! (as a [`crate::io::PrefixedStream`]) so nothing is lost.

use std::io;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// How long we wait for the ClientHello / request head (§10 ruling 5).
pub const SNIFF_TIMEOUT: Duration = Duration::from_secs(5);
/// Cap on buffered sniff bytes.
const MAX_HEAD: usize = 64 * 1024;

/// Parsed interesting bits of a TLS ClientHello.
#[derive(Debug, Clone, Default)]
pub struct ClientHelloInfo {
    pub sni: Option<String>,
    pub alpn: Vec<String>,
}

impl ClientHelloInfo {
    pub fn wants_tunnel(&self) -> bool {
        self.alpn.iter().any(|a| a == crate::proto::ALPN_TUNNEL)
    }
}

/// Parse a TLS record containing a ClientHello. Returns `None` if malformed or
/// not a ClientHello (the caller then just drops the connection).
pub fn parse_client_hello(record: &[u8]) -> Option<ClientHelloInfo> {
    if record.len() < 5 || record[0] != 0x16 {
        return None;
    }
    let rec_len = u16::from_be_bytes([record[3], record[4]]) as usize;
    if record.len() < 5 + rec_len {
        return None;
    }
    let msg = &record[5..5 + rec_len];
    if msg.len() < 4 || msg[0] != 0x01 {
        return None;
    }
    let hs_len = ((msg[1] as usize) << 16) | ((msg[2] as usize) << 8) | (msg[3] as usize);
    if msg.len() < 4 + hs_len {
        return None;
    }
    let body = &msg[4..4 + hs_len];
    let mut info = ClientHelloInfo::default();
    if body.len() < 34 {
        return None;
    }
    // version(2) + random(32)
    let mut p = 34usize;
    if p >= body.len() {
        return Some(info);
    }
    let sid_len = body[p] as usize;
    p += 1;
    if p + sid_len > body.len() {
        return None;
    }
    p += sid_len;
    if p + 2 > body.len() {
        return None;
    }
    let cs_len = u16::from_be_bytes([body[p], body[p + 1]]) as usize;
    p += 2;
    if p + cs_len > body.len() {
        return None;
    }
    p += cs_len;
    if p + 1 > body.len() {
        return None;
    }
    let comp_len = body[p] as usize;
    p += 1;
    if p + comp_len > body.len() {
        return None;
    }
    p += comp_len;
    if p + 2 > body.len() {
        return Some(info);
    }
    let ext_len = u16::from_be_bytes([body[p], body[p + 1]]) as usize;
    p += 2;
    let end = (p + ext_len).min(body.len());
    while p + 4 <= end {
        let etype = u16::from_be_bytes([body[p], body[p + 1]]);
        let elen = u16::from_be_bytes([body[p + 2], body[p + 3]]) as usize;
        p += 4;
        if p + elen > end {
            break;
        }
        let edata = &body[p..p + elen];
        match etype {
            0x0000 => {
                // server_name
                if let Some(name) = parse_sni(edata) {
                    info.sni = Some(name);
                }
            }
            0x0010 => info.alpn = parse_alpn(edata),
            _ => {}
        }
        p += elen;
    }
    Some(info)
}

fn parse_sni(edata: &[u8]) -> Option<String> {
    if edata.len() < 2 {
        return None;
    }
    let list_len = u16::from_be_bytes([edata[0], edata[1]]) as usize;
    let list = &edata[2..(2 + list_len).min(edata.len())];
    let mut q = 0usize;
    while q + 3 <= list.len() {
        let ntype = list[q];
        let nlen = u16::from_be_bytes([list[q + 1], list[q + 2]]) as usize;
        q += 3;
        if q + nlen > list.len() {
            return None;
        }
        if ntype == 0 {
            let s = std::str::from_utf8(&list[q..q + nlen]).ok()?;
            return if s.is_empty() {
                None
            } else {
                Some(s.to_ascii_lowercase())
            };
        }
        q += nlen;
    }
    None
}

fn parse_alpn(edata: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    if edata.len() < 2 {
        return out;
    }
    let list_len = u16::from_be_bytes([edata[0], edata[1]]) as usize;
    let list = &edata[2..(2 + list_len).min(edata.len())];
    let mut q = 0usize;
    while q < list.len() {
        let l = list[q] as usize;
        q += 1;
        if q + l > list.len() {
            break;
        }
        if let Ok(s) = std::str::from_utf8(&list[q..q + l]) {
            out.push(s.to_string());
        }
        q += l;
    }
    out
}

/// Read a complete ClientHello record, keeping the bytes so the TLS stack can
/// consume them afterwards.
pub async fn read_client_hello(
    stream: &mut tokio::net::TcpStream,
) -> Option<(BytesMut, ClientHelloInfo)> {
    let mut buf = BytesMut::with_capacity(4096);
    let deadline = Instant::now() + SNIFF_TIMEOUT;
    loop {
        if buf.len() >= 5 {
            let rec_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
            if buf.len() >= 5 + rec_len {
                let hello = parse_client_hello(&buf[..5 + rec_len])?;
                return Some((buf, hello));
            }
        }
        if buf.len() > MAX_HEAD {
            return None;
        }
        let remaining = deadline.checked_duration_since(Instant::now())?;
        match tokio::time::timeout(remaining, stream.read_buf(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => {}
            _ => return None,
        }
    }
}

/// Read the request head (`\r\n\r\n` terminated) without consuming it.
pub async fn read_http_head<S: AsyncRead + Unpin>(
    io: &mut S,
    buf: &mut BytesMut,
    t: Duration,
) -> Option<()> {
    let deadline = Instant::now() + t;
    loop {
        if find_head_end(buf).is_some() {
            return Some(());
        }
        if buf.len() > MAX_HEAD {
            return None;
        }
        let remaining = deadline.checked_duration_since(Instant::now())?;
        match tokio::time::timeout(remaining, io.read_buf(buf)).await {
            Ok(Ok(n)) if n > 0 => {}
            _ => return None,
        }
    }
}

pub fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn head_str(buf: &[u8]) -> String {
    let end = find_head_end(buf).map(|i| i + 4).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).to_string()
}

/// `Host:` header value from a raw request head.
pub fn parse_host_header(buf: &[u8]) -> Option<String> {
    for line in head_str(buf).lines() {
        if line.to_ascii_lowercase().starts_with("host:") {
            let raw = line
                .split_once(':')
                .map(|(_, v)| v.trim().to_string())
                .unwrap_or_default();
            if !raw.is_empty() {
                return Some(raw);
            }
        }
    }
    None
}

/// Request path from the request line (query stripped).
pub fn parse_request_path(buf: &[u8]) -> Option<String> {
    let head = head_str(buf);
    let line = head.lines().next()?;
    let mut parts = line.split_whitespace();
    let _method = parts.next()?;
    let target = parts.next()?;
    Some(target.split('?').next().unwrap_or("/").to_string())
}

/// Minimal HTTP reply for the paths that never reach hyper (404 / 502 / 101
/// hand-off failures). Closes the connection.
pub async fn write_simple_response<S: AsyncWrite + Unpin>(io: &mut S, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = io.write_all(resp.as_bytes()).await;
    let _ = io.flush().await;
    let _ = io.shutdown().await;
}

/// Best-effort 404 for plaintext connections that match no tunnel.
pub async fn write_404<S: AsyncWrite + Unpin>(io: &mut S) {
    write_simple_response(io, "404 Not Found", "not found\n").await;
}

/// Wrapper so `io::Error` failures inside sniffing read naturally.
pub fn sniff_failed() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "sniff failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_client_hello(sni: Option<&str>, alpn: &[&str]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&[0x03, 0x03]);
        body.extend_from_slice(&[0x11u8; 32]);
        body.push(0);
        body.extend_from_slice(&[0x00, 0x02, 0x13, 0x01]);
        body.push(1);
        body.push(0);
        let mut ext = Vec::new();
        if let Some(name) = sni {
            let n = name.as_bytes();
            let mut sn = Vec::new();
            sn.extend_from_slice(&((n.len() + 3) as u16).to_be_bytes());
            sn.push(0);
            sn.extend_from_slice(&(n.len() as u16).to_be_bytes());
            sn.extend_from_slice(n);
            ext.extend_from_slice(&0x0000u16.to_be_bytes());
            ext.extend_from_slice(&(sn.len() as u16).to_be_bytes());
            ext.extend_from_slice(&sn);
        }
        if !alpn.is_empty() {
            let mut list = Vec::new();
            for p in alpn {
                list.push(p.len() as u8);
                list.extend_from_slice(p.as_bytes());
            }
            let mut al = Vec::new();
            al.extend_from_slice(&(list.len() as u16).to_be_bytes());
            al.extend_from_slice(&list);
            ext.extend_from_slice(&0x0010u16.to_be_bytes());
            ext.extend_from_slice(&(al.len() as u16).to_be_bytes());
            ext.extend_from_slice(&al);
        }
        body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
        body.extend_from_slice(&ext);

        let mut hs = vec![0x01];
        let l = body.len();
        hs.push(((l >> 16) & 0xff) as u8);
        hs.push(((l >> 8) & 0xff) as u8);
        hs.push((l & 0xff) as u8);
        hs.extend_from_slice(&body);

        let mut rec = vec![0x16, 0x03, 0x01];
        rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
        rec.extend_from_slice(&hs);
        rec
    }

    #[test]
    fn parses_sni_and_alpn_from_client_hello() {
        let rec = build_client_hello(Some("app.example.com"), &["h2", "http/1.1"]);
        let info = parse_client_hello(&rec).unwrap();
        assert_eq!(info.sni.as_deref(), Some("app.example.com"));
        assert_eq!(info.alpn, vec!["h2".to_string(), "http/1.1".to_string()]);
        assert!(!info.wants_tunnel());
    }

    #[test]
    fn detects_pierce_alpn() {
        let rec = build_client_hello(Some("x.example.com"), &["pierce/1"]);
        let info = parse_client_hello(&rec).unwrap();
        assert!(info.wants_tunnel());
    }

    #[test]
    fn parses_hello_without_sni() {
        let rec = build_client_hello(None, &["http/1.1"]);
        let info = parse_client_hello(&rec).unwrap();
        assert!(info.sni.is_none());
        assert_eq!(info.alpn, vec!["http/1.1".to_string()]);
    }

    #[test]
    fn rejects_garbage_and_truncated_hellos() {
        assert!(parse_client_hello(&[0x16, 0x03, 0x01]).is_none());
        assert!(parse_client_hello(&[0x17, 0, 0, 0, 1, 0]).is_none());
        let rec = build_client_hello(Some("a.example.com"), &["h2"]);
        for cut in 0..rec.len() {
            assert!(parse_client_hello(&rec[..cut]).is_none(), "cut={cut}");
        }
    }

    #[test]
    fn parses_request_head() {
        let raw = b"GET /a/b?x=1 HTTP/1.1\r\nHost: App.Example.com:8443\r\nUser-Agent: t\r\n\r\n";
        assert_eq!(
            parse_host_header(raw).as_deref(),
            Some("App.Example.com:8443")
        );
        assert_eq!(parse_request_path(raw).as_deref(), Some("/a/b"));
        assert!(find_head_end(raw).is_some());
    }
}
