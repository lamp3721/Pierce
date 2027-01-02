//! Data-plane tuning constants, in one place.
//!
//! Every constant carries its "what breaks if you change it" note (same habit
//! as ProxyDeck's `tuning.rs`) so values do not silently drift apart in
//! `splice.rs` / `tls.rs` / `forward.rs` / `server/mod.rs`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// rustls send-buffer limit per connection (ProxyDeck `TLS_BUF_LIMIT`).
///
/// rustls defaults to 64 KiB: a bulk TLS write becomes one syscall per 64 KiB
/// and then waits for the socket to drain (throughput capped at 64 KiB / RTT).
/// 512 KiB lets one pump batch several TLS records before the syscall.
/// rustls 0.23 exposes the limit on `ConnectionCommon`, so the handshake
/// helpers apply it via `accept_with` / `connect_with`, not on the config.
pub const TLS_BUF_LIMIT: usize = 512 * 1024;

/// Target pipe capacity for `splice(2)` relay pipes.
///
/// The kernel default pipe is only 64 KiB (containers can be 8 KiB), and one
/// `splice` call can never move more than the pipe capacity. Without asking
/// for a larger pipe, every syscall pair moves only the default size and the
/// zero-copy path is capped at that rate. The kernel may cap this (via
/// `/proc/sys/fs/pipe-max-size`) or refuse it (container EPERM); the probe
/// reads back what actually took effect.
pub const TARGET_PIPE_CAPACITY: usize = 1024 * 1024;

/// Minimum effective pipe capacity for `splice(2)` to beat the copy loop.
///
/// A `splice` call cannot move more than the pipe capacity; at 8 KiB it takes
/// 8x the syscall rate of a 64 KiB `read`/`write` loop, so the relay must fall
/// back to userspace copy instead of using splice.
pub const MIN_PIPE_CAPACITY: usize = 64 * 1024;

/// HTTP/1.1 request-header read timeout for L7 connections (ProxyDeck
/// `HEADER_READ_TIMEOUT`).
///
/// Without a bound (or with the 30 s default), a slowloris / half-open peer
/// holds a work connection borrowed from the pool indefinitely, turning a
/// latency problem into pool exhaustion. 15 s matches ProxyDeck.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);

/// HTTP/2 keep-alive PING interval for L7 connections.
///
/// With no keep-alive, an idle browser→Server h2 connection can be silently
/// reaped by a NAT/firewall and only fail on the next write. 30 s probes the
/// peer before that happens.
pub const H2_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// HTTP/2 per-stream initial flow-control window (8 MiB).
///
/// hyper's default stream window is ~1 MiB; on a high-RTT link throughput is
/// capped at window / RTT. 8 MiB lets a single stream fill the BDP.
pub const H2_INITIAL_STREAM_WINDOW: u32 = 8 * 1024 * 1024;

/// HTTP/2 connection-level initial flow-control window (32 MiB).
///
/// The connection window aggregates all streams; leaving it small makes
/// concurrent streams block each other. 32 MiB = four 8 MiB streams of
/// headroom.
pub const H2_INITIAL_CONNECTION_WINDOW: u32 = 32 * 1024 * 1024;

/// HTTP/2 maximum frame size (64 KiB).
///
/// The 16 KiB default multiplies frame header/scheduling overhead 4x for
/// uploads and large bodies. 64 KiB is the common upper value h2 peers accept.
pub const H2_MAX_FRAME_SIZE: u32 = 64 * 1024;

/// HTTP/2 per-stream send buffer cap (4 MiB).
///
/// hyper's default send buffer is ~400 KiB; a large response stream gets
/// back-pressured early. 4 MiB allows enough body in flight without unbounded
/// per-stream memory.
pub const H2_MAX_SEND_BUF_SIZE: usize = 4 * 1024 * 1024;

/// Maximum accept loops per entry listener.
///
/// The old cap of 4 leaves entry accepts under-served on machines with more
/// cores; 8 lets multi-core traffic spread out without spawning an excessive
/// number of idle loops (and SO_REUSEPORT listeners) on very large machines.
pub const ACCEPT_LOOPS_MAX: usize = 8;

