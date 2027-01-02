//! The byte-moving primitive shared by the gateway and the client.
//!
//! Prefers Linux `splice(2)` (zero copy) when both sides are plain TCP
//! sockets; falls back to a 64 KiB userspace copy loop for TLS streams or
//! non-Linux targets. Returns the byte counts in both directions so callers
//! can feed their atomic counters without touching the data path.
//!
//! [`probe_now`] is the cheap liveness check the browser-facing paths run on a
//! borrowed work connection *before* committing the request. A ready-pool
//! connection can die while it idles (the local service hit its keep-alive
//! timeout) and TCP only reports that on write, so probing first is what makes
//! "drop it and borrow a healthy one" free of side effects (§12 C7).

use std::io;
use std::sync::Arc;
use std::task::Poll;

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio_util::sync::CancellationToken;

use crate::io::{PrefixedStream, Stream};
use crate::util::copy_bidirectional_cancellable;

/// Per-tunnel counters, fed live so `stats` reflects an open connection.
pub trait ByteCounter: Send + Sync {
    /// Bytes from the public/local side heading into the tunnel.
    fn add_rx(&self, n: u64);
    /// Bytes coming back out of the tunnel.
    fn add_tx(&self, n: u64);
    /// Which primitive this connection used, so `stats` can prove whether
    /// `splice(2)` is actually in play (`false` = userspace copy).
    fn add_path(&self, _splice: bool) {}
}

