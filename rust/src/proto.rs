//! Pierce tunnel wire protocol: 10-byte big-endian header frame codec.
//!
//! ```text
//! +--------+--------+-----------+-----------+------------------+
//! | type:1 | flags:1| stream:u32| length:u32| payload[length]  |
//! +--------+--------+-----------+-----------+------------------+
//! ```
//!
//! See `docs/contracts.md` §1.

use bytes::{Buf, BufMut, Bytes, BytesMut};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio_util::codec::{Decoder, Encoder};

/// Fixed header size in bytes.
pub const HEADER_LEN: usize = 10;
/// Maximum payload size of a single `DATA` frame (32 KiB).
pub const MAX_DATA_PAYLOAD: usize = 32768;
/// Upper bound for any non-DATA frame payload (JSON frames). §10 ruling 2.
pub const MAX_OTHER_PAYLOAD: usize = 65536;
/// PING / PONG payload length.
pub const PING_LEN: usize = 8;

/// Frame type byte values (§1.2).
pub const TYPE_HELLO: u8 = 0x01;
pub const TYPE_HELLO_OK: u8 = 0x02;
pub const TYPE_HELLO_ERR: u8 = 0x03;
pub const TYPE_OPEN: u8 = 0x10;
pub const TYPE_DATA: u8 = 0x11;
pub const TYPE_WINDOW: u8 = 0x12;
pub const TYPE_CLOSE: u8 = 0x13;
pub const TYPE_PING: u8 = 0x14;
pub const TYPE_PONG: u8 = 0x15;
pub const TYPE_GOAWAY: u8 = 0x16;
pub const TYPE_CONFIG: u8 = 0x20;
pub const TYPE_STATS: u8 = 0x21;
pub const TYPE_ATTACH: u8 = 0x30;
pub const TYPE_ATTACH_OK: u8 = 0x31;
pub const TYPE_ATTACH_ERR: u8 = 0x32;
pub const TYPE_NEED_WORK: u8 = 0x33;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameType {
    Hello,
    HelloOk,
    HelloErr,
    Open,
    Data,
    Window,
    Close,
    Ping,
    Pong,
    GoAway,
    Config,
    Stats,
    Attach,
    AttachOk,
    AttachErr,
    NeedWork,
}

impl FrameType {
    pub fn from_u8(b: u8) -> Option<FrameType> {
        Some(match b {
            TYPE_HELLO => FrameType::Hello,
            TYPE_HELLO_OK => FrameType::HelloOk,
            TYPE_HELLO_ERR => FrameType::HelloErr,
            TYPE_OPEN => FrameType::Open,
            TYPE_DATA => FrameType::Data,
            TYPE_WINDOW => FrameType::Window,
            TYPE_CLOSE => FrameType::Close,
            TYPE_PING => FrameType::Ping,
            TYPE_PONG => FrameType::Pong,
            TYPE_GOAWAY => FrameType::GoAway,
            TYPE_CONFIG => FrameType::Config,
            TYPE_STATS => FrameType::Stats,
            TYPE_ATTACH => FrameType::Attach,
            TYPE_ATTACH_OK => FrameType::AttachOk,
            TYPE_ATTACH_ERR => FrameType::AttachErr,
            TYPE_NEED_WORK => FrameType::NeedWork,
            _ => return None,
        })
    }

    pub fn as_u8(self) -> u8 {
        match self {
            FrameType::Hello => TYPE_HELLO,
            FrameType::HelloOk => TYPE_HELLO_OK,
            FrameType::HelloErr => TYPE_HELLO_ERR,
            FrameType::Open => TYPE_OPEN,
            FrameType::Data => TYPE_DATA,
            FrameType::Window => TYPE_WINDOW,
            FrameType::Close => TYPE_CLOSE,
            FrameType::Ping => TYPE_PING,
            FrameType::Pong => TYPE_PONG,
            FrameType::GoAway => TYPE_GOAWAY,
            FrameType::Config => TYPE_CONFIG,
            FrameType::Stats => TYPE_STATS,
            FrameType::Attach => TYPE_ATTACH,
            FrameType::AttachOk => TYPE_ATTACH_OK,
            FrameType::AttachErr => TYPE_ATTACH_ERR,
            FrameType::NeedWork => TYPE_NEED_WORK,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            FrameType::Hello => "HELLO",
            FrameType::HelloOk => "HELLO_OK",
            FrameType::HelloErr => "HELLO_ERR",
            FrameType::Open => "OPEN",
            FrameType::Data => "DATA",
            FrameType::Window => "WINDOW",
            FrameType::Close => "CLOSE",
            FrameType::Ping => "PING",
            FrameType::Pong => "PONG",
            FrameType::GoAway => "GOAWAY",
            FrameType::Config => "CONFIG",
            FrameType::Stats => "STATS",
            FrameType::Attach => "ATTACH",
            FrameType::AttachOk => "ATTACH_OK",
            FrameType::AttachErr => "ATTACH_ERR",
            FrameType::NeedWork => "NEED_WORK",
        }
    }

