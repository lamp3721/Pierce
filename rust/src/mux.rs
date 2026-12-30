//! Stream multiplexing over a single tunnel connection (§1.3).
//!
//! One [`MuxCtl`] per TCP connection. The server allocates stream ids
//! (1, 2, 3, … per connection). Every stream has independent per-direction
//! windows (default 4 MiB); a sender may never exceed its window and the
//! receiver returns `WINDOW` increments once it has consumed at least
//! `min(1 MiB, window / 2)` bytes. Because each stream is bounded by its own
//! window, a slow stream can never stall the shared writer or other streams.

use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use bytes::{Buf, Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::mpsc;
use tokio_util::codec::{Decoder, Encoder};

use crate::proto::{
    ConfigPayload, Frame, FrameCodec, FrameType, OpenPayload, MAX_DATA_PAYLOAD,
};
use crate::util::now_ms;

/// Default per-stream window: 4 MiB.
pub const DEFAULT_STREAM_WINDOW: u32 = 4 * 1024 * 1024;
/// Receiver sends a WINDOW update after consuming this many bytes…
const WINDOW_UPDATE_SOFT_LIMIT: usize = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct MuxConfig {
    /// Initial per-stream, per-direction window in bytes.
    pub stream_window: u32,
    /// Whether this side accepts `OPEN` frames (client side = true).
    pub accept_open: bool,
}

impl Default for MuxConfig {
    fn default() -> Self {
        MuxConfig {
            stream_window: DEFAULT_STREAM_WINDOW,
            accept_open: false,
        }
    }
}

impl MuxConfig {
    pub fn server(stream_window: u32) -> MuxConfig {
        MuxConfig {
            stream_window: stream_window.max(1),
            accept_open: false,
        }
    }

    pub fn client(stream_window: u32) -> MuxConfig {
        MuxConfig {
            stream_window: stream_window.max(1),
            accept_open: true,
        }
    }
}

/// Receiver-side window accounting.
struct WindowState {
    avail: usize,
    closed: bool,
    waiters: Vec<Waker>,
}

struct Window {
    state: Mutex<WindowState>,
    max: usize,
}

impl Window {
    fn new(initial: usize, max: usize) -> Window {
        Window {
            state: Mutex::new(WindowState {
                avail: initial,
                closed: false,
                waiters: Vec::new(),
            }),
            max: max.max(1),
        }
    }

    fn add(&self, n: usize) {
        if n == 0 {
            return;
        }
        let wakers = {
            let mut st = self.state.lock().unwrap();
            st.avail = st.avail.saturating_add(n).min(self.max);
            std::mem::take(&mut st.waiters)
        };
        for w in wakers {
            w.wake();
        }
    }

    /// Take up to `want` bytes of credit. `Ready(0)` means the window is closed.
    fn poll_take(&self, cx: &mut Context<'_>, want: usize) -> Poll<usize> {
        let mut st = self.state.lock().unwrap();
        if st.closed {
            return Poll::Ready(0);
        }
        if st.avail > 0 {
            let n = want.min(st.avail);
            st.avail -= n;
            return Poll::Ready(n);
        }
        st.waiters.push(cx.waker().clone());
        Poll::Pending
    }

    fn close(&self) {
        let wakers = {
            let mut st = self.state.lock().unwrap();
            st.closed = true;
            std::mem::take(&mut st.waiters)
        };
        for w in wakers {
            w.wake();
        }
    }
}

enum RxEvent {
    Data(Bytes),
    Close,
}

struct StreamEntry {
    id: u32,
    window: Window,
    rx: mpsc::UnboundedSender<RxEvent>,
    local_closed: AtomicBool,
    remote_closed: AtomicBool,
}

struct Shared {
    cfg: MuxConfig,
    streams: Mutex<HashMap<u32, Arc<StreamEntry>>>,
    out: mpsc::UnboundedSender<Frame>,
    next_id: AtomicU32,
    closed: AtomicBool,
    active: AtomicUsize,
    last_rx_ms: AtomicU64,
    pongs: AtomicU64,
    closed_notify: tokio::sync::Notify,
    cancel: tokio_util::sync::CancellationToken,
    incoming: mpsc::UnboundedSender<IncomingStream>,
}

/// A stream opened by the peer (client side only).
pub struct IncomingStream {
    pub id: u32,
    pub tunnel: String,
    pub proto: String,
    pub stream: MuxStream,
}

/// Control handle for one multiplexed connection. Cheap to clone.
#[derive(Clone)]
pub struct MuxCtl {
    shared: Arc<Shared>,
}

impl MuxCtl {
    /// Server side: allocate a new stream id (1-based, increasing per connection).
    pub fn open_stream(&self) -> io::Result<MuxStream> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "mux connection closed"));
        }
        let id = self.shared.next_id.fetch_add(1, Ordering::AcqRel);
        let (entry, stream) = make_stream(&self.shared, id);
        self.shared.streams.lock().unwrap().insert(id, entry);
        Ok(stream)
    }

    /// Server side: open a stream and immediately announce it with `OPEN`.
    pub fn open_stream_named(&self, tunnel: &str, proto: &str) -> io::Result<MuxStream> {
        let stream = self.open_stream()?;
        let frame = Frame::json(
            FrameType::Open,
            stream.id(),
            &OpenPayload {
                tunnel: tunnel.to_string(),
                proto: proto.to_string(),
            },
        )
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        if self.shared.out.send(frame).is_err() {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "mux connection closed"));
        }
        Ok(stream)
    }

    /// Resolve when the connection is closed (reader/writer gone or GOAWAY).
    pub async fn wait_closed(&self) {
        loop {
            if self.shared.closed.load(Ordering::Acquire) {
                return;
            }
            tokio::select! {
                _ = self.shared.closed_notify.notified() => {}
                _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
            }
        }
    }

    pub fn active_streams(&self) -> usize {
        self.shared.active.load(Ordering::Relaxed)
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    /// Send a PING; the peer answers with PONG echoing the payload.
    pub fn ping(&self, payload: &[u8]) {
        let _ = self.shared.out.send(Frame::ping(payload));
    }

    pub fn pong_count(&self) -> u64 {
        self.shared.pongs.load(Ordering::Relaxed)
    }

    /// Milliseconds since the last inbound frame (process-relative clock).
    pub fn last_rx_ms(&self) -> u64 {
        self.shared.last_rx_ms.load(Ordering::Relaxed)
    }

    pub fn goaway(&self, reason: &str) {
        if let Ok(f) = Frame::goaway(reason) {
            let _ = self.shared.out.send(f);
        }
        self.shared.closed.store(true, Ordering::Release);
    }

    /// Abort the connection immediately (drops all streams).
    pub fn abort(&self) {
        finish(&self.shared);
    }

    pub fn stream_window(&self) -> u32 {
        self.shared.cfg.stream_window
    }

    /// Cancelled when the mux connection is torn down.
    pub fn cancel_token(&self) -> tokio_util::sync::CancellationToken {
        self.shared.cancel.clone()
    }
}