/// Whether the zero-copy relay is usable on this host.
pub fn splice_usable() -> bool {
    #[cfg(target_os = "linux")]
    {
        crate::splice::usable()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Non-blocking liveness probe of a tunnel-side stream (§12 C7).
///
/// Returns `(bytes the peer already sent, peer_closed, stream)`. Reading once
/// without blocking separates "dead" from "quiet" before the request is
/// committed. The bytes are handed back so they can be replayed as a prefix —
/// server-first protocols such as an SSH banner stay intact.
pub async fn probe_now(mut s: PrefixedStream) -> (Bytes, bool, Box<dyn Stream>) {
    use std::future::poll_fn;

    let prefix = s.take_prefix();
    let mut io = s.into_inner();
    if !prefix.is_empty() {
        // Buffered payload: the pair is alive and those bytes must not be lost.
        return (prefix, false, io);
    }
    let mut buf = [0u8; 16 * 1024];
    let mut read = ReadBuf::new(&mut buf);
    // The closure never yields: it either has a verdict or reports "pending",
    // so this resolves without going back through the reactor.
    let verdict = poll_fn(
        |cx| match std::pin::Pin::new(&mut io).poll_read(cx, &mut read) {
            Poll::Pending => Poll::Ready(None),
            Poll::Ready(Ok(())) => Poll::Ready(Some(Ok(read.filled().len()))),
            Poll::Ready(Err(e)) => Poll::Ready(Some(Err(e))),
        },
    )
    .await;
    match verdict {
        None => (Bytes::new(), false, io),
        Some(Ok(0)) | Some(Err(_)) => (Bytes::new(), true, io),
        Some(Ok(n)) => (Bytes::copy_from_slice(&buf[..n]), false, io),
    }
}

/// Relay `a` ↔ `b` until either side closes or `cancel` fires.
/// Returns `(a→b bytes, b→a bytes)`.
pub async fn relay(
    mut a: PrefixedStream,
    mut b: PrefixedStream,
    cancel: CancellationToken,
    counter: Arc<dyn ByteCounter>,
) -> io::Result<(u64, u64)> {
    // Bytes that were read ahead (sniffing or a liveness probe) belong to the
    // payload, so they go to the opposite side before the raw relay starts.
    let pa = a.take_prefix();
    let pb = b.take_prefix();
    let mut forwarded = 0u64;
    if !pa.is_empty() {
        b.write_all(&pa).await?;
        b.flush().await?;
        counter.add_rx(pa.len() as u64);
        forwarded += pa.len() as u64;
    }
    if !pb.is_empty() {
        a.write_all(&pb).await?;
        a.flush().await?;
        counter.add_tx(pb.len() as u64);
    }
    let a = a.into_inner();
    let b = b.into_inner();

    // Zero copy is only worth it when the pipe can hold a full 64 KiB chunk;
    // otherwise a splice call moves 8 KiB per syscall pair and loses to the
    // copy loop (see `splice::MIN_PIPE_CAPACITY`).
    #[cfg(target_os = "linux")]
    {
        if crate::splice::usable() {
            if let (Some(fa), Some(fb)) = (a.raw_fd(), b.raw_fd()) {
                let rx_counter = counter.clone();
                let tx_counter = counter.clone();
                let on_rx: Arc<dyn Fn(u64) + Send + Sync> = Arc::new(move |n| rx_counter.add_rx(n));
                let on_tx: Arc<dyn Fn(u64) + Send + Sync> = Arc::new(move |n| tx_counter.add_tx(n));
                match crate::splice::splice_bidirectional(fa, fb, cancel.clone(), on_rx, on_tx)
                    .await
                {
                    Ok((x, y)) => {
                        counter.add_path(true);
                        return Ok((x + forwarded, y));
                    }
                    // The kernel refused to enlarge the relay pipe although the
                    // startup probe succeeded: the per-user pipe page budget
                    // (shared across processes of the same uid) is exhausted
                    // by live relays holding big pipes. Nothing has moved yet,
                    // and splicing through the default-size pipe crawls —
                    // fall back to the userspace copy instead.
                    Err(crate::splice::RelaySpliceError::Alloc(e)) => {
                        tracing::debug!(error = %e, "relay pipe resize denied; falling back to copy");
                    }
                    Err(crate::splice::RelaySpliceError::Io(e)) => return Err(e),
                }
            }
        }
    }

    counter.add_path(false);
    let (x, y) = copy_bidirectional_cancellable(
        Counted {
            inner: a,
            counter: counter.clone(),
            rx: true,
        },
        Counted {
            inner: b,
            counter,
            rx: false,
        },
        cancel,
    )
    .await?;
    Ok((x + forwarded, y))
}

/// Counts bytes as they pass through the userspace copy path.
struct Counted<S> {
    inner: S,
    counter: Arc<dyn ByteCounter>,
    /// `true` when this side is the "a" side (its reads feed `rx`).
    rx: bool,
}

impl<S: AsyncRead + Unpin> AsyncRead for Counted<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let r = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &r {
            let n = (buf.filled().len() - before) as u64;
            if n > 0 {
                // a's reads are rx; b's reads are tx (they go back to the caller).
                if self.rx {
                    self.counter.add_rx(n);
                } else {
                    self.counter.add_tx(n);
                }
            }
        }
        r
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Counted<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Default)]
    struct Counts {
        rx: AtomicU64,
        tx: AtomicU64,
    }

    impl ByteCounter for Counts {
        fn add_rx(&self, n: u64) {
            self.rx.fetch_add(n, Ordering::Relaxed);
        }

        fn add_tx(&self, n: u64) {
            self.tx.fetch_add(n, Ordering::Relaxed);
        }
    }

    fn prefixed(io: tokio::io::DuplexStream) -> PrefixedStream {
        PrefixedStream::boxed(Box::new(io))
    }

    #[tokio::test]
    async fn probe_detects_a_closed_backend() {
        let (tunnel, tunnel_peer) = tokio::io::duplex(4096);
        drop(tunnel_peer);
        let (head, dead, _io) = probe_now(prefixed(tunnel)).await;
        assert!(dead, "a closed peer must be reported as dead");
        assert!(head.is_empty());
    }

    #[tokio::test]
    async fn probe_keeps_bytes_the_backend_sent_first() {
        let (tunnel, mut tunnel_peer) = tokio::io::duplex(4096);
        tunnel_peer.write_all(b"SSH-2.0-x\r\n").await.unwrap();
        let (head, dead, _io) = probe_now(prefixed(tunnel)).await;
        assert!(!dead, "a peer that spoke first is alive");
        assert_eq!(&head[..], b"SSH-2.0-x\r\n");
    }

    #[tokio::test]
    async fn probe_reports_a_quiet_peer_as_alive() {
        let (tunnel, _peer) = tokio::io::duplex(4096);
        let (head, dead, _io) = probe_now(prefixed(tunnel)).await;
        assert!(!dead, "a quiet peer must not be treated as dead");
        assert!(head.is_empty());
    }

    #[tokio::test]
    async fn relay_round_trips_and_counts_bytes() {
        let (browser, mut browser_peer) = tokio::io::duplex(64 * 1024);
        let (tunnel, mut tunnel_peer) = tokio::io::duplex(64 * 1024);
        let counter = Arc::new(Counts::default());
        let dyn_counter: Arc<dyn ByteCounter> = counter.clone();

        let task = tokio::spawn(relay(
            prefixed(browser),
            prefixed(tunnel),
            CancellationToken::new(),
            dyn_counter,
        ));

        browser_peer.write_all(b"req").await.unwrap();
        let mut buf = [0u8; 3];
        tunnel_peer.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"req");
        tunnel_peer.write_all(b"res").await.unwrap();
        let mut buf = [0u8; 3];
        browser_peer.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"res");

        // Half-close semantics: relay keeps the other direction open until it
        // sees EOF too, so the test drops both ends to end the relay.
        drop(browser_peer);
        drop(tunnel_peer);
        let counts = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("relay must finish")
            .unwrap()
            .unwrap();
        assert_eq!(counts, (3, 3));
        assert_eq!(counter.rx.load(Ordering::Relaxed), 3);
        assert_eq!(counter.tx.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn relay_replays_a_prefix_to_the_tunnel() {
        let (browser, mut browser_peer) = tokio::io::duplex(64 * 1024);
        let (tunnel, mut tunnel_peer) = tokio::io::duplex(64 * 1024);
        let counter: Arc<dyn ByteCounter> = Arc::new(Counts::default());

        let task = tokio::spawn(relay(
            PrefixedStream::new(Bytes::from_static(b"hello "), Box::new(browser)),
            PrefixedStream::new(Bytes::from_static(b"banner\r\n"), Box::new(tunnel)),
            CancellationToken::new(),
            counter,
        ));

        // Browser prefix arrives at the tunnel, tunnel prefix at the browser.
        let mut buf = [0u8; 6];
        tunnel_peer.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello ");
        let mut buf = [0u8; 8];
        browser_peer.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"banner\r\n");

        drop(browser_peer);
        let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
    }
}