/// Buffer a request body up to this size and send it as one `Full<Bytes>`.
///
/// Streaming a tiny body through hyper costs extra frames/wakes; 64 KiB is
/// small enough to read into memory without a real cost and covers the typical
/// JSON/form API request. Larger, chunked or `Expect: 100-continue` bodies keep
/// the streaming path so semantics (backpressure, no pre-read) are unchanged.
pub const SMALL_REQUEST_BODY_MAX: usize = 64 * 1024;

/// Upper bound for reading a small request body before forwarding it.
///
/// Without it a client could send `Content-Length: 64K` and stall the upload
/// forever while holding an L7 connection (and its public permit).
pub const SMALL_REQUEST_BODY_READ_TIMEOUT: Duration = Duration::from_secs(15);

/// Runtime gate for per-connection byte/request counters (`PIERCE_STATS=0`).
///
/// Counting is useful for the console but costs a branch per poll; deployments
/// that only care about throughput can turn it off without rebuilding. Read
/// once per connection (and once at startup for the global switch); when off,
/// the wrappers skip their local accumulators entirely.
pub static STATS_ENABLED: AtomicBool = AtomicBool::new(true);

/// Initialise the stats gate from `PIERCE_STATS` (0 = off, anything else = on).
pub fn init_stats_enabled() {
    let enabled = std::env::var("PIERCE_STATS")
        .map(|v| v.trim() != "0")
        .unwrap_or(true);
    STATS_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Is stats collection enabled in this process?
pub fn stats_enabled() -> bool {
    STATS_ENABLED.load(Ordering::Relaxed)
}

#[cfg(test)]
pub fn set_stats_enabled(enabled: bool) {
    STATS_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Maximum concurrent downstream (public) connections, default 4096.
///
/// Without a gate, every `accept` spawns a task and holds an FD; a slow client
/// or an `ab -k` run can exhaust the process FD limit and starve everyone. The
/// permit is tied to connection lifetime and a connection idle beyond
/// [`PUBLIC_IDLE_SEC`] closes and returns it. Override for tests with
/// `PIERCE_MAX_PUBLIC_CONNS`.
pub const PUBLIC_MAX_CONNS: usize = 4096;

/// Idle timeout for a downstream connection before its permit is reclaimed.
///
/// Only **idle** connections are closed (no request/response bytes for this
/// long): long-lived active connections and streams keep their permit. A
/// lifetime-based cap would kill healthy long connections. Override with
/// `PIERCE_PUBLIC_IDLE_SEC` (0 disables the idle reaper).
pub const PUBLIC_IDLE_SEC: u64 = 120;

/// Maximum concurrent upstream connections per `(client, tunnel)`, default 64.
///
/// The work pool bounds connections per client, but a single busy tunnel could
/// otherwise take every work connection and starve the client's other tunnels
/// (the frp client-level shared-pool mistake). Override with
/// `PIERCE_UPSTREAM_MAX_PER_TUNNEL`.
pub const UPSTREAM_MAX_PER_TUNNEL: usize = 64;

/// How long a request waits for a per-tunnel upstream permit before returning
/// an explicit 503 "upstream busy" (and counting it).
///
/// Under sustained overload some requests must eventually fail visibly instead
/// of waiting forever; 5 s is long enough for a short request wave to drain
/// and far below frp's 20–60 s head-of-line blocking window. Override with
/// `PIERCE_UPSTREAM_PERMIT_WAIT_SEC`.
pub const UPSTREAM_PERMIT_WAIT: Duration = Duration::from_secs(5);

/// One h2 stream per this many `pool_max` upstream slots (default `pool_max/2`).
///
/// h2's default 200 concurrent streams lets a single browser connection open
/// 200 upstream connections, exhausting the work pool and turning the excess
/// into 502s. `pool_max / 2` leaves headroom for multiple connections while
/// making the h2 client queue extra streams instead of failing them.
pub const H2_STREAMS_PER_POOL_SLOT: u32 = 2;

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default)
}

/// Effective downstream connection cap (env override for tests/ops).
pub fn public_max_conns() -> usize {
    env_usize("PIERCE_MAX_PUBLIC_CONNS", PUBLIC_MAX_CONNS)
}