fn make_stream(shared: &Arc<Shared>, id: u32) -> (Arc<StreamEntry>, MuxStream) {
    let (tx, rx) = mpsc::unbounded_channel();
    let window_size = shared.cfg.stream_window as usize;
    let entry = Arc::new(StreamEntry {
        id,
        window: Window::new(window_size, window_size),
        rx: tx,
        local_closed: AtomicBool::new(false),
        remote_closed: AtomicBool::new(false),
    });
    shared.active.fetch_add(1, Ordering::AcqRel);
    let threshold = WINDOW_UPDATE_SOFT_LIMIT.min(window_size / 2).max(1);
    let stream = MuxStream {
        shared: shared.clone(),
        entry: entry.clone(),
        rx,
        cur: Bytes::new(),
        consumed: 0,
        threshold,
        max_chunk: MAX_DATA_PAYLOAD.min(window_size.max(1)),
        local_closed: false,
        remote_eof: false,
    };
    (entry, stream)
}

/// Spawn the reader/writer tasks for `io` and return the control handle plus
/// the stream of peer-opened streams (only meaningful when `accept_open`).
pub fn spawn<IO>(io: IO, cfg: MuxConfig) -> (MuxCtl, mpsc::UnboundedReceiver<IncomingStream>)
where
    IO: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let (read_half, write_half) = tokio::io::split(io);
    let (out_tx, out_rx) = mpsc::unbounded_channel::<Frame>();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<IncomingStream>();
    let shared = Arc::new(Shared {
        cfg,
        streams: Mutex::new(HashMap::new()),
        out: out_tx,
        next_id: AtomicU32::new(1),
        closed: AtomicBool::new(false),
        active: AtomicUsize::new(0),
        last_rx_ms: AtomicU64::new(now_ms()),
        pongs: AtomicU64::new(0),
        closed_notify: tokio::sync::Notify::new(),
        cancel: tokio_util::sync::CancellationToken::new(),
        incoming: in_tx,
    });
    let r = shared.clone();
    tokio::spawn(read_loop(r, read_half));
    let w = shared.clone();
    tokio::spawn(write_loop(w, write_half, out_rx));
    (MuxCtl { shared }, in_rx)
}

