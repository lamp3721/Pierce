//! Small helpers shared by server and client.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::{Buf, Bytes};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::oneshot;

fn start() -> &'static Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now)
}

/// Milliseconds since process start (monotonic, cheap).
pub fn now_ms() -> u64 {
    start().elapsed().as_millis() as u64
}

/// Seconds since the unix epoch.
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Pseudo-random u64 without pulling in an RNG crate.
pub fn rand_u64() -> u64 {
    static CTR: AtomicU64 = AtomicU64::new(0);
    let mut h = RandomState::new().build_hasher();
    h.write_u64(CTR.fetch_add(1, Ordering::Relaxed));
    h.write_u64(now_ms());
    h.write_u64(now_unix());
    h.finish()
}

/// 16 hex chars, used as the `HELLO_OK.session` value.
pub fn random_hex16() -> String {
    format!("{:016x}", rand_u64())
}

/// `n` random bytes rendered as lowercase hex.
pub fn random_hex(n: usize) -> String {
    let mut out = String::with_capacity(n * 2);
    while out.len() < n * 2 {
        out.push_str(&format!("{:016x}", rand_u64()));
    }
    out.truncate(n * 2);
    out
}

/// An `AsyncRead`/`AsyncWrite` that replays some already-consumed bytes before
/// delegating to the real halves. Used after sniffing (gateway) or after the
/// handshake (tunnel connection) so no byte is lost.
pub struct PrefixedIo<R, W> {
    prefix: Bytes,
    r: R,
    w: W,
}

impl<R, W> PrefixedIo<R, W> {
    pub fn new(prefix: Bytes, r: R, w: W) -> PrefixedIo<R, W> {
        PrefixedIo { prefix, r, w }
    }
}

impl<R: AsyncRead + Unpin, W: Unpin> AsyncRead for PrefixedIo<R, W> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.prefix.is_empty() {
            let n = buf.remaining().min(this.prefix.len());
            buf.put_slice(&this.prefix[..n]);
            this.prefix.advance(n);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.r).poll_read(cx, buf)
    }
}

impl<R: Unpin, W: AsyncWrite + Unpin> AsyncWrite for PrefixedIo<R, W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        Pin::new(&mut this.w).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        Pin::new(&mut this.w).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.w.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        Pin::new(&mut this.w).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        Pin::new(&mut this.w).poll_shutdown(cx)
    }
}

/// Ask Linux to defer the accept wakeup until the peer sends data (bounded by
/// the kernel's ~1 s fallback). Removes the first `read` + epoll round trip on
/// client-first protocols (HTTP, TLS, Pierce frames).
#[cfg(target_os = "linux")]
fn enable_tcp_defer_accept<S: std::os::fd::AsRawFd>(sock: &S) {
    let on: libc::c_int = 1;
    // Safety: `sock` owns a live TCP socket and `on` is a valid int option.
    let rc = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_DEFER_ACCEPT,
            &on as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        tracing::trace!(
            error = %std::io::Error::last_os_error(),
            "TCP_DEFER_ACCEPT failed"
        );
    }
}

/// Bind a TCP listener with a large backlog (and `SO_REUSEPORT` when asked).
/// Falls back to tokio's resolver-based bind for non-literal addresses.
///
/// Listener-level tuning: `TCP_NODELAY` (Linux inherits it to accepted
/// sockets) and `TCP_DEFER_ACCEPT` on Linux. Both are best-effort.
pub fn bind_listener_socket(
    addr: &str,
    backlog: i32,
    reuse_port: bool,
) -> std::io::Result<tokio::net::TcpListener> {
    use std::net::SocketAddr;
    let sockaddr: SocketAddr = match addr.parse() {
        Ok(a) => a,
        Err(_) => {
            let std_listener = std::net::TcpListener::bind(addr)?;
            let sref = socket2::SockRef::from(&std_listener);
            if let Err(e) = sref.set_tcp_nodelay(true) {
                tracing::trace!(error = %e, "listener TCP_NODELAY failed");
            }
            #[cfg(target_os = "linux")]
            enable_tcp_defer_accept(&std_listener);
            std_listener.set_nonblocking(true)?;
            return tokio::net::TcpListener::from_std(std_listener);
        }
    };
    use socket2::{Domain, Protocol, Socket, Type};
    let domain = Domain::for_address(sockaddr);
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    if let Err(e) = socket.set_tcp_nodelay(true) {
        tracing::trace!(error = %e, "listener TCP_NODELAY failed");
    }
    #[cfg(target_os = "linux")]
    enable_tcp_defer_accept(&socket);
    socket.set_reuse_address(true)?;
    #[cfg(all(unix, not(any(target_os = "solaris", target_os = "illumos"))))]
    if reuse_port {
        let _ = socket.set_reuse_port(true);
    }
    socket.bind(&sockaddr.into())?;
    socket.listen(backlog)?;
    socket.set_nonblocking(true)?;
    tokio::net::TcpListener::from_std(socket.into())
}

