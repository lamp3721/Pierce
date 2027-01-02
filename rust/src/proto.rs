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
/// Payload cap of the reserved 0x11 `DATA` frame (32 KiB). The frame is never
/// produced since mux was removed, but the codec still enforces the limit so a
/// stray frame can never allocate unbounded memory.
pub const MAX_DATA_PAYLOAD: usize = 32768;
/// Upper bound for any non-DATA frame payload (JSON frames). §10 ruling 2.
pub const MAX_OTHER_PAYLOAD: usize = 65536;
/// Cap on the payload of one `UDP_DATAGRAM` frame (must hold a full 64 KiB
/// UDP datagram plus its JSON envelope).
pub const MAX_UDP_PAYLOAD: usize = 70000;
/// PING / PONG payload length.
pub const PING_LEN: usize = 8;

/// ALPN protocol name for the same-port tunnel entry (§1).
pub const ALPN_TUNNEL: &str = "pierce/1";

/// Frame type byte values (§1.2).
pub const TYPE_HELLO: u8 = 0x01;
pub const TYPE_HELLO_OK: u8 = 0x02;
pub const TYPE_HELLO_ERR: u8 = 0x03;
/// v2 challenge: server -> client, `{"nonce":"<32 hex>"}`.
pub const TYPE_CHALLENGE: u8 = 0x04;
/// v2 response: client -> server, `{"mac":"<64 hex>"}`.
pub const TYPE_AUTH: u8 = 0x05;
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
/// `proto=udp` port-mode datagram frame (`UDP_DATAGRAM`, `docs/contracts.md`).
pub const TYPE_UDP_DATAGRAM: u8 = 0x40;
/// Binary UDP datagram frame (`UDP_DATAGRAM_BIN`): no base64/JSON envelope.
pub const TYPE_UDP_DATAGRAM_BIN: u8 = 0x41;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameType {
    Hello,
    HelloOk,
    HelloErr,
    /// v2 authentication challenge (server -> client).
    Challenge,
    /// v2 HMAC response (client -> server).
    Auth,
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
    /// One UDP datagram relayed over a `proto=udp` port-mode work connection.
    UdpDatagram,
    /// Binary `UDP_DATAGRAM_BIN` datagram (no base64/JSON envelope).
    UdpDatagramBin,
}

impl FrameType {
    pub fn from_u8(b: u8) -> Option<FrameType> {
        Some(match b {
            TYPE_HELLO => FrameType::Hello,
            TYPE_HELLO_OK => FrameType::HelloOk,
            TYPE_HELLO_ERR => FrameType::HelloErr,
            TYPE_CHALLENGE => FrameType::Challenge,
            TYPE_AUTH => FrameType::Auth,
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
            TYPE_UDP_DATAGRAM => FrameType::UdpDatagram,
            TYPE_UDP_DATAGRAM_BIN => FrameType::UdpDatagramBin,
            _ => return None,
        })
    }

    pub fn as_u8(self) -> u8 {
        match self {
            FrameType::Hello => TYPE_HELLO,
            FrameType::HelloOk => TYPE_HELLO_OK,
            FrameType::HelloErr => TYPE_HELLO_ERR,
            FrameType::Challenge => TYPE_CHALLENGE,
            FrameType::Auth => TYPE_AUTH,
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
            FrameType::UdpDatagram => TYPE_UDP_DATAGRAM,
            FrameType::UdpDatagramBin => TYPE_UDP_DATAGRAM_BIN,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            FrameType::Hello => "HELLO",
            FrameType::HelloOk => "HELLO_OK",
            FrameType::HelloErr => "HELLO_ERR",
            FrameType::Challenge => "CHALLENGE",
            FrameType::Auth => "AUTH",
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
            FrameType::UdpDatagram => "UDP_DATAGRAM",
            FrameType::UdpDatagramBin => "UDP_DATAGRAM_BIN",
        }
    }