    /// All frame types defined by the contract, in numeric order.
    pub fn all() -> &'static [FrameType] {
        &[
            FrameType::Hello,
            FrameType::HelloOk,
            FrameType::HelloErr,
            FrameType::Open,
            FrameType::Data,
            FrameType::Window,
            FrameType::Close,
            FrameType::Ping,
            FrameType::Pong,
            FrameType::GoAway,
            FrameType::Config,
            FrameType::Stats,
            FrameType::Attach,
            FrameType::AttachOk,
            FrameType::AttachErr,
            FrameType::NeedWork,
        ]
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("unknown frame type 0x{b:02x}")]
    UnknownType { b: u8 },
    #[error("frame payload too large: {len} bytes for {typ} (max {max})")]
    TooLarge {
        typ: &'static str,
        len: usize,
        max: usize,
    },
    #[error("malformed {typ} frame: {reason}")]
    Malformed {
        typ: &'static str,
        reason: String,
    },
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

impl ProtoError {
    pub fn malformed(typ: FrameType, reason: impl Into<String>) -> Self {
        ProtoError::Malformed {
            typ: typ.name(),
            reason: reason.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub typ: FrameType,
    pub flags: u8,
    pub stream: u32,
    pub payload: Bytes,
}

impl Frame {
    pub fn new(typ: FrameType, stream: u32, payload: Bytes) -> Frame {
        Frame {
            typ,
            flags: 0,
            stream,
            payload,
        }
    }

    pub fn empty(typ: FrameType) -> Frame {
        Frame::new(typ, 0, Bytes::new())
    }

    pub fn json<T: Serialize>(typ: FrameType, stream: u32, value: &T) -> Result<Frame, ProtoError> {
        let payload = Bytes::from(serde_json::to_vec(value)?);
        Ok(Frame::new(typ, stream, payload))
    }

    pub fn data(stream: u32, payload: Bytes) -> Frame {
        Frame::new(FrameType::Data, stream, payload)
    }

    pub fn window(stream: u32, delta: u32) -> Frame {
        Frame::new(FrameType::Window, stream, Bytes::copy_from_slice(&delta.to_be_bytes()))
    }

    pub fn close(stream: u32, reason: &str) -> Frame {
        Frame::new(FrameType::Close, stream, Bytes::copy_from_slice(reason.as_bytes()))
    }

    pub fn ping(payload: &[u8]) -> Frame {
        Frame::new(FrameType::Ping, 0, Bytes::copy_from_slice(payload))
    }

    pub fn pong(payload: &[u8]) -> Frame {
        Frame::new(FrameType::Pong, 0, Bytes::copy_from_slice(payload))
    }

    pub fn goaway(reason: &str) -> Result<Frame, ProtoError> {
        Frame::json(FrameType::GoAway, 0, &GoAwayPayload { reason: reason.to_string() })
    }

    /// Decode the payload as JSON.
    pub fn json_payload<T: DeserializeOwned>(&self) -> Result<T, ProtoError> {
        Ok(serde_json::from_slice(&self.payload)?)
    }

    /// Decode a WINDOW frame payload (4-byte big-endian increment).
    pub fn window_delta(&self) -> Result<u32, ProtoError> {
        if self.payload.len() != 4 {
            return Err(ProtoError::malformed(
                FrameType::Window,
                format!("payload must be 4 bytes, got {}", self.payload.len()),
            ));
        }
        Ok(u32::from_be_bytes([
            self.payload[0],
            self.payload[1],
            self.payload[2],
            self.payload[3],
        ]))
    }

    /// Structural validation independent of transport framing.
    pub fn validate(&self) -> Result<(), ProtoError> {
        match self.typ {
            FrameType::Data => {
                if self.payload.len() > MAX_DATA_PAYLOAD {
                    return Err(ProtoError::TooLarge {
                        typ: "DATA",
                        len: self.payload.len(),
                        max: MAX_DATA_PAYLOAD,
                    });
                }
                if self.stream == 0 {
                    return Err(ProtoError::malformed(FrameType::Data, "stream id must be non-zero"));
                }
            }
            FrameType::Window => {
                if self.payload.len() != 4 {
                    return Err(ProtoError::malformed(
                        FrameType::Window,
                        "payload must be 4 bytes",
                    ));
                }
                if self.stream == 0 {
                    return Err(ProtoError::malformed(FrameType::Window, "stream id must be non-zero"));
                }
            }
            FrameType::Open | FrameType::Close => {
                if self.stream == 0 {
                    return Err(ProtoError::malformed(self.typ, "stream id must be non-zero"));
                }
            }
            FrameType::Ping | FrameType::Pong => {
                if self.payload.len() != PING_LEN {
                    return Err(ProtoError::malformed(
                        self.typ,
                        format!("payload must be {PING_LEN} bytes, got {}", self.payload.len()),
                    ));
                }
                if self.stream != 0 {
                    return Err(ProtoError::malformed(
                        self.typ,
                        "connection-level frame must use stream 0",
                    ));
                }
            }
            _ => {
                if self.stream != 0 {
                    return Err(ProtoError::malformed(
                        self.typ,
                        "connection-level frame must use stream 0",
                    ));
                }
                if self.payload.len() > MAX_OTHER_PAYLOAD {
                    return Err(ProtoError::TooLarge {
                        typ: self.typ.name(),
                        len: self.payload.len(),
                        max: MAX_OTHER_PAYLOAD,
                    });
                }
            }
        }
        Ok(())
    }
}

/// Payload of `HELLO` (client → server).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HelloPayload {
    pub magic: String,
    pub version: u32,
    pub client_id: String,
    pub token: String,
    pub role: String,
    /// Optional (mux mode only); omitted from the wire when zero.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub work_conns: u32,
    /// Extra, informational (reported as `StatsSnapshot.clients.*.version`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client_version: String,
    /// Bound direct mode (single-tunnel client): this work connection is
    /// already dialed to `tunnel`'s local target, so the gateway can forward
    /// bytes with zero frames (§1.2.A).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel: Option<String>,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

impl HelloPayload {
    pub const MAGIC: &'static str = "PIERCE";
    pub const VERSION: u32 = 1;
}

/// Payload of `HELLO_OK` (server → client).
///
/// `transport` is `pool` (default) or `mux`; `pool_target` is the number of
/// pre-built work connections (pool) or mux sessions (mux); `stream_window`
/// is the per-stream window used in mux mode.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HelloOkPayload {
    pub session: String,
    pub heartbeat_sec: u64,
    pub transport: String,
    pub pool_target: u32,
    #[serde(default = "default_stream_window")]
    pub stream_window: u32,
}

fn default_stream_window() -> u32 {
    4 * 1024 * 1024
}

/// Payload of `HELLO_ERR` (server → client); `ATTACH_ERR` has the same shape.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HelloErrPayload {
    pub code: String,
    pub message: String,
}