/// One place that tunes every established data socket: `TCP_NODELAY`,
/// `TCP_QUICKACK` (Linux) and `SO_KEEPALIVE`.
///
/// Liveness belongs to the transport, not the protocol: a data connection has
/// no application-level idle heartbeat or idle timeout. `SO_KEEPALIVE` keeps
/// the client→server NAT/firewall mapping warm and discovers a silently dead
/// peer within about a minute (30s idle, probes every 10s, 3 retries on
/// platforms that support them) — including for *attached* connections, which
/// the old PING/IDLE_MAX scheme never covered. All best-effort: a failure is
/// traced but never fails the connection.
pub fn tune_tcp(stream: &tokio::net::TcpStream) {
    // The listening socket now sets TCP_NODELAY (Linux inherits it to accepted
    // sockets), but keep the per-socket call as a portable safety net for
    // platforms/kernels that do not inherit it — do not gamble on it.
    let _ = stream.set_nodelay(true);
    #[cfg(target_os = "linux")]
    {
        let sref = socket2::SockRef::from(stream);
        let _ = sref.set_tcp_quickack(true);
    }
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(30))
        .with_interval(Duration::from_secs(10));
    #[cfg(not(any(windows, target_vendor = "apple")))]
    let keepalive = keepalive.with_retries(3);
    let sref = socket2::SockRef::from(stream);
    if let Err(e) = sref.set_tcp_keepalive(&keepalive) {
        tracing::trace!(error = %e, "set SO_KEEPALIVE failed");
    }
}

/// Copy `r` → `w` with a reused 64 KiB buffer, reporting progress via `act`.
async fn copy_dir<R, W>(mut r: R, mut w: W, act: Arc<AtomicU64>, bytes: Arc<AtomicU64>) -> u64
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = match r.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        if w.write_all(&buf[..n]).await.is_err() {
            break;
        }
        act.store(now_ms(), Ordering::Relaxed);
        bytes.fetch_add(n as u64, Ordering::Relaxed);
        tracing::trace!(n, total, "copy_dir forwarded");
        total += n as u64;
    }
    let _ = w.shutdown().await;
    total
}

/// Bidirectional copy that stops as soon as `cancel` fires (or either side
/// finishes). Used for raw passthrough tunnels.
pub async fn copy_bidirectional_cancellable<A, B>(
    a: A,
    b: B,
    cancel: tokio_util::sync::CancellationToken,
) -> io::Result<(u64, u64)>
where
    A: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    B: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (ar, aw) = tokio::io::split(a);
    let (br, bw) = tokio::io::split(b);
    let act = Arc::new(AtomicU64::new(now_ms()));
    let a_to_b = Arc::new(AtomicU64::new(0));
    let b_to_a = Arc::new(AtomicU64::new(0));
    let (act1, act2) = (act.clone(), act.clone());
    let (cnt1, cnt2) = (a_to_b.clone(), b_to_a.clone());
    // One direction reaching EOF only half-closes the opposite write end
    // (copy_dir does that); the other direction keeps relaying until EOF.
    // Only `cancel` aborts both.
    let (done1_tx, mut done1_rx) = oneshot::channel();
    let (done2_tx, mut done2_rx) = oneshot::channel();
    let t1 = tokio::spawn(async move {
        copy_dir(ar, bw, act1, cnt1).await;
        let _ = done1_tx.send(());
    });
    let t2 = tokio::spawn(async move {
        copy_dir(br, aw, act2, cnt2).await;
        let _ = done2_tx.send(());
    });
    let mut a_done = false;
    let mut b_done = false;
    let mut cancelled = false;
    loop {
        tokio::select! {
            _ = &mut done1_rx, if !a_done => a_done = true,
            _ = &mut done2_rx, if !b_done => b_done = true,
            _ = cancel.cancelled() => { cancelled = true; break; }
        }
        if cancelled || (a_done && b_done) {
            break;
        }
    }
    if cancelled {
        t1.abort();
        t2.abort();
    }
    let a_to_b = a_to_b.load(Ordering::Relaxed);
    let b_to_a = b_to_a.load(Ordering::Relaxed);
    tracing::debug!(a_to_b, b_to_a, cancelled, "cancellable copy finished");
    Ok((a_to_b, b_to_a))
}

