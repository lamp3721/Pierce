//! pierce-core: the Rust data plane for Pierce.
//!
//! * [`proto`] — 10-byte header frame codec for the tunnel wire protocol.
//! * [`mux`] — stream multiplexing with per-stream flow control.
//! * [`server`] — public gateway (SNI/Host routing) + tunnel listener + unix control port.
//! * [`client`] — outbound tunnel client.

pub mod config;
pub mod mux;
pub mod proto;
pub mod util;

pub mod server;

pub mod client;

/// Version reported to the control plane (`StatsSnapshot.clients.*.version`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