/// Payload of `OPEN` (mux).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenPayload {
    pub tunnel: String,
    pub proto: String,
}

/// Payload of `ATTACH` (pool): `{"tunnel":"web1","mode":"https"}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AttachPayload {
    pub tunnel: String,
    #[serde(default = "default_https_mode")]
    pub mode: String,
}

/// Payload of `NEED_WORK` (server → client, control connection).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NeedWorkPayload {
    pub count: u32,
}

/// Payload of `GOAWAY`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GoAwayPayload {
    pub reason: String,
}

/// One tunnel definition pushed to clients via `CONFIG`.
/// `mode` is `http` | `https` | `tcp` (defaults to `https` when omitted).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfigTunnel {
    pub name: String,
    #[serde(default = "default_https_mode")]
    pub mode: String,
    pub local: String,
}

fn default_https_mode() -> String {
    "https".to_string()
}

/// Payload of `CONFIG` (server → client, control connection).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ConfigPayload {
    pub tunnels: Vec<ConfigTunnel>,
}

/// Per-tunnel counters pushed by the client via `STATS`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct StatsTunnel {
    #[serde(default)]
    pub rx_bytes: u64,
    #[serde(default)]
    pub tx_bytes: u64,
    #[serde(default)]
    pub dial_errors: u64,
}