/// Effective per-tunnel upstream connection cap.
pub fn upstream_max_per_tunnel() -> usize {
    env_usize("PIERCE_UPSTREAM_MAX_PER_TUNNEL", UPSTREAM_MAX_PER_TUNNEL)
}

/// Effective public idle timeout; `None` when disabled (`PIERCE_PUBLIC_IDLE_SEC=0`).
pub fn public_idle_timeout() -> Option<Duration> {
    let secs = std::env::var("PIERCE_PUBLIC_IDLE_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(PUBLIC_IDLE_SEC);
    if secs == 0 {
        None
    } else {
        Some(Duration::from_secs(secs))
    }
}

/// Effective wait for a per-tunnel upstream permit before 503.
pub fn upstream_permit_wait() -> Duration {
    let ms = std::env::var("PIERCE_UPSTREAM_PERMIT_WAIT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .map(Duration::from_millis);
    ms.unwrap_or(UPSTREAM_PERMIT_WAIT)
}

/// How long a borrow waits for a fresh work connection when the pool is empty.
///
/// frp's pool asks the client for a new work connection and waits up to 10 s
/// before failing; 5 s is long enough for a local dial + TLS/HTTP handshake on
/// a slow link, while still failing a browser request well before its own
/// timeout. Waiting is event-driven (`Pool::refill_notify`), not polling.
pub const BORROW_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum simultaneous borrow waiters per client. Past this, new requests
/// fail immediately (`pool busy`) instead of piling up and timing out in a
/// thundering herd.
pub const BORROW_MAX_WAITERS: u32 = 256;

/// Control-connection reconnect backoff ceiling (starts at 1 s).
pub const CONTROL_RECONNECT_MAX_SEC: u64 = 5;

/// Work-connection dial failure backoff ceiling (starts at 500 ms).
pub const WORK_RECONNECT_MAX_MS: u64 = 5_000;

/// Control heartbeat is considered dead after `max(heartbeat*2, 20 s)`
/// without any frame (default heartbeat 15 s -> 30 s).
pub const HEARTBEAT_MISSES: u64 = 2;
pub const HEARTBEAT_MIN_TIMEOUT_SEC: u64 = 20;

/// Control-connection dead threshold: `max(heartbeat*2, 20 s)`.
pub fn heartbeat_dead_after_ms(heartbeat_sec: u64) -> u64 {
    heartbeat_sec
        .max(1)
        .saturating_mul(HEARTBEAT_MISSES)
        .max(HEARTBEAT_MIN_TIMEOUT_SEC)
        .saturating_mul(1000)
}

/// Handshake budget for `side=http backend=tls` upstream connections.
///
/// Mirrors the client's local dial timeout (5 s) plus TLS headroom: a hung
/// intranet endpoint must become a 502, never hold a per-tunnel upstream quota
/// permit forever.
pub const UPSTREAM_TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Background sweep interval for the `mode=http` reuse pool.
///
/// Idle upstream connections are only known to be stale when someone next
/// touches the pool; without a sweep a cold tunnel keeps those FDs (and the
/// upstream sockets) until the next request. 10 s bounds the extra lifetime to
/// roughly [`REUSE_IDLE_SEC`]-plus-10 s without a per-request scan.
pub const REUSE_REAP_INTERVAL: Duration = Duration::from_secs(10);

/// How long a `NEED_WORK` batch may stay unregistered before we suspect a
/// failed local dial (the client's own dial timeout is 5 s) and re-send the
/// still-missing amount.
pub const REFILL_REPAIR_AFTER: Duration = Duration::from_secs(5);

/// Check cadence for pending `NEED_WORK` batches (the repair timer).
pub const REFILL_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// Maximum number of repairs for one pending batch before we stop re-sending
/// (and log once) — a dead client must not turn into an endless NEED_WORK loop.
pub const REFILL_MAX_REPAIRS: u8 = 3;

/// Idle cutoff for parked `mode=http` upstream connections in the reuse pool.
/// Matches the lazy `REUSE_IDLE` used on take/put, now also enforced by the
/// periodic reaper. Kept here so the reaper interval and idle window live
/// together; `pool.rs` re-exports it.
pub const REUSE_IDLE_SEC: u64 = 60;
