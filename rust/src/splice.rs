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
    use std::fs::File;
    use std::io::{self, Read, Seek, SeekFrom, Write};
    use std::os::fd::{AsRawFd, FromRawFd, RawFd};
    use std::sync::Arc;
    use std::thread;
    use std::time::Instant;

    use tokio::io::unix::AsyncFd;
    use tokio::sync::oneshot;
    use tokio_util::sync::CancellationToken;

    const FLAGS: u32 = libc::SPLICE_F_NONBLOCK | libc::SPLICE_F_MOVE;

    /// Errors from `splice_bidirectional`. `Alloc` means the relay pipes could
    /// not be set up *before* any byte moved; the caller may safely fall back
    /// to the userspace copy. `Io` is a failure inside the transfer and ends
    /// the relay.
    pub enum RelaySpliceError {
        Alloc(io::Error),
        Io(io::Error),
    }

    impl From<io::Error> for RelaySpliceError {
        fn from(e: io::Error) -> Self {
            Self::Io(e)
        }
    }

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

    fn new_pipe() -> io::Result<(OwnedFd, OwnedFd, usize)> {
        let mut fds = [0i32; 2];
        // Safety: pipe2 hands us two fresh fds.
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // Ask for the real target (1 MiB), not the current default: the old
        // code passed the default size back to F_SETPIPE_SZ, so it never
        // enlarged anything. EPERM / pipe-max-size at startup is harmless:
        // the auto mode decides whether the smaller pipe still wins. But if
        // the startup probe *could* enlarge and this resize is denied, the
        // per-user pipe page budget (fs.pipe-user-pages-soft, shared across
        // processes of the same uid) has been exhausted mid-life — a relay
        // splicing through the default-size pipe then crawls (page-sized
        // moves), so signal the caller to fall back to the copy loop.
        // Safety: fds[1] is a valid pipe end we own.
        let resize = unsafe {
            libc::fcntl(
                fds[1],
                libc::F_SETPIPE_SZ,
                super::TARGET_PIPE_CAPACITY as libc::c_int,
            )
        };
        if resize < 0 && super::resize_ok() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "relay pipe resize denied: pipe page budget exhausted",
            ));
        }
        // The kernel may cap or refuse the request; use the actual capacity
        // for this pipe's splice calls, widened by the mode policy.
        // Safety: fds[1] is still a valid pipe end.
        let effective = unsafe { libc::fcntl(fds[1], libc::F_GETPIPE_SZ) };
        // If F_GETPIPE_SZ is unavailable (some sandboxes), a larger splice
        // length is harmless: the kernel simply moves what the pipe can hold.
        let capacity = if effective > 0 {
            effective as usize
        } else {
            super::TARGET_PIPE_CAPACITY
        };
        Ok((
            OwnedFd(fds[0]),
            OwnedFd(fds[1]),
            super::chunk_for(capacity).max(1),
        ))
    }

    // -----------------------------------------------------------------------
    // Auto-mode micro-benchmark (one process-wide probe, never per connection)
    //
    // Parameters are fixed on purpose: 256 KiB total in 128 KiB blocks, 2 runs
    // each, minimum time wins. This only runs when the pipe-capacity probe is
    // untrustworthy (effective < 64 KiB), so it stays off the normal startup
    // path; on the fallback path it is still only a few milliseconds. Both
    // paths read the same memfd source and drain into the same AF_UNIX
    // socketpair, so the only difference is splice(2) vs the 64 KiB userspace
    // copy buffer used by `util::copy_dir`.
    // -----------------------------------------------------------------------

    const BENCH_TOTAL: usize = 256 * 1024;
    const BENCH_CHUNK: usize = 128 * 1024;
    const BENCH_RUNS: usize = 2;
    const BENCH_COPY_BUF: usize = 64 * 1024;

    fn make_source() -> io::Result<File> {
        let name = b"pierce-splice-bench\0";
        // Safety: the name is a valid NUL-terminated C string.
        let fd =
            unsafe { libc::memfd_create(name.as_ptr() as *const libc::c_char, libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // Safety: fd is a fresh memfd owned by this File from here on.
        let mut f = unsafe { File::from_raw_fd(fd) };
        let block = [0u8; 64 * 1024];
        let mut left = BENCH_TOTAL;
        while left > 0 {
            let n = left.min(block.len());
            f.write_all(&block[..n])?;
            left -= n;
        }
        f.seek(SeekFrom::Start(0))?;
        Ok(f)
    }

    fn socketpair() -> io::Result<(File, File)> {
        let mut sv = [0i32; 2];
        // Safety: sv is a valid two-element array for socketpair.
        let rc = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                0,
                sv.as_mut_ptr(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // Safety: both fds are fresh and owned by the returned Files.
        Ok(unsafe { (File::from_raw_fd(sv[0]), File::from_raw_fd(sv[1])) })
    }

    fn bench_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0i32; 2];
        // Safety: pipe2 hands us two fresh fds.
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // Same resize request as the relay's `new_pipe`; failure is harmless.
        // Safety: fds[1] is a valid pipe end.
        let _ = unsafe {
            libc::fcntl(
                fds[1],
                libc::F_SETPIPE_SZ,
                super::TARGET_PIPE_CAPACITY as libc::c_int,
            )
        };
        Ok((OwnedFd(fds[0]), OwnedFd(fds[1])))
    }

    fn drain_to_eof(mut f: File) {
        let mut buf = [0u8; BENCH_COPY_BUF];
        loop {
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }

    fn bench_splice_once() -> io::Result<u64> {
        let src = make_source()?;
        let (pipe_r, pipe_w) = bench_pipe()?;
        let (sink_w, sink_r) = socketpair()?;
        let drain = thread::spawn(move || drain_to_eof(sink_r));
        let start = Instant::now();
        loop {
            // One fill per iteration, bounded by BENCH_CHUNK. The pipe may be
            // smaller (8 KiB in a sandbox), so never loop here: filling it
            // without draining would block forever on a blocking pipe.
            // Safety: all fds are valid and owned for this call.
            let rc = unsafe {
                libc::splice(
                    src.as_raw_fd(),
                    std::ptr::null_mut(),
                    pipe_w.as_raw_fd(),
                    std::ptr::null_mut(),
                    BENCH_CHUNK,
                    libc::SPLICE_F_MOVE,
                )
            };
            if rc < 0 {
                let err = io::Error::last_os_error();
                drop(sink_w);
                let _ = drain.join();
                return Err(err);
            }
            if rc == 0 {
                break;
            }
            let mut left = rc as usize;
            while left > 0 {
                // Safety: same as above.
                let rc = unsafe {
                    libc::splice(
                        pipe_r.as_raw_fd(),
                        std::ptr::null_mut(),
                        sink_w.as_raw_fd(),
                        std::ptr::null_mut(),
                        left,
                        libc::SPLICE_F_MOVE,
                    )
                };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    drop(sink_w);
                    let _ = drain.join();
                    return Err(err);
                }
                if rc == 0 {
                    break;
                }
                left -= rc as usize;
            }
        }
        let elapsed = start.elapsed();
        drop(sink_w);
        let _ = drain.join();
        Ok(elapsed.as_micros().max(1) as u64)
    }

    fn bench_copy_once() -> io::Result<u64> {
        let mut src = make_source()?;
        let (mut sink_w, sink_r) = socketpair()?;
        let drain = thread::spawn(move || drain_to_eof(sink_r));
        let mut buf = vec![0u8; BENCH_COPY_BUF];
        let start = Instant::now();
        let mut remaining = BENCH_TOTAL;
        while remaining > 0 {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            sink_w.write_all(&buf[..n])?;
            remaining -= n.min(remaining);
        }
        let elapsed = start.elapsed();
        drop(sink_w);
        let _ = drain.join();
        Ok(elapsed.as_micros().max(1) as u64)
    }

    fn min_of(mut run: impl FnMut() -> io::Result<u64>) -> io::Result<u64> {
        let mut best = u64::MAX;
        for _ in 0..BENCH_RUNS {
            best = best.min(run()?);
        }
        Ok(best)
    }

    /// Minimum splice / copy time over [`BENCH_RUNS`] runs. `None` copy time
    /// means the copy benchmark itself failed (result uncertain → keep copy).
    pub(super) fn bench() -> Result<(u64, Option<u64>), String> {
        let splice = min_of(bench_splice_once).map_err(|e| e.to_string())?;
        let copy = min_of(bench_copy_once).ok();
        Ok((splice, copy))
    }

    async fn splice_one_way(
        src: &AsyncFd<OwnedFd>,
        dst: &AsyncFd<OwnedFd>,
        pipe_r: OwnedFd,
        pipe_w: OwnedFd,
        chunk: usize,
        cancel: &CancellationToken,
        on_bytes: Arc<dyn Fn(u64) + Send + Sync>,
    ) -> io::Result<u64> {
        let mut total = 0u64;
        loop {
            // 1. socket → pipe. One splice per iteration, never more than the
            // pipe can hold: looping to fill a larger `want` would spin on
            // `readable()` (the socket stays readable while the pipe is full)
            // and starve the runtime.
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
                            chunk,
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
                    Err(_would_block) => {
                        // Let other tasks run even if readiness is re-armed
                        // immediately by the level-triggered reactor.
                        tokio::task::yield_now().await;
                        continue;
                    }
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
                    Err(_would_block) => {
                        tokio::task::yield_now().await;
                        continue;
                    }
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
    ) -> Result<(u64, u64), RelaySpliceError> {
        let a = Arc::new(dup_async(a_fd)?);
        let b = Arc::new(dup_async(b_fd)?);
        // Both sides of the reactor registration only need to be alive while
        // the tasks run; keep the Arc clones in the tasks.
        let (a1, b1, c1) = (a.clone(), b.clone(), cancel.clone());
        let (a2, b2, c2) = (a.clone(), b.clone(), cancel.clone());
        // Allocate both relay pipes *before* spawning any task: if the budget
        // is exhausted (see `new_pipe`) nothing has moved yet and the caller
        // can fall back to the copy loop safely.
        let (p1r, p1w, chunk1) = new_pipe().map_err(RelaySpliceError::Alloc)?;
        let (p2r, p2w, chunk2) = new_pipe().map_err(RelaySpliceError::Alloc)?;
        // A direction reaching EOF half-closes the opposite write end inside
        // `splice_one_way`; keep relaying the other direction until EOF.
        // Only `cancel` aborts both directions.
        let (done1_tx, mut done1_rx) = oneshot::channel();
        let (done2_tx, mut done2_rx) = oneshot::channel();
        let t1 = tokio::spawn(async move {
            let n = splice_one_way(&a1, &b1, p1r, p1w, chunk1, &c1, on_a_to_b)
                .await
                .map_err(RelaySpliceError::Io);
            let _ = done1_tx.send(n);
        });
        let t2 = tokio::spawn(async move {
            let n = splice_one_way(&b2, &a2, p2r, p2w, chunk2, &c2, on_b_to_a)
                .await
                .map_err(RelaySpliceError::Io);
            let _ = done2_tx.send(n);
        });

        let mut a_to_b = 0u64;
        let mut b_to_a = 0u64;
        let mut done1 = false;
        let mut done2 = false;
        let mut cancelled = false;
        loop {
            tokio::select! {
                r = &mut done1_rx, if !done1 => match r {
                    Ok(Ok(n)) => { a_to_b = n; done1 = true; }
                    Ok(Err(RelaySpliceError::Io(e))) => return Err(RelaySpliceError::Io(e)),
                    _ => { done1 = true; }
                },
                r = &mut done2_rx, if !done2 => match r {
                    Ok(Ok(n)) => { b_to_a = n; done2 = true; }
                    Ok(Err(RelaySpliceError::Io(e))) => return Err(RelaySpliceError::Io(e)),
                    _ => { done2 = true; }
                },
                _ = cancel.cancelled() => { cancelled = true; break; }
            }
            if cancelled || (done1 && done2) {
                break;
            }
        }
        if cancelled {
            t1.abort();
            t2.abort();
        }
        Ok((a_to_b, b_to_a))
    }
}

#[cfg(target_os = "linux")]
pub use imp::{splice_bidirectional, RelaySpliceError};

/// Splice is Linux-only; everywhere else the caller keeps the userspace copy.
pub const AVAILABLE: bool = cfg!(target_os = "linux");

pub use crate::tuning::{MIN_PIPE_CAPACITY, TARGET_PIPE_CAPACITY};

/// How the relay chooses between zero-copy `splice(2)` and the userspace
/// copy loop.
///
/// `auto` keeps the historical behaviour (only splice when the kernel gave us
/// a pipe of at least `MIN_PIPE_CAPACITY`). `force` is the diagnostic switch
/// for hosts (containers, mostly) where `F_SETPIPE_SZ` is denied and the
/// effective pipe is only 8 KiB, so `auto` refuses to splice even though the
/// operator wants to measure the forced path. `off` always uses copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpliceMode {
    Auto,
    Force,
    Off,
}