/// Payload of `STATS` (client → server, control connection).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct StatsPayload {
    #[serde(default)]
    pub tunnels: std::collections::BTreeMap<String, StatsTunnel>,
}

/// Encoder/decoder for the framed protocol.
#[derive(Debug, Clone)]
pub struct FrameCodec {
    /// Hard limit for a single frame payload.
    pub max_payload: usize,
}

impl Default for FrameCodec {
    fn default() -> Self {
        FrameCodec {
            max_payload: MAX_OTHER_PAYLOAD,
        }
    }
}

impl FrameCodec {
    pub fn new() -> FrameCodec {
        FrameCodec::default()
    }

    /// Validate a header before waiting for the whole payload, so an oversized
    /// frame is rejected without buffering it.
    fn check_header(typ: FrameType, len: usize, max_payload: usize) -> Result<(), ProtoError> {
        if typ == FrameType::Data && len > MAX_DATA_PAYLOAD {
            return Err(ProtoError::TooLarge {
                typ: "DATA",
                len,
                max: MAX_DATA_PAYLOAD,
            });
        }
        if len > max_payload {
            return Err(ProtoError::TooLarge {
                typ: typ.name(),
                len,
                max: max_payload,
            });
        }
        Ok(())
    }
}

impl Decoder for FrameCodec {
    type Item = Frame;
    type Error = ProtoError;

    fn decode(&mut self, buf: &mut BytesMut) -> Result<Option<Frame>, ProtoError> {
        loop {
            if buf.len() < HEADER_LEN {
                buf.reserve(HEADER_LEN - buf.len());
                return Ok(None);
            }
            let typ = match FrameType::from_u8(buf[0]) {
                Some(t) => t,
                None => {
                    // §10 ruling 1: unknown frame types are logged and skipped.
                    let len = u32::from_be_bytes([buf[6], buf[7], buf[8], buf[9]]) as usize;
                    if len > self.max_payload {
                        return Err(ProtoError::TooLarge {
                            typ: "UNKNOWN",
                            len,
                            max: self.max_payload,
                        });
                    }
                    if buf.len() < HEADER_LEN + len {
                        buf.reserve(HEADER_LEN + len - buf.len());
                        return Ok(None);
                    }
                    tracing::warn!(frame_type = buf[0], len, "unknown frame type, ignoring");
                    buf.advance(HEADER_LEN + len);
                    continue;
                }
            };
            let flags = buf[1];
            let stream = u32::from_be_bytes([buf[2], buf[3], buf[4], buf[5]]);
            let len = u32::from_be_bytes([buf[6], buf[7], buf[8], buf[9]]) as usize;
            FrameCodec::check_header(typ, len, self.max_payload)?;
            if buf.len() < HEADER_LEN + len {
                buf.reserve(HEADER_LEN + len - buf.len());
                return Ok(None);
            }
            buf.advance(HEADER_LEN);
            let payload = buf.split_to(len).freeze();
            let frame = Frame {
                typ,
                flags,
                stream,
                payload,
            };
            frame.validate()?;
            return Ok(Some(frame));
        }
    }

    fn decode_eof(&mut self, buf: &mut BytesMut) -> Result<Option<Frame>, ProtoError> {
        match self.decode(buf)? {
            Some(frame) => Ok(Some(frame)),
            None if buf.is_empty() => Ok(None),
            None => Err(ProtoError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed mid-frame",
            ))),
        }
    }
}

