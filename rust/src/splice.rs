//! Zero-copy socket↔socket relay with Linux `splice(2)`.
//!
//! A single `splice` call can only move bytes between a pipe and a socket, so
//! each direction owns one pipe: `splice(src → pipe)` then `splice(pipe → dst)`.
//! The pipe is drained completely after every fill, which keeps the loop a
//! simple two-step dance instead of bookkeeping partial drains.
//!
//! Readiness comes from `tokio`'s reactor via `AsyncFd` on *dup'd* descriptors,
//! so the original `TcpStream`s stay owned by the caller and simply get dropped
//! when the relay ends.

#[cfg(target_os = "linux")]
mod imp {
    use std::io;
    use std::os::fd::{AsRawFd, RawFd};
    use std::sync::Arc;

    use tokio::io::unix::AsyncFd;
    use tokio_util::sync::CancellationToken;

    /// Chunk size per splice call: never more than the pipe can hold.
    fn chunk() -> usize {
        super::pipe_capacity().clamp(1, 1024 * 1024)
    }
    const FLAGS: u32 = libc::SPLICE_F_NONBLOCK | libc::SPLICE_F_MOVE;

    struct OwnedFd(RawFd);

    impl AsRawFd for OwnedFd {
        fn as_raw_fd(&self) -> RawFd {
            self.0
        }
    }

    impl Drop for OwnedFd {
        fn drop(&mut self) {
            // Safety: the fd is owned by this struct and only closed here.
            unsafe { libc::close(self.0) };
        }
    }

    // `AsyncFd::new` is deprecated in favour of `register`, which needs an
    // already-owned fd type; we wrap a dup'd socket on purpose (the original
    // TcpStream stays owned by the caller).
    #[allow(deprecated)]
    fn dup_async(fd: RawFd) -> io::Result<AsyncFd<OwnedFd>> {
        // Safety: fd is a live socket owned by the caller for the whole relay.
        let d = unsafe { libc::dup(fd) };
        if d < 0 {
            return Err(io::Error::last_os_error());
        }
        // `new` registers for READABLE|WRITABLE, which is exactly what the
        // splice loop waits for on both sockets.
        AsyncFd::new(OwnedFd(d))
    }

    fn new_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0i32; 2];
        // Safety: pipe2 hands us two fresh fds.
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // Best effort: a bigger pipe means fewer round trips through the
        // reactor. Failure is harmless (we just keep the default capacity).
        // Safety: fds[1] is a valid pipe end we own.
        let _ = unsafe { libc::fcntl(fds[1], libc::F_SETPIPE_SZ, chunk() as libc::c_int) };
        Ok((OwnedFd(fds[0]), OwnedFd(fds[1])))
    }

    async fn splice_one_way(
        src: &AsyncFd<OwnedFd>,
        dst: &AsyncFd<OwnedFd>,
        cancel: &CancellationToken,
        on_bytes: Arc<dyn Fn(u64) + Send + Sync>,
    ) -> io::Result<u64> {
        let (pipe_r, pipe_w) = new_pipe()?;
        let mut total = 0u64;
        loop {
            // 1. socket → pipe
            let moved = {
                let mut guard = tokio::select! {
                    _ = cancel.cancelled() => return Ok(total),
                    g = src.readable() => g?,
                };
                match guard.try_io(|inner| {
                    // Safety: all fds are valid and non-blocking for this scope.
                    let rc = unsafe {
                        libc::splice(
                            inner.as_raw_fd(),
                            std::ptr::null_mut(),
                            pipe_w.as_raw_fd(),
                            std::ptr::null_mut(),
                            chunk(),
                            FLAGS,
                        )
                    };
                    if rc < 0 {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(rc)
                    }
                }) {
                    Ok(Ok(0)) => break, // EOF on src
                    Ok(Ok(n)) => n as u64,
                    Ok(Err(e)) => return Err(e),
                    Err(_would_block) => continue,
                }
            };
            total += moved;
            on_bytes(moved);

            // 2. pipe → socket, always draining the pipe completely
            let mut left = moved;
            while left > 0 {
                let mut guard = tokio::select! {
                    _ = cancel.cancelled() => return Ok(total),
                    g = dst.writable() => g?,
                };
                match guard.try_io(|inner| {
                    // Safety: same as above.
                    let rc = unsafe {
                        libc::splice(
                            pipe_r.as_raw_fd(),
                            std::ptr::null_mut(),
                            inner.as_raw_fd(),
                            std::ptr::null_mut(),
                            left as usize,
                            FLAGS,
                        )
                    };
                    if rc < 0 {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(rc)
                    }
                }) {
                    Ok(Ok(0)) => return Ok(total), // dst closed
                    Ok(Ok(n)) => left -= n as u64,
                    Ok(Err(e)) => return Err(e),
                    Err(_would_block) => continue,
                }
            }
        }
        // Half-close the destination so the peer sees EOF; the task holding the
        // original stream closes it fully once the other direction ends too.
        let fd = dst.get_ref().as_raw_fd();
        // Safety: fd is still open (owned by dst, which outlives this call).
        unsafe { libc::shutdown(fd, libc::SHUT_WR) };
        Ok(total)
    }

    /// Relay `a` ↔ `b` with `splice(2)`. Returns `(a→b, b→a)` byte counts.
    pub async fn splice_bidirectional(
        a_fd: RawFd,
        b_fd: RawFd,
        cancel: CancellationToken,
        on_a_to_b: Arc<dyn Fn(u64) + Send + Sync>,
        on_b_to_a: Arc<dyn Fn(u64) + Send + Sync>,
    ) -> io::Result<(u64, u64)> {
        let a = Arc::new(dup_async(a_fd)?);
        let b = Arc::new(dup_async(b_fd)?);
        // Both sides of the reactor registration only need to be alive while
        // the tasks run; keep the Arc clones in the tasks.
        let (a1, b1, c1) = (a.clone(), b.clone(), cancel.clone());
        let (a2, b2, c2) = (a.clone(), b.clone(), cancel.clone());
        let mut t1 = tokio::spawn(async move { splice_one_way(&a1, &b1, &c1, on_a_to_b).await });
        let mut t2 = tokio::spawn(async move { splice_one_way(&b2, &a2, &c2, on_b_to_a).await });

        let mut a_to_b = 0u64;
        let mut b_to_a = 0u64;
        tokio::select! {
            r = &mut t1 => a_to_b = r.unwrap_or(Ok(0)).unwrap_or(0),
            r = &mut t2 => b_to_a = r.unwrap_or(Ok(0)).unwrap_or(0),
            _ = cancel.cancelled() => {}
        }
        t1.abort();
        t2.abort();
        Ok((a_to_b, b_to_a))
    }
}