impl SpliceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SpliceMode::Auto => "auto",
            SpliceMode::Force => "force",
            SpliceMode::Off => "off",
        }
    }

    /// Parse the `PIERCE_SPLICE` value. An unknown or empty value falls back
    /// to `auto` so a typo never silently changes the data plane.
    pub fn parse(value: &str) -> SpliceMode {
        match value.trim().to_ascii_lowercase().as_str() {
            "force" => SpliceMode::Force,
            "off" => SpliceMode::Off,
            _ => SpliceMode::Auto,
        }
    }
}

/// The mode this process runs with, read from `PIERCE_SPLICE` once.
pub fn mode() -> SpliceMode {
    static MODE: std::sync::OnceLock<SpliceMode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| SpliceMode::parse(&std::env::var("PIERCE_SPLICE").unwrap_or_default()))
}

/// Pure decision rule with an injected pipe capacity for the static modes.
/// `auto` in the live process uses [`auto_decision`] on measured times; the
/// `Auto` branch here is only the conservative capacity fallback.
pub fn usable_for(mode: SpliceMode, available: bool, capacity: usize) -> bool {
    match mode {
        SpliceMode::Off => false,
        // `force` only needs the pipe2 probe to work at all; the chunk is then
        // widened to at least 4 KiB so the syscall count stays sane.
        SpliceMode::Force => available && capacity > 0,
        SpliceMode::Auto => available && capacity >= MIN_PIPE_CAPACITY,
    }
}