impl Encoder<Frame> for FrameCodec {
    type Error = ProtoError;

    fn encode(&mut self, item: Frame, dst: &mut BytesMut) -> Result<(), ProtoError> {
        if item.typ == FrameType::Data && item.payload.len() > MAX_DATA_PAYLOAD {
            return Err(ProtoError::TooLarge {
                typ: "DATA",
                len: item.payload.len(),
                max: MAX_DATA_PAYLOAD,
            });
        }
        if item.payload.len() > self.max_payload {
            return Err(ProtoError::TooLarge {
                typ: item.typ.name(),
                len: item.payload.len(),
                max: self.max_payload,
            });
        }
        dst.reserve(HEADER_LEN + item.payload.len());
        dst.put_u8(item.typ.as_u8());
        dst.put_u8(item.flags);
        dst.put_u32(item.stream);
        dst.put_u32(item.payload.len() as u32);
        dst.put_slice(&item.payload);
        Ok(())
    }
}

/// Convenience: encode a frame into a fresh buffer (used by tests and one-shot writers).
pub fn encode_frame(frame: &Frame) -> Result<Bytes, ProtoError> {
    let mut buf = BytesMut::new();
    FrameCodec::new().encode(frame.clone(), &mut buf)?;
    Ok(buf.freeze())
}

/// Write timeout for a whole frame (§10 ruling 5).
pub const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Write a single frame to an `AsyncWrite` (10s write timeout).
pub async fn write_frame<W: tokio::io::AsyncWrite + Unpin>(
    w: &mut W,
    frame: &Frame,
) -> Result<(), ProtoError> {
    use tokio::io::AsyncWriteExt;
    let bytes = encode_frame(frame)?;
    let fut = async {
        w.write_all(&bytes).await?;
        w.flush().await
    };
    match tokio::time::timeout(WRITE_TIMEOUT, fut).await {
        Ok(r) => Ok(r?),
        Err(_) => Err(ProtoError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "frame write timed out",
        ))),
    }
}

/// Incremental frame reader over an `AsyncRead`.
pub struct FrameReader<R> {
    io: R,
    buf: BytesMut,
    codec: FrameCodec,
}

impl<R: tokio::io::AsyncRead + Unpin> FrameReader<R> {
    pub fn new(io: R) -> FrameReader<R> {
        FrameReader {
            io,
            // Kept small on purpose: idle work connections must not pre-allocate
            // large read buffers (§10 ruling 17).
            buf: BytesMut::with_capacity(2 * 1024),
            codec: FrameCodec::new(),
        }
    }

