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

    fn poll_write_vectored(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        std::pin::Pin::new(&mut this.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::IoSlice;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};
    use tokio::io::AsyncWriteExt;

    #[derive(Default)]
    struct VectoredLog {
        writes: Vec<Vec<u8>>,
        vectored: bool,
    }

    struct VectoredSink {
        log: Arc<Mutex<VectoredLog>>,
    }

    impl AsyncRead for VectoredSink {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for VectoredSink {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.log.lock().unwrap().writes.push(buf.to_vec());
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_write_vectored(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            bufs: &[IoSlice<'_>],
        ) -> Poll<std::io::Result<usize>> {
            let mut log = self.log.lock().unwrap();
            log.vectored = true;
            let mut n = 0;
            for b in bufs {
                log.writes.push(b.to_vec());
                n += b.len();
            }
            Poll::Ready(Ok(n))
        }

        fn is_write_vectored(&self) -> bool {
            true
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Stream for VectoredSink {}

    #[tokio::test]
    async fn prefixed_stream_forwards_vectored_writes() {
        let log = Arc::new(Mutex::new(VectoredLog::default()));
        let sink = VectoredSink { log: log.clone() };
        let mut stream = PrefixedStream::new(Bytes::new(), Box::new(sink));
        assert!(stream.is_write_vectored());
        let bufs = [IoSlice::new(b"ab"), IoSlice::new(b"cd")];
        let n = stream.write_vectored(&bufs).await.unwrap();
        assert_eq!(n, 4);
        let log = log.lock().unwrap();
        assert!(log.vectored, "write_vectored must reach the inner stream");
        assert_eq!(
            log.writes,
            vec![b"ab".to_vec(), b"cd".to_vec()],
            "slices must not be flattened"
        );
    }
}