/// Human-readable reason for the current decision, for logs and the overview.
pub fn reason(mode: SpliceMode, available: bool, capacity: usize, resize_ok: bool) -> &'static str {
    match mode {
        SpliceMode::Off => "off",
        SpliceMode::Force if !available => "splice unavailable on this platform",
        SpliceMode::Force => "forced",
        SpliceMode::Auto if !available => "splice unavailable on this platform",
        SpliceMode::Auto if !resize_ok => "F_SETPIPE_SZ denied",
        SpliceMode::Auto if capacity < MIN_PIPE_CAPACITY => "pipe too small (<64 KiB)",
        SpliceMode::Auto => "ok",
    }
}

/// Chunk size for one `splice` call at a given effective pipe capacity.
///
/// `force` floors the chunk at 4 KiB; the other modes keep the historical
/// "never above the 1 MiB target" behaviour.
pub fn chunk_for_mode(mode: SpliceMode, capacity: usize) -> usize {
    match mode {
        SpliceMode::Force => capacity.max(4096),
        _ => capacity.min(TARGET_PIPE_CAPACITY),
    }
}

/// [`chunk_for_mode`] under the process mode.
pub fn chunk_for(capacity: usize) -> usize {
    chunk_for_mode(mode(), capacity)
}

/// Pure "benchmark result → decision" rule, so the policy is testable without
/// running a timing loop. Times are microseconds (minimum of the runs).
///
/// Splice must both succeed and not be slower than copy. A missing copy time
/// means the comparison is inconclusive, so the safe choice (copy) wins.
pub fn auto_decision(splice: Result<u64, String>, copy: Option<u64>) -> (bool, String) {
    match splice {
        Err(e) => (false, format!("splice syscall failed: {e}")),
        Ok(_) if copy.is_none() => (
            false,
            "copy benchmark produced no data; keeping copy".to_string(),
        ),
        Ok(s) => {
            let c = copy.unwrap_or(u64::MAX);
            if s <= c {
                (
                    true,
                    format!("splice measured faster ({s} µs vs copy {c} µs)"),
                )
            } else {
                (
                    false,
                    format!("copy measured faster (splice {s} µs vs copy {c} µs)"),
                )
            }
        }
    }
}