    /// Read the next frame. Returns `UnexpectedEof` if the peer closes cleanly.
    pub async fn read_frame(&mut self) -> Result<Frame, ProtoError> {
        use tokio::io::AsyncReadExt;
        loop {
            if let Some(frame) = self.codec.decode(&mut self.buf)? {
                return Ok(frame);
            }
            if self.buf.capacity() < 2 * 1024 {
                self.buf.reserve(2 * 1024 - self.buf.len());
            }
            let n = self.io.read_buf(&mut self.buf).await?;
            if n == 0 {
                return Err(ProtoError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "connection closed",
                )));
            }
        }
    }

    /// Give back the underlying reader plus any bytes already buffered.
    pub fn into_parts(self) -> (R, Bytes) {
        (self.io, self.buf.freeze())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BufMut;

    fn roundtrip(frame: Frame) {
        let encoded = encode_frame(&frame).expect("encode");
        assert_eq!(encoded.len(), HEADER_LEN + frame.payload.len());
        let mut codec = FrameCodec::new();
        let mut buf = BytesMut::from(&encoded[..]);
        let decoded = codec.decode(&mut buf).expect("decode").expect("complete frame");
        assert_eq!(decoded, frame);
        assert!(buf.is_empty(), "buffer should be fully consumed");
    }

    #[test]
    fn header_is_big_endian() {
        let frame = Frame {
            typ: FrameType::Data,
            flags: 0x7f,
            stream: 0x01020304,
            payload: Bytes::from_static(b"abc"),
        };
        let encoded = encode_frame(&frame).unwrap();
        assert_eq!(&encoded[..10], &[0x11, 0x7f, 0x01, 0x02, 0x03, 0x04, 0, 0, 0, 3]);
        assert_eq!(&encoded[10..], b"abc");
    }

    #[test]
    fn all_frame_types_roundtrip() {
        for typ in FrameType::all() {
            let frame = match typ {
                FrameType::Data => Frame::data(7, Bytes::from_static(b"payload")),
                FrameType::Window => Frame::window(7, 1024),
                FrameType::Close => Frame::close(7, "bye"),
                FrameType::Open => Frame::json(
                    FrameType::Open,
                    3,
                    &OpenPayload {
                        tunnel: "web1".into(),
                        proto: "http".into(),
                    },
                )
                .unwrap(),
                FrameType::Ping => Frame::ping(&[1, 2, 3, 4, 5, 6, 7, 8]),
                FrameType::Pong => Frame::pong(&[1, 2, 3, 4, 5, 6, 7, 8]),
                FrameType::GoAway => Frame::goaway("shutdown").unwrap(),
                FrameType::Hello => Frame::json(
                    FrameType::Hello,
                    0,
                    &HelloPayload {
                        magic: "PIERCE".into(),
                        version: 1,
                        client_id: "home".into(),
                        token: "deadbeef".into(),
                        role: "control".into(),
                        work_conns: 4,
                        client_version: "0.1.0".into(),
                        tunnel: None,
                    },
                )
                .unwrap(),
                FrameType::HelloOk => Frame::json(
                    FrameType::HelloOk,
                    0,
                    &HelloOkPayload {
                        session: "0123456789abcdef".into(),
                        heartbeat_sec: 15,
                        transport: "pool".into(),
                        pool_target: 16,
                        stream_window: 4194304,
                    },
                )
                .unwrap(),
                FrameType::HelloErr => Frame::json(
                    FrameType::HelloErr,
                    0,
                    &HelloErrPayload {
                        code: "auth_failed".into(),
                        message: "bad token".into(),
                    },
                )
                .unwrap(),
                FrameType::Config => Frame::json(
                    FrameType::Config,
                    0,
                    &ConfigPayload {
                        tunnels: vec![ConfigTunnel {
                            name: "web1".into(),
                            mode: "https".into(),
                            local: "127.0.0.1:8080".into(),
                        }],
                    },
                )
                .unwrap(),
                FrameType::Stats => Frame::json(FrameType::Stats, 0, &StatsPayload::default()).unwrap(),
                FrameType::Attach => Frame::json(
                    FrameType::Attach,
                    0,
                    &AttachPayload {
                        tunnel: "web1".into(),
                        mode: "https".into(),
                    },
                )
                .unwrap(),
                // 0x31 / 0x32 are reserved and no longer used; the codec still
                // round-trips them so a peer can never desync.
                FrameType::AttachOk => Frame::new(FrameType::AttachOk, 0, Bytes::new()),
                FrameType::AttachErr => Frame::new(FrameType::AttachErr, 0, Bytes::new()),
                FrameType::NeedWork => {
                    Frame::json(FrameType::NeedWork, 0, &NeedWorkPayload { count: 4 }).unwrap()
                }
            };
            assert_eq!(frame.typ, *typ);
            roundtrip(frame);
        }
    }

    #[test]
    fn type_bytes_match_contract() {
        assert_eq!(FrameType::Hello.as_u8(), 0x01);
        assert_eq!(FrameType::HelloOk.as_u8(), 0x02);
        assert_eq!(FrameType::HelloErr.as_u8(), 0x03);
        assert_eq!(FrameType::Open.as_u8(), 0x10);
        assert_eq!(FrameType::Data.as_u8(), 0x11);
        assert_eq!(FrameType::Window.as_u8(), 0x12);
        assert_eq!(FrameType::Close.as_u8(), 0x13);
        assert_eq!(FrameType::Ping.as_u8(), 0x14);
        assert_eq!(FrameType::Pong.as_u8(), 0x15);
        assert_eq!(FrameType::GoAway.as_u8(), 0x16);
        assert_eq!(FrameType::Config.as_u8(), 0x20);
        assert_eq!(FrameType::Stats.as_u8(), 0x21);
        assert_eq!(FrameType::Attach.as_u8(), 0x30);
        assert_eq!(FrameType::AttachOk.as_u8(), 0x31);
        assert_eq!(FrameType::AttachErr.as_u8(), 0x32);
        assert_eq!(FrameType::NeedWork.as_u8(), 0x33);
    }

    #[test]
    fn pool_frames_must_use_stream_zero() {
        // ATTACH / ATTACH_OK / ATTACH_ERR / NEED_WORK are connection-level.
        let bad = Frame::new(FrameType::Attach, 7, Bytes::from_static(b"{}"));
        assert!(bad.validate().is_err());
        let ok = Frame::new(FrameType::Attach, 0, Bytes::from_static(b"{}"));
        assert!(ok.validate().is_ok());
        // OPEN stays a per-stream frame.
        let open = Frame::new(FrameType::Open, 0, Bytes::from_static(b"{}"));
        assert!(open.validate().is_err());
    }

    #[test]
    fn data_payload_limit_is_32k() {
        let ok = Frame::data(1, Bytes::from(vec![0u8; MAX_DATA_PAYLOAD]));
        roundtrip(ok);

        let too_big = Frame::data(1, Bytes::from(vec![0u8; MAX_DATA_PAYLOAD + 1]));
        let err = encode_frame(&too_big).unwrap_err();
        assert!(matches!(err, ProtoError::TooLarge { .. }));
    }

    #[test]
    fn decode_rejects_oversized_data_without_buffering() {
        let mut buf = BytesMut::new();
        buf.put_u8(TYPE_DATA);
        buf.put_u8(0);
        buf.put_u32(1);
        buf.put_u32(MAX_DATA_PAYLOAD as u32 + 1);
        // no payload bytes at all: must still be rejected on the header alone
        let mut codec = FrameCodec::new();
        let err = codec.decode(&mut buf).unwrap_err();
        match err {
            ProtoError::TooLarge { typ, len, max } => {
                assert_eq!(typ, "DATA");
                assert_eq!(len, MAX_DATA_PAYLOAD + 1);
                assert_eq!(max, MAX_DATA_PAYLOAD);
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn unknown_type_is_skipped() {
        // §10 ruling 1: unknown frame types are logged and ignored, the stream
        // stays in sync because the length field tells us how much to skip.
        let mut buf = BytesMut::new();
        buf.put_u8(0x7f);
        buf.put_u8(0);
        buf.put_u32(0);
        buf.put_u32(3);
        buf.put_slice(b"abc");
        // followed by a valid frame
        let good = Frame::data(9, Bytes::from_static(b"ok"));
        let encoded = encode_frame(&good).unwrap();
        buf.put_slice(&encoded);
        let mut codec = FrameCodec::new();
        let frame = codec.decode(&mut buf).unwrap().expect("second frame");
        assert_eq!(frame, good);
        assert!(buf.is_empty());
    }

    #[test]
    fn ping_and_pong_must_be_8_bytes() {
        let bad = Frame::new(FrameType::Ping, 0, Bytes::from_static(b"123"));
        assert!(bad.validate().is_err());
        let good = Frame::ping(&[0u8; 8]);
        assert!(good.validate().is_ok());
        // decode path rejects it too
        let mut buf = BytesMut::new();
        buf.put_u8(TYPE_PING);
        buf.put_u8(0);
        buf.put_u32(0);
        buf.put_u32(4);
        buf.put_slice(&[1, 2, 3, 4]);
        let mut codec = FrameCodec::new();
        assert!(codec.decode(&mut buf).is_err());
    }

    #[test]
    fn json_frames_are_capped_at_64k() {
        assert_eq!(MAX_OTHER_PAYLOAD, 65536);
        let big = Frame::new(FrameType::Config, 0, Bytes::from(vec![b'{'; 65537]));
        assert!(big.validate().is_err());
        let ok = Frame::new(FrameType::Config, 0, Bytes::from(vec![b'{'; 65536]));
        assert!(ok.validate().is_ok());
    }

    #[test]
    fn decode_rejects_bad_window_payload() {
        let mut buf = BytesMut::new();
        buf.put_u8(TYPE_WINDOW);
        buf.put_u8(0);
        buf.put_u32(1);
        buf.put_u32(2);
        buf.put_slice(&[0, 1]);
        let mut codec = FrameCodec::new();
        let err = codec.decode(&mut buf).unwrap_err();
        assert!(matches!(err, ProtoError::Malformed { .. }));
    }

    #[test]
    fn decode_rejects_stream_zero_data() {
        let mut buf = BytesMut::new();
        buf.put_u8(TYPE_DATA);
        buf.put_u8(0);
        buf.put_u32(0);
        buf.put_u32(1);
        buf.put_u8(b'x');
        let mut codec = FrameCodec::new();
        assert!(codec.decode(&mut buf).is_err());
    }

    #[test]
    fn decode_rejects_oversized_json_frame() {
        let mut buf = BytesMut::new();
        buf.put_u8(TYPE_CONFIG);
        buf.put_u8(0);
        buf.put_u32(0);
        buf.put_u32(MAX_OTHER_PAYLOAD as u32 + 1);
        let mut codec = FrameCodec::new();
        assert!(matches!(codec.decode(&mut buf), Err(ProtoError::TooLarge { .. })));
    }

    #[test]
    fn partial_frame_returns_none_then_completes() {
        let frame = Frame::data(5, Bytes::from_static(b"hello world"));
        let encoded = encode_frame(&frame).unwrap();
        let mut codec = FrameCodec::new();
        let mut buf = BytesMut::new();
        // feed byte by byte
        for (i, b) in encoded.iter().enumerate() {
            buf.put_u8(*b);
            let res = codec.decode(&mut buf).unwrap();
            if i + 1 == encoded.len() {
                assert_eq!(res, Some(frame.clone()));
            } else {
                assert!(res.is_none(), "should need more data at byte {i}");
            }
        }
    }

    #[test]
    fn decode_eof_mid_frame_is_error() {
        let frame = Frame::data(1, Bytes::from_static(b"abcdef"));
        let encoded = encode_frame(&frame).unwrap();
        let mut buf = BytesMut::from(&encoded[..encoded.len() - 2]);
        let mut codec = FrameCodec::new();
        assert!(codec.decode_eof(&mut buf).is_err());
    }

    #[test]
    fn window_delta_roundtrip() {
        let f = Frame::window(9, 1234567);
        assert_eq!(f.window_delta().unwrap(), 1234567);
        let bad = Frame::new(FrameType::Window, 9, Bytes::from_static(b"abc"));
        assert!(bad.window_delta().is_err());
    }

    #[test]
    fn json_helpers_parse_payloads() {
        let hello = HelloPayload {
            magic: HelloPayload::MAGIC.into(),
            version: HelloPayload::VERSION,
            client_id: "home".into(),
            token: "t".into(),
            role: "work".into(),
            work_conns: 4,
            client_version: "0.1.0".into(),
            tunnel: None,
        };
        let f = Frame::json(FrameType::Hello, 0, &hello).unwrap();
        let back: HelloPayload = f.json_payload().unwrap();
        assert_eq!(back, hello);

        // Contract-mandated fields only (no client_version) must still parse.
        let raw = br#"{"magic":"PIERCE","version":1,"client_id":"home","token":"x","role":"control"}"#;
        let parsed: HelloPayload = serde_json::from_slice(raw).unwrap();
        assert_eq!(parsed.client_id, "home");
        assert_eq!(parsed.role, "control");

        // And the serialized form must contain the contract fields.
        let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
        for key in ["magic", "version", "client_id", "token", "role"] {
            assert!(v.get(key).is_some(), "missing {key}");
        }

        // HELLO_OK carries exactly the contract fields for pool mode.
        let ok = HelloOkPayload {
            session: "0123456789abcdef".into(),
            heartbeat_sec: 15,
            transport: "pool".into(),
            pool_target: 16,
            stream_window: 4194304,
        };
        let f = Frame::json(FrameType::HelloOk, 0, &ok).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
        assert_eq!(v["session"], "0123456789abcdef");
        assert_eq!(v["heartbeat_sec"], 15);
        assert_eq!(v["transport"], "pool");
        assert_eq!(v["pool_target"], 16);
        assert_eq!(v["stream_window"], 4194304);
    }
}
