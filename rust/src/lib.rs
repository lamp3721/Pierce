//! pierce_core: the Rust data plane for Pierce (binaries `pierce-server` / `pierce-client`).
//!
//! * [`proto`] — 10-byte header frame codec for the tunnel wire protocol.
//! * [`io`] — one boxed stream type for every tunnel-side socket.
//! * [`splice`] — Linux `splice(2)` zero-copy relay.
//! * [`server`] — public gateway (SNI/Host routing) + tunnel listener + unix control port.
//! * [`client`] — outbound tunnel client.

pub mod config;
pub mod error;
pub mod io;
pub mod proto;
pub mod relay;
pub mod splice;
pub mod util;

pub mod server;

pub mod client;
pub mod client_update;
pub mod client_webui;

/// Version reported to the control plane (`StatsSnapshot.clients.*.version`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