/// Tear the connection down: mark closed and EOF every stream.
fn finish(shared: &Arc<Shared>) {
    shared.closed.store(true, Ordering::Release);
    shared.closed_notify.notify_waiters();
    shared.cancel.cancel();
    let entries: Vec<Arc<StreamEntry>> = {
        let mut map = shared.streams.lock().unwrap();
        map.drain().map(|(_, e)| e).collect()
    };
    for e in entries {
        e.remote_closed.store(true, Ordering::Release);
        let _ = e.rx.send(RxEvent::Close);
        e.window.close();
    }
}

async fn read_loop<IO: AsyncRead + Unpin>(shared: Arc<Shared>, mut io: IO) {
    let mut codec = FrameCodec::new();
    let mut buf = BytesMut::with_capacity(64 * 1024);
    loop {
        loop {
            match codec.decode(&mut buf) {
                Ok(Some(frame)) => {
                    shared.last_rx_ms.store(now_ms(), Ordering::Relaxed);
                    if !handle_frame(&shared, frame) {
                        finish(&shared);
                        return;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::debug!(error = %e, "mux read error, closing connection");
                    finish(&shared);
                    return;
                }
            }
        }
        if buf.capacity() < 64 * 1024 {
            buf.reserve(64 * 1024 - buf.len());
        }
        match io.read_buf(&mut buf).await {
            Ok(0) => {
                finish(&shared);
                return;
            }
            Ok(_) => {}
            Err(_) => {
                finish(&shared);
                return;
            }
        }
    }
}

async fn write_loop<IO: AsyncWrite + Unpin>(
    shared: Arc<Shared>,
    mut io: IO,
    mut rx: mpsc::UnboundedReceiver<Frame>,
) {
    let mut codec = FrameCodec::new();
    let mut buf = BytesMut::with_capacity(128 * 1024);
    while let Some(frame) = rx.recv().await {
        buf.clear();
        if codec.encode(frame, &mut buf).is_err() {
            continue;
        }
        // Coalesce whatever else is queued to keep syscall count low.
        while buf.len() < 64 * 1024 {
            match rx.try_recv() {
                Ok(f) => {
                    if codec.encode(f, &mut buf).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        if io.write_all(&buf).await.is_err() {
            break;
        }
        let _ = io.flush().await;
    }
    finish(&shared);
    let _ = io.shutdown().await;
}

/// Returns `false` when the connection must be torn down.
fn handle_frame(shared: &Arc<Shared>, frame: Frame) -> bool {
    match frame.typ {
        FrameType::Data => {
            let entry = shared.streams.lock().unwrap().get(&frame.stream).cloned();
            if let Some(e) = entry {
                let _ = e.rx.send(RxEvent::Data(frame.payload));
            }
            // Data for an unknown (already closed) stream is silently dropped.
            true
        }
        FrameType::Window => {
            if let Ok(delta) = frame.window_delta() {
                let entry = shared.streams.lock().unwrap().get(&frame.stream).cloned();
                if let Some(e) = entry {
                    e.window.add(delta as usize);
                }
            }
            true
        }
        FrameType::Close => {
            let mut map = shared.streams.lock().unwrap();
            if let Some(e) = map.get(&frame.stream).cloned() {
                e.remote_closed.store(true, Ordering::Release);
                let _ = e.rx.send(RxEvent::Close);
                if e.local_closed.load(Ordering::Acquire) {
                    map.remove(&frame.stream);
                }
            }
            true
        }
        FrameType::Ping => {
            let _ = shared.out.send(Frame::pong(&frame.payload));
            true
        }
        FrameType::Pong => {
            shared.pongs.fetch_add(1, Ordering::Relaxed);
            true
        }
        FrameType::GoAway => {
            if let Ok(p) = frame.json_payload::<crate::proto::GoAwayPayload>() {
                tracing::debug!(reason = %p.reason, "mux connection goaway");
            }
            false
        }
        FrameType::Open => {
            if shared.cfg.accept_open {
                match frame.json_payload::<OpenPayload>() {
                    Ok(p) => {
                        let (entry, stream) = make_stream(shared, frame.stream);
                        shared.streams.lock().unwrap().insert(frame.stream, entry);
                        let _ = shared.incoming.send(IncomingStream {
                            id: frame.stream,
                            tunnel: p.tunnel,
                            proto: p.proto,
                            stream,
                        });
                    }
                    Err(e) => tracing::debug!(error = %e, "bad OPEN payload"),
                }
            } else {
                tracing::debug!(stream = frame.stream, "unexpected OPEN on server-side mux connection");
            }
            true
        }
        // Handshake-only frames must not appear after the handshake.
        FrameType::Hello | FrameType::HelloOk | FrameType::HelloErr => true,
        FrameType::Config => {
            if let Ok(p) = frame.json_payload::<ConfigPayload>() {
                tracing::debug!(tunnels = p.tunnels.len(), "unexpected CONFIG on mux connection");
            }
            true
        }
        FrameType::Stats => true,
        // Pool-mode frames never appear on a mux connection.
        FrameType::Attach | FrameType::AttachOk | FrameType::AttachErr | FrameType::NeedWork => {
            tracing::debug!(typ = frame.typ.name(), "unexpected pool frame on mux connection");
            true
        }
    }
}

/// One multiplexed stream. Implements [`AsyncRead`] / [`AsyncWrite`].
pub struct MuxStream {
    shared: Arc<Shared>,
    entry: Arc<StreamEntry>,
    rx: mpsc::UnboundedReceiver<RxEvent>,
    cur: Bytes,
    consumed: usize,
    threshold: usize,
    max_chunk: usize,
    local_closed: bool,
    remote_eof: bool,
}

impl MuxStream {
    pub fn id(&self) -> u32 {
        self.entry.id
    }

    fn maybe_send_window(&mut self) {
        if self.consumed >= self.threshold {
            let delta = self.consumed.min(u32::MAX as usize) as u32;
            self.consumed = 0;
            let _ = self.shared.out.send(Frame::window(self.entry.id, delta));
        }
    }

    /// Send CLOSE (idempotent).
    fn send_close(&mut self) {
        if !self.local_closed {
            self.local_closed = true;
            self.entry.local_closed.store(true, Ordering::Release);
            let _ = self.shared.out.send(Frame::close(self.entry.id, ""));
        }
    }
}

impl AsyncRead for MuxStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if !this.cur.is_empty() {
                if buf.remaining() == 0 {
                    return Poll::Ready(Ok(()));
                }
                let n = buf.remaining().min(this.cur.len());
                buf.put_slice(&this.cur[..n]);
                this.cur.advance(n);
                this.consumed += n;
                this.maybe_send_window();
                return Poll::Ready(Ok(()));
            }
            if this.remote_eof {
                return Poll::Ready(Ok(()));
            }
            match this.rx.poll_recv(cx) {
                Poll::Ready(Some(RxEvent::Data(b))) => {
                    if b.is_empty() {
                        continue;
                    }
                    this.cur = b;
                }
                Poll::Ready(Some(RxEvent::Close)) => {
                    this.remote_eof = true;
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(None) => {
                    this.remote_eof = true;
                    return Poll::Ready(Ok(()));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl AsyncWrite for MuxStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.local_closed {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stream closed for writing",
            )));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let want = buf.len().min(this.max_chunk);
        match this.entry.window.poll_take(cx, want) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(0) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "mux stream closed",
            ))),
            Poll::Ready(n) => {
                let payload = Bytes::copy_from_slice(&buf[..n]);
                if this
                    .shared
                    .out
                    .send(Frame::data(this.entry.id, payload))
                    .is_err()
                {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "mux connection closed",
                    )));
                }
                Poll::Ready(Ok(n))
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.send_close();
        Poll::Ready(Ok(()))
    }
}