    /// All frame types defined by the contract, in numeric order.
    pub fn all() -> &'static [FrameType] {
        &[
            FrameType::Hello,
            FrameType::HelloOk,
            FrameType::HelloErr,
            FrameType::Challenge,
            FrameType::Auth,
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
            FrameType::UdpDatagram,
            FrameType::UdpDatagramBin,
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
    Malformed { typ: &'static str, reason: String },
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

    pub fn ping(payload: &[u8]) -> Frame {
        Frame::new(FrameType::Ping, 0, Bytes::copy_from_slice(payload))
    }

    pub fn pong(payload: &[u8]) -> Frame {
        Frame::new(FrameType::Pong, 0, Bytes::copy_from_slice(payload))
    }

    pub fn goaway(reason: &str) -> Result<Frame, ProtoError> {
        Frame::json(
            FrameType::GoAway,
            0,
            &GoAwayPayload {
                reason: reason.to_string(),
            },
        )
    }

    /// One datagram addressed to the local target (server → client).
    pub fn udp_in(src: &str, data: &[u8]) -> Result<Frame, ProtoError> {
        Frame::json(
            FrameType::UdpDatagram,
            0,
            &UdpInPayload {
                src: src.to_string(),
                data: base64_encode(data),
            },
        )
    }

    /// Binary datagram frame: `[u16 addr_len BE][addr][data]`. The address is
    /// the public peer (server → client) or the reply destination
    /// (client → server); the direction is implied by the connection role.
    pub fn udp_bin(addr: &str, data: &[u8]) -> Result<Frame, ProtoError> {
        let addr = addr.as_bytes();
        if addr.len() > u16::MAX as usize {
            return Err(ProtoError::malformed(
                FrameType::UdpDatagramBin,
                "address too long",
            ));
        }
        let mut payload = BytesMut::with_capacity(2 + addr.len() + data.len());
        payload.put_u16(addr.len() as u16);
        payload.put_slice(addr);
        payload.put_slice(data);
        Ok(Frame::new(FrameType::UdpDatagramBin, 0, payload.freeze()))
    }

    /// Decode either UDP datagram flavour into `(address, data)`. Reads both
    /// the legacy JSON frame and the binary frame; writes use the binary one.
    pub fn udp_datagram(&self) -> Result<(String, Bytes), ProtoError> {
        match self.typ {
            FrameType::UdpDatagramBin => {
                if self.payload.len() < 2 {
                    return Err(ProtoError::malformed(
                        self.typ,
                        "payload shorter than the address header",
                    ));
                }
                let addr_len = u16::from_be_bytes([self.payload[0], self.payload[1]]) as usize;
                let end = 2usize
                    .checked_add(addr_len)
                    .ok_or_else(|| ProtoError::malformed(self.typ, "address length overflow"))?;
                if end > self.payload.len() {
                    return Err(ProtoError::malformed(
                        self.typ,
                        "address length exceeds payload",
                    ));
                }
                let addr = std::str::from_utf8(&self.payload[2..end])
                    .map_err(|_| ProtoError::malformed(self.typ, "address is not UTF-8"))?
                    .to_string();
                Ok((addr, self.payload.slice(end..)))
            }
            FrameType::UdpDatagram => {
                let v: serde_json::Value = serde_json::from_slice(&self.payload)?;
                let addr = v
                    .get("src")
                    .or_else(|| v.get("dst"))
                    .and_then(|a| a.as_str())
                    .ok_or_else(|| ProtoError::malformed(self.typ, "JSON datagram has no src/dst"))?
                    .to_string();
                let data = v
                    .get("data")
                    .and_then(|d| d.as_str())
                    .and_then(base64_decode)
                    .ok_or_else(|| {
                        ProtoError::malformed(self.typ, "JSON datagram has invalid data")
                    })?;
                Ok((addr, Bytes::from(data)))
            }
            _ => Err(ProtoError::malformed(self.typ, "not a UDP datagram frame")),
        }
    }

    /// One datagram from the local target back to the public peer (client →
    /// server).
    pub fn udp_out(dst: &str, data: &[u8]) -> Result<Frame, ProtoError> {
        Frame::json(
            FrameType::UdpDatagram,
            0,
            &UdpOutPayload {
                dst: dst.to_string(),
                data: base64_encode(data),
            },
        )
    }

    /// Decode the payload as JSON.
    pub fn json_payload<T: DeserializeOwned>(&self) -> Result<T, ProtoError> {
        Ok(serde_json::from_slice(&self.payload)?)
    }

    /// Structural validation independent of transport framing.
    pub fn validate(&self) -> Result<(), ProtoError> {
        match self.typ {
            // Reserved (mux removed in v1.1): accepted so the connection
            // handler can answer with GOAWAY{wrong_mode_frame} instead of
            // dropping the socket on a decode error.
            FrameType::Open | FrameType::Data | FrameType::Window | FrameType::Close => {
                if self.payload.len() > MAX_OTHER_PAYLOAD {
                    return Err(ProtoError::TooLarge {
                        typ: self.typ.name(),
                        len: self.payload.len(),
                        max: MAX_OTHER_PAYLOAD,
                    });
                }
            }
            FrameType::UdpDatagram | FrameType::UdpDatagramBin => {
                if self.stream != 0 {
                    return Err(ProtoError::malformed(
                        self.typ,
                        "connection-level frame must use stream 0",
                    ));
                }
                if self.payload.len() > MAX_UDP_PAYLOAD {
                    return Err(ProtoError::TooLarge {
                        typ: self.typ.name(),
                        len: self.payload.len(),
                        max: MAX_UDP_PAYLOAD,
                    });
                }
            }
            FrameType::Ping | FrameType::Pong => {
                if self.payload.len() != PING_LEN {
                    return Err(ProtoError::malformed(
                        self.typ,
                        format!(
                            "payload must be {PING_LEN} bytes, got {}",
                            self.payload.len()
                        ),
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
    /// v1 only: the plaintext token. Empty (and omitted on the wire) for v2.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
    /// v2 only: `"hmac-sha256"`. Empty (and omitted) for v1.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub auth: String,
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
    /// v1: plaintext token in `HELLO.token`.
    pub const VERSION_TOKEN: u32 = 1;
    /// v2: HMAC challenge/response (`CHALLENGE` / `AUTH`).
    pub const VERSION_HMAC: u32 = 2;
    /// Legacy alias for the token version.
    pub const VERSION: u32 = Self::VERSION_TOKEN;
}

/// Payload of `HELLO_OK` (server → client).
///
/// `pool_target` is the number of work connections the client keeps warm.
/// v1.1 dropped `transport` / `stream_window` together with the mux transport.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HelloOkPayload {
    pub session: String,
    pub heartbeat_sec: u64,
    pub pool_target: u32,
}

/// Payload of `HELLO_ERR` (server → client); `ATTACH_ERR` has the same shape.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HelloErrPayload {
    pub code: String,
    pub message: String,
}

/// Payload of `CHALLENGE` (server -> client, v2): a 32-hex, connection-scoped
/// nonce. Never reused for another handshake.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChallengePayload {
    pub nonce: String,
}

/// Payload of `AUTH` (client -> server, v2): hex HMAC-SHA256 of
/// `pierce-auth-v2\n{client_id}\n{role}\n{nonce}` keyed by the token.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthPayload {
    pub mac: String,
}

/// Payload of `ATTACH` (pool): `{"tunnel":"web1","mode":"https"}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AttachPayload {
    pub tunnel: String,
    #[serde(default = "default_https_mode")]
    pub mode: String,
    /// `mode=port` transport overlay: `"udp"` selects the datagram relay; empty
    /// (omitted on the wire) means the TCP stream path.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub proto: String,
    /// v3 §8.3: L7 path split target. The client dials this instead of the
    /// tunnel's configured `local`; empty means "use the configured local".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub upstream: String,
}

/// Payload of a `UDP_DATAGRAM` frame in the server → client direction: one
/// datagram from the public client, addressed at the tunnel's `local` target.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UdpInPayload {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub src: String,
    pub data: String,
}

/// Payload of a `UDP_DATAGRAM` frame in the client → server direction: the
/// reply (or any datagram) back from the local target, carrying the public
/// peer's original address so the server can send it back to the right source.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UdpOutPayload {
    pub dst: String,
    pub data: String,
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
/// `mode` is `http` | `https` | `tcp` | `port` (defaults to `https` when
/// omitted). `proto` is `mode=port` only (`"udp"` for the datagram relay,
/// omitted for TCP so existing JSON stays unchanged).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfigTunnel {
    pub name: String,
    #[serde(default = "default_https_mode")]
    pub mode: String,
    pub local: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub proto: String,
}

fn default_https_mode() -> String {
    "https".to_string()
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// An update order pushed to one client over `CONFIG`.
///
/// The console already knows the release it wants this client to run, so the
/// client does not have to poll a manifest: it downloads `url`, checks
/// `sha256` and installs it right away.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ClientUpdateDirective {
    pub version: String,
    pub url: String,
    #[serde(default)]
    pub sha256: String,
    /// Archive size in bytes; `0` = not declared (the digest is the check).
    #[serde(default)]
    pub size: u64,
    /// Download timeout; the client clamps it into a sane range.
    #[serde(default)]
    pub timeout_sec: u64,
    /// Console explicitly allows a temporary replacement in a container.
    #[serde(default, skip_serializing_if = "is_false")]
    pub force: bool,
}

/// What the client reports back about an update over `STATS`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ClientUpdateReport {
    /// `updating` | `updated` | `failed`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_version: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

impl ClientUpdateReport {
    pub fn new(state: impl Into<String>, target_version: Option<String>) -> Self {
        Self {
            state: state.into(),
            target_version,
            error: String::new(),
        }
    }

