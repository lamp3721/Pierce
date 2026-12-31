//! The byte-moving primitive shared by the gateway and the client.
//!
//! Prefers Linux `splice(2)` (zero copy) when both sides are plain TCP
//! sockets; falls back to a 64 KiB userspace copy loop for TLS streams or
//! non-Linux targets. Returns the byte counts in both directions so callers
//! can feed their atomic counters without touching the data path.

use std::io;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::io::PrefixedStream;
use crate::util::copy_bidirectional_cancellable;

/// Per-tunnel byte counters, fed live so `stats` reflects an open connection.
pub trait ByteCounter: Send + Sync {
    /// Bytes from the public/local side heading into the tunnel.
    fn add_rx(&self, n: u64);
    /// Bytes coming back out of the tunnel.
    fn add_tx(&self, n: u64);
}

/// Relay `a` ↔ `b` until either side closes or `cancel` fires.
/// Returns `(a→b bytes, b→a bytes)`.
pub async fn relay(
    mut a: PrefixedStream,
    mut b: PrefixedStream,
    cancel: CancellationToken,
    counter: Arc<dyn ByteCounter>,
) -> io::Result<(u64, u64)> {
    // Bytes that were read ahead during sniffing belong to the payload, so they
    // are delivered to the opposite side before the raw relay starts.
    let pa = a.take_prefix();
    let pb = b.take_prefix();
    let mut forwarded = 0u64;
    if !pa.is_empty() {
        use tokio::io::AsyncWriteExt;
        b.write_all(&pa).await?;
        b.flush().await?;
        counter.add_rx(pa.len() as u64);
        forwarded += pa.len() as u64;
    }
    if !pb.is_empty() {
        use tokio::io::AsyncWriteExt;
        a.write_all(&pb).await?;
        a.flush().await?;
        counter.add_tx(pb.len() as u64);
        forwarded += pb.len() as u64;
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
                // The fds stay valid for the whole call: `a` and `b` are alive here.
                let rx_counter = counter.clone();
                let tx_counter = counter.clone();
                let on_rx: Arc<dyn Fn(u64) + Send + Sync> = Arc::new(move |n| rx_counter.add_rx(n));
                let on_tx: Arc<dyn Fn(u64) + Send + Sync> = Arc::new(move |n| tx_counter.add_tx(n));
                let (x, y) =
                    crate::splice::splice_bidirectional(fa, fb, cancel, on_rx, on_tx).await?;
                return Ok((x + forwarded, y));
            }
        }
    }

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

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Counted<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = &r {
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

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for Counted<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