impl Drop for MuxStream {
    fn drop(&mut self) {
        self.send_close();
        self.entry.window.close();
        let removed = self.shared.streams.lock().unwrap().remove(&self.entry.id);
        if removed.is_some() {
            self.shared.active.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    const T: Duration = Duration::from_secs(5);

    fn pair(win: u32) -> (MuxCtl, MuxCtl, mpsc::UnboundedReceiver<IncomingStream>) {
        let (a, b) = tokio::io::duplex(256 * 1024);
        let (srv, _srv_in) = spawn(a, MuxConfig::server(win));
        let (cli, cli_in) = spawn(b, MuxConfig::client(win));
        (srv, cli, cli_in)
    }

    async fn next_incoming(
        rx: &mut mpsc::UnboundedReceiver<IncomingStream>,
    ) -> IncomingStream {
        timeout(T, rx.recv()).await.expect("incoming stream").expect("channel open")
    }

    #[tokio::test]
    async fn stream_ids_start_at_one_and_increment() {
        let (srv, _cli, _in) = pair(DEFAULT_STREAM_WINDOW);
        let a = srv.open_stream().unwrap();
        let b = srv.open_stream().unwrap();
        let c = srv.open_stream().unwrap();
        assert_eq!((a.id(), b.id(), c.id()), (1, 2, 3));
        assert_eq!(srv.active_streams(), 3);
        drop(b);
        assert_eq!(srv.active_streams(), 2);
    }

    #[tokio::test]
    async fn open_and_echo_both_directions() {
        let (srv, _cli, mut cli_in) = pair(DEFAULT_STREAM_WINDOW);
        let mut s = srv.open_stream().unwrap();
        let frame = Frame::json(
            FrameType::Open,
            1,
            &OpenPayload {
                tunnel: "web1".into(),
                proto: "http".into(),
            },
        )
        .unwrap();
        // The server mux itself does not emit OPEN (the tunnel layer does); push it
        // manually to emulate the real server.
        srv.shared.out.send(frame).unwrap();

        let inc = next_incoming(&mut cli_in).await;
        assert_eq!(inc.id, 1);
        assert_eq!(inc.tunnel, "web1");
        assert_eq!(inc.proto, "http");
        let mut c = inc.stream;

        s.write_all(b"ping from server").await.unwrap();
        let mut buf = [0u8; 64];
        let n = timeout(T, c.read(&mut buf)).await.unwrap().unwrap();
        assert_eq!(&buf[..n], b"ping from server");

        c.write_all(b"pong from client").await.unwrap();
        let n = timeout(T, s.read(&mut buf)).await.unwrap().unwrap();
        assert_eq!(&buf[..n], b"pong from client");
    }

    #[tokio::test]
    async fn window_blocks_sender_until_consumed() {
        // 8 KiB window, update threshold = 4 KiB.
        let (srv, _cli, mut cli_in) = pair(8192);
        let mut s = srv.open_stream().unwrap();
        srv.shared
            .out
            .send(
                Frame::json(
                    FrameType::Open,
                    1,
                    &OpenPayload {
                        tunnel: "t".into(),
                        proto: "tcp".into(),
                    },
                )
                .unwrap(),
            )
            .unwrap();
        let mut c = next_incoming(&mut cli_in).await.stream;

        // Fill the window exactly; nothing is read on the peer yet.
        let chunk = vec![7u8; 4096];
        s.write_all(&chunk).await.unwrap();
        s.write_all(&chunk).await.unwrap();

        // Next write must block (window exhausted).
        let mut extra = vec![1u8; 1024];
        assert!(
            timeout(Duration::from_millis(150), s.write_all(&extra)).await.is_err(),
            "sender must not exceed the window"
        );

        // Peer reads > half window -> WINDOW update -> sender unblocks.
        let mut got = vec![0u8; 5000];
        let mut filled = 0;
        while filled < got.len() {
            let n = timeout(T, c.read(&mut got[filled..])).await.unwrap().unwrap();
            assert!(n > 0);
            filled += n;
        }
        assert!(got.iter().all(|b| *b == 7));

        timeout(T, s.write_all(&mut extra))
            .await
            .expect("window update should unblock the sender")
            .unwrap();
    }

    #[tokio::test]
    async fn slow_stream_does_not_block_other_streams() {
        let (srv, _cli, mut cli_in) = pair(8192);
        for id in 1..=2u32 {
            srv.shared
                .out
                .send(
                    Frame::json(
                        FrameType::Open,
                        id,
                        &OpenPayload {
                            tunnel: format!("t{id}"),
                            proto: "tcp".into(),
                        },
                    )
                    .unwrap(),
                )
                .unwrap();
        }
        let mut s1 = srv.open_stream().unwrap();
        let mut s2 = srv.open_stream().unwrap();
        let mut c1 = next_incoming(&mut cli_in).await.stream;
        let mut c2 = next_incoming(&mut cli_in).await.stream;

        // Jam stream 1: fill its window, never read on the peer.
        let block = vec![9u8; 8192];
        s1.write_all(&block).await.unwrap();
        let blocked = vec![3u8; 4096];
        let s1_task = tokio::spawn(async move {
            // This will stay blocked for the whole test.
            let _ = s1.write_all(&blocked).await;
            blocked.len()
        });

        // Stream 2 must still work end to end.
        s2.write_all(b"still fast").await.unwrap();
        let mut buf = [0u8; 32];
        let n = timeout(T, c2.read(&mut buf)).await.unwrap().unwrap();
        assert_eq!(&buf[..n], b"still fast");

        c2.write_all(b"reply").await.unwrap();
        let n = timeout(T, c1.read(&mut buf)).await.unwrap().unwrap();
        // stream 1's already-sent bytes are still delivered (and are its own data)
        assert!(buf[..n].iter().all(|b| *b == 9));
        let n = timeout(T, s2.read(&mut buf)).await.unwrap().unwrap();
        assert_eq!(&buf[..n], b"reply");

        s1_task.abort();
    }

    #[tokio::test]
    async fn half_close_keeps_other_direction_open() {
        let (srv, _cli, mut cli_in) = pair(DEFAULT_STREAM_WINDOW);
        let mut s = srv.open_stream().unwrap();
        srv.shared
            .out
            .send(
                Frame::json(
                    FrameType::Open,
                    1,
                    &OpenPayload {
                        tunnel: "t".into(),
                        proto: "tcp".into(),
                    },
                )
                .unwrap(),
            )
            .unwrap();
        let mut c = next_incoming(&mut cli_in).await.stream;

        s.write_all(b"request").await.unwrap();
        s.shutdown().await.unwrap();

        let mut buf = [0u8; 64];
        let n = timeout(T, c.read(&mut buf)).await.unwrap().unwrap();
        assert_eq!(&buf[..n], b"request");
        // EOF on the read side after the peer's CLOSE.
        let n = timeout(T, c.read(&mut buf)).await.unwrap().unwrap();
        assert_eq!(n, 0, "half close must produce EOF");

        // The other direction still works.
        c.write_all(b"response").await.unwrap();
        let n = timeout(T, s.read(&mut buf)).await.unwrap().unwrap();
        assert_eq!(&buf[..n], b"response");
    }

    #[tokio::test]
    async fn drop_sends_close_and_goaway_tears_down() {
        let (srv, cli, mut cli_in) = pair(DEFAULT_STREAM_WINDOW);
        let s = srv.open_stream().unwrap();
        srv.shared
            .out
            .send(
                Frame::json(
                    FrameType::Open,
                    1,
                    &OpenPayload {
                        tunnel: "t".into(),
                        proto: "tcp".into(),
                    },
                )
                .unwrap(),
            )
            .unwrap();
        let mut c = next_incoming(&mut cli_in).await.stream;
        drop(s);
        let mut buf = [0u8; 8];
        let n = timeout(T, c.read(&mut buf)).await.unwrap().unwrap();
        assert_eq!(n, 0, "dropping the stream sends CLOSE");

        // GOAWAY closes the whole connection.
        srv.goaway("bye");
        let deadline = std::time::Instant::now() + T;
        while !cli.is_closed() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(cli.is_closed(), "peer should observe GOAWAY");
    }

    #[tokio::test]
    async fn ping_is_answered_with_pong() {
        let (srv, cli, _in) = pair(DEFAULT_STREAM_WINDOW);
        // The peer that receives PING answers with PONG, so the sender's counter moves.
        srv.ping(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let deadline = std::time::Instant::now() + T;
        while srv.pong_count() == 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(srv.pong_count(), 1);
        // And the other direction.
        cli.ping(&[8, 7, 6, 5, 4, 3, 2, 1]);
        let deadline = std::time::Instant::now() + T;
        while cli.pong_count() == 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(cli.pong_count(), 1);
    }

    #[tokio::test]
    async fn large_transfer_exceeds_window() {
        let (srv, _cli, mut cli_in) = pair(64 * 1024);
        let mut s = srv.open_stream().unwrap();
        srv.shared
            .out
            .send(
                Frame::json(
                    FrameType::Open,
                    1,
                    &OpenPayload {
                        tunnel: "t".into(),
                        proto: "tcp".into(),
                    },
                )
                .unwrap(),
            )
            .unwrap();
        let mut c = next_incoming(&mut cli_in).await.stream;

        let total = 1024 * 1024;
        let writer = tokio::spawn(async move {
            let chunk = vec![0xabu8; 16 * 1024];
            let mut sent = 0;
            while sent < total {
                s.write_all(&chunk).await.unwrap();
                sent += chunk.len();
            }
            s.shutdown().await.unwrap();
        });
        let mut buf = vec![0u8; 32 * 1024];
        let mut got = 0;
        loop {
            let n = timeout(T, c.read(&mut buf)).await.unwrap().unwrap();
            if n == 0 {
                break;
            }
            got += n;
        }
        assert_eq!(got, total);
        writer.await.unwrap();
    }
}