struct AutoOutcome {
    enabled: bool,
    reason: String,
}

/// One process-wide decision for `auto`. The benchmark runs on first use (the
/// startup diagnostics call) and is never repeated per connection.
fn auto_outcome() -> &'static AutoOutcome {
    static OUTCOME: std::sync::OnceLock<AutoOutcome> = std::sync::OnceLock::new();
    OUTCOME.get_or_init(|| {
        if !AVAILABLE {
            return AutoOutcome {
                enabled: false,
                reason: "splice unavailable on this platform".to_string(),
            };
        }
        // A trustworthy, large-enough pipe is the normal fast path: do not
        // spend startup time measuring. Only probe-denied / undersized pipes
        // (containers) fall through to the micro-benchmark.
        let capacity = pipe_capacity();
        if capacity >= MIN_PIPE_CAPACITY {
            return AutoOutcome {
                enabled: true,
                reason: "ok".to_string(),
            };
        }
        #[cfg(target_os = "linux")]
        {
            let (enabled, mut reason) = match imp::bench() {
                Ok((splice_us, copy_us)) => auto_decision(Ok(splice_us), copy_us),
                Err(e) => auto_decision(Err(e), None),
            };
            if enabled && !resize_ok() {
                reason.push_str("; pipe probe denied; benchmark still picked splice");
            }
            AutoOutcome { enabled, reason }
        }
        #[cfg(not(target_os = "linux"))]
        {
            AutoOutcome {
                enabled: false,
                reason: "splice unavailable on this platform".to_string(),
            }
        }
    })
}

