//! The data plane's error type: everything on the hot path returns this, so a
//! failure can be classified (and mapped to an HTTP status / GOAWAY reason)
//! without string matching.
//!
//! # Error convention
//!
//! The data plane uses [`PierceError`]. Clients and updates are application
//! layer code and use `anyhow`; at the boundary (STATS reports, logs, control
//! responses) application errors are converted into reported messages/logs
//! instead of leaking into the data plane's error type.

#[derive(Debug, thiserror::Error)]
pub enum PierceError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol: {0}")]
    Proto(#[from] crate::proto::ProtoError),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// No work connection available for this client/tunnel.
    #[error("no idle work connection")]
    NoIdle,
    /// Pool capacity or waiter limit exhausted (HTTP 503 busy).
    #[error("pool busy")]
    Busy,
    /// The client refused to attach (dial failed, unknown tunnel, …).
    #[error("attach failed: {0}")]
    Attach(String),
    /// The client has no live control connection.
    #[error("client offline")]
    Offline,
    /// The upstream (local service) failed or timed out.
    #[error("upstream: {0}")]
    Upstream(String),
    /// Bad `apply` payload.
    #[error("config: {0}")]
    Config(String),
    /// Certificate / TLS setup problem.
    #[error("tls: {0}")]
    Tls(String),
}

pub type Result<T> = std::result::Result<T, PierceError>;