    pub fn with_error(mut self, error: impl Into<String>) -> Self {
        self.error = error.into();
        self
    }
}

/// Payload of `CONFIG` (server → client, control connection).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ConfigPayload {
    pub tunnels: Vec<ConfigTunnel>,
    /// Effective idle pool target for this client (server-managed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_target: Option<u32>,
    /// Effective pool upper bound for this client (server-managed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_max: Option<u32>,
    /// `Some(true|false)` forces bound-direct on/off; `None` = auto
    /// (single tunnel enables bound direct). Server-managed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct: Option<bool>,
    /// The release this client should be running (server-managed, optional).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<ClientUpdateDirective>,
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
    /// Last update outcome, when there is one to report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<ClientUpdateReport>,
    /// `container` | `bare` (defaults to empty for old clients).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub deploy: String,
    /// Manifest target id, e.g. `linux-x86_64`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target: String,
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

// ---------------------------------------------------------------------------
// base64 (small, dependency-free codec for UDP_DATAGRAM payloads)
// ---------------------------------------------------------------------------

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 (with `=` padding), used to carry raw datagrams inside a
/// JSON frame without escaping problems.
pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(B64_ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(B64_ALPHABET[(n >> 6) as usize & 63] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ALPHABET[n as usize & 63] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Decode standard base64. Returns `None` on any malformed input.
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut vals: Vec<u8> = Vec::with_capacity(text.len());
    for (i, c) in text.bytes().enumerate() {
        match c {
            b'A'..=b'Z' => vals.push(c - b'A'),
            b'a'..=b'z' => vals.push(c - b'a' + 26),
            b'0'..=b'9' => vals.push(c - b'0' + 52),
            b'+' => vals.push(62),
            b'/' => vals.push(63),
            b'=' => {
                // Padding is only valid in the final block.
                if i + 4 < text.len() {
                    return None;
                }
            }
            b' ' | b'\n' | b'\r' | b'\t' => {}
            _ => return None,
        }
    }
    if vals.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(vals.len() / 4 * 3);
    for chunk in vals.chunks(4) {
        let n = ((chunk[0] as u32) << 18)
            | ((*chunk.get(1).unwrap_or(&0) as u32) << 12)
            | ((*chunk.get(2).unwrap_or(&0) as u32) << 6)
            | (*chunk.get(3).unwrap_or(&0) as u32);
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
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
        let decoded = codec
            .decode(&mut buf)
            .expect("decode")
            .expect("complete frame");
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
        assert_eq!(
            &encoded[..10],
            &[0x11, 0x7f, 0x01, 0x02, 0x03, 0x04, 0, 0, 0, 3]
        );
        assert_eq!(&encoded[10..], b"abc");
    }

    #[test]
    fn all_frame_types_roundtrip() {
        for typ in FrameType::all() {
            let frame = match typ {
                // 0x10-0x13 are reserved (mux removed in v1.1): they must still
                // decode so a peer that sends them gets a GOAWAY, not a hang.
                FrameType::Data => Frame::new(FrameType::Data, 0, Bytes::new()),
                FrameType::Window => Frame::new(FrameType::Window, 0, Bytes::new()),
                FrameType::Close => Frame::new(FrameType::Close, 0, Bytes::new()),
                FrameType::Open => Frame::new(FrameType::Open, 0, Bytes::new()),
                FrameType::Ping => Frame::ping(&[1, 2, 3, 4, 5, 6, 7, 8]),
                FrameType::Pong => Frame::pong(&[1, 2, 3, 4, 5, 6, 7, 8]),
                FrameType::UdpDatagram => Frame::udp_in("127.0.0.1:5353", b"dgram").unwrap(),
                FrameType::UdpDatagramBin => Frame::udp_bin("127.0.0.1:5353", b"dgram").unwrap(),
                FrameType::GoAway => Frame::goaway("shutdown").unwrap(),
                FrameType::Hello => Frame::json(
                    FrameType::Hello,
                    0,
                    &HelloPayload {
                        magic: "PIERCE".into(),
                        version: 1,
                        client_id: "home".into(),
                        token: "deadbeef".into(),
                        auth: String::new(),
                        role: "control".into(),
                        work_conns: 4,
                        client_version: crate::CLIENT_VERSION.to_string(),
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
                        pool_target: 16,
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
                FrameType::Challenge => Frame::json(
                    FrameType::Challenge,
                    0,
                    &ChallengePayload {
                        nonce: "00112233445566778899aabbccddeeff".into(),
                    },
                )
                .unwrap(),
                FrameType::Auth => Frame::json(
                    FrameType::Auth,
                    0,
                    &AuthPayload {
                        mac: "ab".repeat(32),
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
                            proto: String::new(),
                        }],
                        ..Default::default()
                    },
                )
                .unwrap(),
                FrameType::Stats => {
                    Frame::json(FrameType::Stats, 0, &StatsPayload::default()).unwrap()
                }
                FrameType::Attach => Frame::json(
                    FrameType::Attach,
                    0,
                    &AttachPayload {
                        tunnel: "web1".into(),
                        mode: "https".into(),
                        proto: String::new(),
                        upstream: String::new(),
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
        assert_eq!(FrameType::Challenge.as_u8(), 0x04);
        assert_eq!(FrameType::Auth.as_u8(), 0x05);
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
    fn data_payload_limit_is_32k() {
        let ok = Frame::data(0, Bytes::from(vec![0u8; MAX_DATA_PAYLOAD]));
        roundtrip(ok);

        let too_big = Frame::data(0, Bytes::from(vec![0u8; MAX_DATA_PAYLOAD + 1]));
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
        let good = Frame::data(0, Bytes::from_static(b"ok"));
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
    fn decode_rejects_oversized_json_frame() {
        let mut buf = BytesMut::new();
        buf.put_u8(TYPE_CONFIG);
        buf.put_u8(0);
        buf.put_u32(0);
        buf.put_u32(MAX_OTHER_PAYLOAD as u32 + 1);
        let mut codec = FrameCodec::new();
        assert!(matches!(
            codec.decode(&mut buf),
            Err(ProtoError::TooLarge { .. })
        ));
    }

    #[test]
    fn partial_frame_returns_none_then_completes() {
        let frame = Frame::data(0, Bytes::from_static(b"hello world"));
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
        let frame = Frame::data(0, Bytes::from_static(b"abcdef"));
        let encoded = encode_frame(&frame).unwrap();
        let mut buf = BytesMut::from(&encoded[..encoded.len() - 2]);
        let mut codec = FrameCodec::new();
        assert!(codec.decode_eof(&mut buf).is_err());
    }

    #[test]
    fn json_helpers_parse_payloads() {
        let hello = HelloPayload {
            magic: HelloPayload::MAGIC.into(),
            version: HelloPayload::VERSION,
            client_id: "home".into(),
            token: "t".into(),
            auth: String::new(),
            role: "work".into(),
            work_conns: 4,
            client_version: crate::CLIENT_VERSION.to_string(),
            tunnel: None,
        };
        let f = Frame::json(FrameType::Hello, 0, &hello).unwrap();
        let back: HelloPayload = f.json_payload().unwrap();
        assert_eq!(back, hello);

        // Contract-mandated fields only (no client_version) must still parse.
        let raw =
            br#"{"magic":"PIERCE","version":1,"client_id":"home","token":"x","role":"control"}"#;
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
            pool_target: 16,
        };
        let f = Frame::json(FrameType::HelloOk, 0, &ok).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
        assert_eq!(v["session"], "0123456789abcdef");
        assert_eq!(v["heartbeat_sec"], 15);
        assert_eq!(v["pool_target"], 16);
        assert_eq!(
            v.as_object().unwrap().len(),
            3,
            "HELLO_OK carries exactly 3 fields"
        );
    }

    #[test]
    fn base64_roundtrip_and_udp_frames() {
        for data in [
            b"".as_slice(),
            b"x",
            b"hello udp",
            &[0u8, 255, 128, 1, 2, 3],
        ] {
            let enc = base64_encode(data);
            assert_eq!(base64_decode(&enc).as_deref(), Some(data));
        }
        let f = Frame::udp_in("1.2.3.4:5", b"ping").unwrap();
        assert_eq!(f.typ, FrameType::UdpDatagram);
        let p: UdpInPayload = f.json_payload().unwrap();
        assert_eq!(p.src, "1.2.3.4:5");
        assert_eq!(base64_decode(&p.data).unwrap(), b"ping");
        let f = Frame::udp_out("1.2.3.4:5", &[0u8, 1, 2]).unwrap();
        let p: UdpOutPayload = f.json_payload().unwrap();
        assert_eq!(p.dst, "1.2.3.4:5");
        assert_eq!(base64_decode(&p.data).unwrap(), vec![0u8, 1, 2]);
        // Binary frame round-trips without base64 and parses both flavours.
        let bin = Frame::udp_bin("1.2.3.4:5", b"raw").unwrap();
        assert_eq!(bin.typ, FrameType::UdpDatagramBin);
        assert_eq!(
            bin.udp_datagram().unwrap(),
            ("1.2.3.4:5".into(), Bytes::from_static(b"raw"))
        );
        let legacy = Frame::udp_in("5.6.7.8:9", b"old").unwrap();
        assert_eq!(legacy.typ, FrameType::UdpDatagram);
        assert_eq!(
            legacy.udp_datagram().unwrap(),
            ("5.6.7.8:9".into(), Bytes::from_static(b"old"))
        );
        // Omitted `proto` keeps the AttachPayload JSON shape unchanged.
        let f = Frame::json(
            FrameType::Attach,
            0,
            &AttachPayload {
                tunnel: "web1".into(),
                mode: "port".into(),
                proto: String::new(),
                upstream: String::new(),
            },
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
        assert!(v.get("proto").is_none(), "{v}");
    }

    #[test]
    fn config_payload_carries_an_optional_update_directive() {
        // No directive: the field is absent, so pre-1.5 clients see the same
        // JSON they always did.
        let plain = ConfigPayload {
            tunnels: vec![ConfigTunnel {
                name: "web1".into(),
                mode: "https".into(),
                local: "127.0.0.1:8080".into(),
                proto: String::new(),
            }],
            pool_target: Some(32),
            pool_max: Some(128),
            direct: None,
            update: None,
        };
        let f = Frame::json(FrameType::Config, 0, &plain).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
        assert!(v.get("update").is_none(), "absent when there is no order");
        assert_eq!(
            v.as_object().unwrap().len(),
            3,
            "tunnels/pool_target/pool_max"
        );

        // With a directive: exactly the contract fields.
        let with_update = ConfigPayload {
            update: Some(ClientUpdateDirective {
                version: "v1.5.0".into(),
                url: "https://example.test/pkg.tar.gz".into(),
                sha256: "ab".repeat(32),
                size: 3208702,
                timeout_sec: 300,
                force: false,
            }),
            ..plain
        };
        let f = Frame::json(FrameType::Config, 0, &with_update).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
        assert_eq!(v["update"]["version"], "v1.5.0");
        assert_eq!(v["update"]["url"], "https://example.test/pkg.tar.gz");
        assert_eq!(v["update"]["sha256"], "ab".repeat(32));
        assert_eq!(v["update"]["size"], 3208702u64);
        assert_eq!(v["update"]["timeout_sec"], 300);
        assert_eq!(v["update"].as_object().unwrap().len(), 5);

        // And it survives the round trip.
        let back: ConfigPayload = f.json_payload().unwrap();
        assert_eq!(back.update, with_update.update);

        // A directive may omit the optional numbers (older console).
        let raw =
            br#"{"tunnels":[],"update":{"version":"v2","url":"https://h/x.tgz","sha256":"ff"}}"#;
        let p: ConfigPayload = serde_json::from_slice(raw).unwrap();
        let u = p.update.expect("directive parsed");
        assert_eq!(u.version, "v2");
        assert_eq!(u.size, 0);
        assert_eq!(u.timeout_sec, 0);
    }

    #[test]
    fn hello_v2_and_challenge_payloads_roundtrip() {
        let hello = HelloPayload {
            magic: HelloPayload::MAGIC.into(),
            version: HelloPayload::VERSION_HMAC,
            client_id: "home".into(),
            token: String::new(),
            auth: "hmac-sha256".into(),
            role: "control".into(),
            work_conns: 0,
            client_version: "1.0.0".into(),
            tunnel: None,
        };
        let f = Frame::json(FrameType::Hello, 0, &hello).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
        assert_eq!(v["version"], 2);
        assert_eq!(v["auth"], "hmac-sha256");
        assert!(v.get("token").is_none(), "v2 HELLO must omit the token");

        let challenge = Frame::json(
            FrameType::Challenge,
            0,
            &ChallengePayload {
                nonce: "00112233445566778899aabbccddeeff".into(),
            },
        )
        .unwrap();
        let parsed: ChallengePayload = challenge.json_payload().unwrap();
        assert_eq!(parsed.nonce.len(), 32);

        let auth = Frame::json(
            FrameType::Auth,
            0,
            &AuthPayload {
                mac: "ab".repeat(32),
            },
        )
        .unwrap();
        let parsed: AuthPayload = auth.json_payload().unwrap();
        assert_eq!(parsed.mac.len(), 64);
    }

    #[test]
    fn stats_payload_reports_update_state_and_omits_empty_fields() {
        let plain = StatsPayload::default();
        let f = Frame::json(FrameType::Stats, 0, &plain).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
        assert!(
            v.get("update").is_none(),
            "a client that never updates keeps the old shape"
        );

        let p = StatsPayload {
            tunnels: std::collections::BTreeMap::new(),
            update: Some(ClientUpdateReport::new("updating", Some("v1.5.0".into()))),
            ..StatsPayload::default()
        };
        let f = Frame::json(FrameType::Stats, 0, &p).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
        assert_eq!(v["update"]["state"], "updating");
        assert_eq!(v["update"]["target_version"], "v1.5.0");
        assert!(
            v["update"].get("error").is_none(),
            "no error key when there is none"
        );

        let failed =
            ClientUpdateReport::new("failed", Some("v1.5.0".into())).with_error("sha256 mismatch");
        let f = Frame::json(
            FrameType::Stats,
            0,
            &StatsPayload {
                tunnels: std::collections::BTreeMap::new(),
                update: Some(failed),
                ..StatsPayload::default()
            },
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
        assert_eq!(v["update"]["state"], "failed");
        assert_eq!(v["update"]["error"], "sha256 mismatch");

        let back: StatsPayload = f.json_payload().unwrap();
        assert_eq!(back.update.unwrap().state, "failed");
    }
}