/// Cached startup probe: `(effective capacity, whether F_SETPIPE_SZ worked)`.
///
/// This is **not** the system default: the probe first asks for
/// [`TARGET_PIPE_CAPACITY`] (1 MiB) and then reads back what the kernel
/// actually granted. A container that denies `F_SETPIPE_SZ` therefore reports
/// the default (8 KiB here), which keeps [`usable`] honest instead of assuming
/// the default is already large enough.
fn probe_cached() -> (usize, bool) {
    static PROBE: std::sync::OnceLock<(usize, bool)> = std::sync::OnceLock::new();
    *PROBE.get_or_init(probe_pipe_capacity)
}

/// Effective pipe capacity for this process (cached).
pub fn pipe_capacity() -> usize {
    probe_cached().0
}

/// Whether the startup `F_SETPIPE_SZ` request to `TARGET_PIPE_CAPACITY`
/// actually succeeded (and not merely "left the default in place").
pub fn resize_ok() -> bool {
    probe_cached().1
}

#[cfg(target_os = "linux")]
fn probe_pipe_capacity() -> (usize, bool) {
    let mut fds = [0i32; 2];
    // Safety: pipe2 hands us two fresh fds that we close right away.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if rc != 0 {
        return (0, false);
    }
    // Safety: fds[1] is a valid pipe end; a refused resize just leaves the
    // default capacity in place.
    let resize_ok = unsafe {
        libc::fcntl(
            fds[1],
            libc::F_SETPIPE_SZ,
            TARGET_PIPE_CAPACITY as libc::c_int,
        )
    } >= 0;
    // Safety: fds[0] is the read end of the same pipe.
    let cap = unsafe { libc::fcntl(fds[0], libc::F_GETPIPE_SZ) };
    unsafe {
        libc::close(fds[0]);
        libc::close(fds[1]);
    }
    if cap > 0 {
        (cap as usize, resize_ok)
    } else {
        (0, false)
    }
}

