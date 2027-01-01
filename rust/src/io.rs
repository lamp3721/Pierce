//! One boxed stream type for every tunnel-side socket.
//!
//! The data plane has a single abstraction: `open(tunnel) -> Conn`. A `Conn`
//! may be a plain TCP socket (splice-able) or a TLS stream (not splice-able,
//! because rustls does the encryption in userspace). Both are behind
//! [`Stream`] so the forwarding code does not care which one it got, while
//! [`Stream::raw_fd`] lets the zero-copy path take over when possible.

use std::os::fd::RawFd;

use bytes::{Buf, Bytes};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

/// Anything a work connection can be made of.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static {
    /// Raw socket fd when this stream is a plain TCP socket, so the caller may
    /// use `splice(2)`. TLS streams return `None`.
    fn raw_fd(&self) -> Option<RawFd> {
        None
    }
}

impl Stream for TcpStream {
    fn raw_fd(&self) -> Option<RawFd> {
        use std::os::fd::AsRawFd;
        Some(self.as_raw_fd())
    }
}

impl Stream for tokio_rustls::server::TlsStream<TcpStream> {}
impl Stream for tokio_rustls::client::TlsStream<TcpStream> {}
impl Stream for tokio_rustls::server::TlsStream<PrefixedStream> {}
impl Stream for tokio_rustls::client::TlsStream<PrefixedStream> {}
impl Stream for tokio::io::DuplexStream {}
#[cfg(unix)]
impl Stream for tokio::net::UnixStream {
    fn raw_fd(&self) -> Option<RawFd> {
        use std::os::fd::AsRawFd;
        Some(self.as_raw_fd())
    }
}

/// A [`Stream`] with a few bytes that must be delivered before the socket's
/// own bytes (sniffed ClientHello, `FrameReader` leftovers, …).
pub struct PrefixedStream {
    prefix: Bytes,
    inner: Box<dyn Stream>,
}

impl PrefixedStream {
    pub fn new(prefix: Bytes, inner: Box<dyn Stream>) -> PrefixedStream {
        PrefixedStream { prefix, inner }
    }

    pub fn boxed(inner: Box<dyn Stream>) -> PrefixedStream {
        PrefixedStream {
            prefix: Bytes::new(),
            inner,
        }
    }

    pub fn raw_fd(&self) -> Option<RawFd> {
        self.inner.raw_fd()
    }

    /// Hand back the bytes that were read ahead of the relay, leaving the
    /// stream empty so a raw `splice` can take over. The caller is responsible
    /// for delivering them to the *other* side (they belong to the payload).
    pub fn take_prefix(&mut self) -> Bytes {
        std::mem::take(&mut self.prefix)
    }

    /// Unwrap to the raw stream (only valid once the prefix is empty).
    pub fn into_inner(self) -> Box<dyn Stream> {
        debug_assert!(self.prefix.is_empty(), "prefix must be taken first");
        self.inner
    }
}

impl AsyncRead for PrefixedStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if !this.prefix.is_empty() {
            let n = buf.remaining().min(this.prefix.len());
            buf.put_slice(&this.prefix[..n]);
            this.prefix.advance(n);
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for PrefixedStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        std::pin::Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        std::pin::Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        std::pin::Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

impl Stream for PrefixedStream {
    fn raw_fd(&self) -> Option<RawFd> {
        self.inner.raw_fd()
    }
}