/// Bidirectional copy with an idle timeout. Returns `(a_to_b, b_to_a)`.
pub async fn copy_bidirectional_idle<A, B>(a: A, b: B, idle: Duration) -> io::Result<(u64, u64)>
where
    A: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    B: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (ar, aw) = tokio::io::split(a);
    let (br, bw) = tokio::io::split(b);
    let activity = Arc::new(AtomicU64::new(now_ms()));
    let a_to_b = Arc::new(AtomicU64::new(0));
    let b_to_a = Arc::new(AtomicU64::new(0));
    let (act1, act2) = (activity.clone(), activity.clone());
    let (cnt1, cnt2) = (a_to_b.clone(), b_to_a.clone());
    let (done1_tx, mut done1_rx) = oneshot::channel();
    let (done2_tx, mut done2_rx) = oneshot::channel();
    let t1 = tokio::spawn(async move {
        copy_dir(ar, bw, act1, cnt1).await;
        let _ = done1_tx.send(());
    });
    let t2 = tokio::spawn(async move {
        copy_dir(br, aw, act2, cnt2).await;
        let _ = done2_tx.send(());
    });

    let idle_ms = idle.as_millis() as u64;
    let check = (idle_ms / 4).clamp(50, 5000);
    let mut a_done = false;
    let mut b_done = false;
    let mut idle_expired = false;
    loop {
        tokio::select! {
            _ = &mut done1_rx, if !a_done => a_done = true,
            _ = &mut done2_rx, if !b_done => b_done = true,
            _ = tokio::time::sleep(Duration::from_millis(check)) => {
                if now_ms().saturating_sub(activity.load(Ordering::Relaxed)) > idle_ms {
                    idle_expired = true;
                    break;
                }
            }
        }
        if (a_done && b_done) || idle_expired {
            break;
        }
    }
    if idle_expired {
        t1.abort();
        t2.abort();
    }
    Ok((
        a_to_b.load(Ordering::Relaxed),
        b_to_a.load(Ordering::Relaxed),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn listener_sets_nodelay_and_defer_accept() {
        use std::os::fd::AsRawFd;
        let listener = bind_listener_socket("127.0.0.1:0", 16, false).expect("bind listener");
        let fd = listener.as_raw_fd();
        let mut nodelay: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_NODELAY,
                &mut nodelay as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        assert_eq!(rc, 0, "getsockopt TCP_NODELAY");
        assert_eq!(
            nodelay, 1,
            "listener must carry TCP_NODELAY for inheritance"
        );
        let mut defer: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_DEFER_ACCEPT,
                &mut defer as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        assert_eq!(rc, 0, "getsockopt TCP_DEFER_ACCEPT");
        assert_eq!(defer, 1, "listener must defer accept until first data");
    }

    #[test]
    fn hex_helpers() {
        let a = random_hex16();
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(random_hex(32).len(), 64);
        assert_ne!(random_hex16(), random_hex16());
    }

    #[tokio::test]
    async fn tune_tcp_enables_keepalive_on_a_live_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dial = tokio::spawn(async move { tokio::net::TcpStream::connect(addr).await.unwrap() });
        let (server, _) = listener.accept().await.unwrap();
        let client = dial.await.unwrap();
        tune_tcp(&server);
        tune_tcp(&client);
        assert!(
            socket2::SockRef::from(&server).keepalive().unwrap(),
            "server side must have SO_KEEPALIVE"
        );
        assert!(
            socket2::SockRef::from(&client).keepalive().unwrap(),
            "client side must have SO_KEEPALIVE"
        );
    }
}