#[cfg(not(target_os = "linux"))]
fn probe_pipe_capacity() -> (usize, bool) {
    (0, false)
}

/// Whether the zero-copy relay is worth using on this host under the current
/// `PIERCE_SPLICE` mode. `auto` uses the one-time in-process benchmark.
pub fn usable() -> bool {
    match mode() {
        SpliceMode::Auto => auto_outcome().enabled,
        other => usable_for(other, AVAILABLE, pipe_capacity()),
    }
}

/// Splice state for logs / the bench: what we asked for, what we got, and
/// whether the relay will use it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpliceDiagnostics {
    /// `PIERCE_SPLICE` mode: `auto` | `force` | `off`.
    pub mode: SpliceMode,
    pub requested: usize,
    pub effective: usize,
    pub enabled: bool,
    /// Why the decision went the way it did. `auto` carries the measured µs
    /// numbers (or the splice syscall error); the other modes use [`reason`].
    pub reason: String,
}

/// Probe result in one call. `effective` is the value cached by
/// [`pipe_capacity`] after the startup `F_SETPIPE_SZ` attempt.
pub fn diagnostics() -> SpliceDiagnostics {
    let capacity = pipe_capacity();
    let mode = mode();
    let (enabled, reason) = match mode {
        SpliceMode::Auto => {
            let a = auto_outcome();
            (a.enabled, a.reason.clone())
        }
        other => (
            usable_for(other, AVAILABLE, capacity),
            self::reason(other, AVAILABLE, capacity, resize_ok()).to_string(),
        ),
    };
    SpliceDiagnostics {
        mode,
        requested: TARGET_PIPE_CAPACITY,
        effective: capacity,
        enabled,
        reason,
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_util::sync::CancellationToken;

    #[test]
    fn pipe_probe_matches_usability_and_chunk_bounds() {
        let cap = pipe_capacity();
        // On a host that refuses F_SETPIPE_SZ this is the default (8 KiB
        // here); either way the probe must return a usable positive value.
        assert!(cap > 0, "probe must fall back to the default pipe size");
        let expected = match mode() {
            SpliceMode::Auto => auto_outcome().enabled,
            other => usable_for(other, AVAILABLE, cap),
        };
        assert_eq!(usable(), expected);
        let chunk = chunk_for(cap);
        assert!(chunk <= TARGET_PIPE_CAPACITY.max(4096));
        assert!(chunk <= cap.max(4096));
    }

    #[test]
    fn mode_policy_is_decidable_from_injected_capacity() {
        let big = MIN_PIPE_CAPACITY;
        let small = 8 * 1024;

        // off: never splice, whatever the capacity.
        assert!(!usable_for(SpliceMode::Off, true, big));
        assert!(!usable_for(SpliceMode::Off, true, small));

        // auto: needs the >=64 KiB pipe.
        assert!(usable_for(SpliceMode::Auto, true, big));
        assert!(usable_for(SpliceMode::Auto, true, big + 1));
        assert!(!usable_for(SpliceMode::Auto, true, small));
        assert!(!usable_for(SpliceMode::Auto, false, big));

        // force: only needs the probe to work, even a tiny pipe.
        assert!(usable_for(SpliceMode::Force, true, small));
        assert!(usable_for(SpliceMode::Force, true, big));
        assert!(!usable_for(SpliceMode::Force, false, big));
        assert!(!usable_for(SpliceMode::Force, true, 0));

        // force floors the chunk at 4 KiB; auto/off stay bounded by target.
        assert_eq!(chunk_for_mode(SpliceMode::Force, small), small);
        assert_eq!(chunk_for_mode(SpliceMode::Force, 0), 4096);
        assert_eq!(
            chunk_for_mode(SpliceMode::Force, TARGET_PIPE_CAPACITY),
            TARGET_PIPE_CAPACITY
        );
        assert_eq!(chunk_for_mode(SpliceMode::Auto, small), small);
        assert_eq!(
            chunk_for_mode(SpliceMode::Auto, TARGET_PIPE_CAPACITY * 2),
            TARGET_PIPE_CAPACITY
        );
    }

    #[test]
    fn auto_benchmark_decision_picks_the_measured_winner() {
        // Splice faster: enable and say so with both numbers.
        let (on, why) = auto_decision(Ok(120), Some(200));
        assert!(on, "{why}");
        assert!(why.contains("splice measured faster"), "{why}");
        assert!(why.contains("120 µs") && why.contains("200 µs"), "{why}");

        // Equal times still prefer splice (it is the zero-copy path).
        assert!(auto_decision(Ok(200), Some(200)).0);

        // Copy faster: disable.
        let (on, why) = auto_decision(Ok(300), Some(200));
        assert!(!on, "{why}");
        assert!(why.contains("copy measured faster"), "{why}");

        // Splice syscall error: disable with the OS error in the reason.
        let (on, why) = auto_decision(Err("EPERM".into()), Some(200));
        assert!(!on, "{why}");
        assert!(why.contains("splice syscall failed: EPERM"), "{why}");

        // No copy data: inconclusive, keep the safe copy path.
        let (on, why) = auto_decision(Ok(100), None);
        assert!(!on, "{why}");
        assert!(why.contains("no data"), "{why}");
    }

    #[test]
    fn auto_diagnostics_explain_the_measured_choice() {
        let d = diagnostics();
        eprintln!("splice diagnostics: {d:?}");
        assert!(!d.reason.is_empty());
        if d.mode == SpliceMode::Auto {
            assert_eq!(d.enabled, auto_outcome().enabled);
            assert_eq!(d.reason, auto_outcome().reason);
        }
    }

    #[test]
    fn mode_parse_accepts_the_documented_values() {
        assert_eq!(SpliceMode::parse(""), SpliceMode::Auto);
        assert_eq!(SpliceMode::parse("auto"), SpliceMode::Auto);
        assert_eq!(SpliceMode::parse("FORCE"), SpliceMode::Force);
        assert_eq!(SpliceMode::parse("off"), SpliceMode::Off);
        assert_eq!(SpliceMode::parse("nonsense"), SpliceMode::Auto);
    }

    #[test]
    fn reason_explains_the_decision() {
        assert_eq!(reason(SpliceMode::Off, true, 1 << 20, true), "off");
        assert_eq!(reason(SpliceMode::Force, true, 8192, false), "forced");
        assert_eq!(
            reason(SpliceMode::Auto, true, 8192, false),
            "F_SETPIPE_SZ denied"
        );
        assert_eq!(
            reason(SpliceMode::Auto, true, 8192, true),
            "pipe too small (<64 KiB)"
        );
        assert_eq!(reason(SpliceMode::Auto, true, 1 << 20, true), "ok");
    }

    #[test]
    fn diagnostics_report_the_cached_probe() {
        let d = diagnostics();
        assert_eq!(d.mode, mode());
        assert_eq!(d.requested, TARGET_PIPE_CAPACITY);
        assert_eq!(d.effective, pipe_capacity());
        assert_eq!(d.enabled, usable());
        if d.mode == SpliceMode::Auto {
            assert_eq!(d.reason, auto_outcome().reason);
        } else {
            assert_eq!(
                d.reason,
                reason(d.mode, AVAILABLE, d.effective, resize_ok()).to_string()
            );
        }
    }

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