#[cfg(target_os = "linux")]
pub use imp::splice_bidirectional;

/// Splice is Linux-only; everywhere else the caller keeps the userspace copy.
pub const AVAILABLE: bool = cfg!(target_os = "linux");

/// Minimum pipe capacity for `splice` to beat a 64 KiB `read`/`write` loop.
///
/// A `splice` call can never move more than the pipe's capacity, and every
/// 8 KiB it moves costs two syscalls — that is 8× the syscall rate of the
/// copy loop for the same bytes. Container sandboxes that deny
/// `F_SETPIPE_SZ` (EPERM) leave the default pipe at 8 KiB, where splice is
/// measurably *slower* than copying, so the relay picks the copy loop there.
pub const MIN_PIPE_CAPACITY: usize = 64 * 1024;

/// Capacity of a freshly created pipe (cached: it is a system-wide property).
pub fn pipe_capacity() -> usize {
    static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        #[cfg(target_os = "linux")]
        {
            let mut fds = [0i32; 2];
            // Safety: pipe2 hands us two fresh fds that we close right away.
            let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
            if rc != 0 {
                return 0;
            }
            // Safety: fds[0] is a valid pipe end.
            let cap = unsafe { libc::fcntl(fds[0], libc::F_GETPIPE_SZ) };
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            if cap > 0 {
                cap as usize
            } else {
                0
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            0
        }
    })
}

/// Whether the zero-copy relay is worth using on this host.
pub fn usable() -> bool {
    AVAILABLE && pipe_capacity() >= MIN_PIPE_CAPACITY
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_util::sync::CancellationToken;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn splice_moves_bytes_both_ways() {
        let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a = TcpStream::connect(l1.local_addr().unwrap()).await.unwrap();
        let (a_srv, _) = l1.accept().await.unwrap();
        let b = TcpStream::connect(l2.local_addr().unwrap()).await.unwrap();
        let (b_srv, _) = l2.accept().await.unwrap();

        let (fa, fb) = (a_srv.as_raw_fd(), b_srv.as_raw_fd());
        let handle = tokio::spawn(async move {
            let noop: Arc<dyn Fn(u64) + Send + Sync> = Arc::new(|_| {});
            splice_bidirectional(fa, fb, CancellationToken::new(), noop.clone(), noop).await
        });

        let (mut ar, mut aw) = tokio::io::split(a);
        let (mut br, mut bw) = tokio::io::split(b);
        aw.write_all(b"hello").await.unwrap();
        let mut buf = [0u8; 5];
        tokio::time::timeout(std::time::Duration::from_secs(3), br.read_exact(&mut buf))
            .await
            .expect("read timeout")
            .unwrap();
        assert_eq!(&buf, b"hello");

        bw.write_all(b"world").await.unwrap();
        let mut buf2 = [0u8; 5];
        tokio::time::timeout(std::time::Duration::from_secs(3), ar.read_exact(&mut buf2))
            .await
            .expect("read timeout")
            .unwrap();
        assert_eq!(&buf2, b"world");
        drop((ar, aw, br, bw));
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), handle).await;
    }
}
