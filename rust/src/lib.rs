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

/// Version reported to the control plane (`StatsSnapshot.clients.*.version`),
/// printed in the local WebUI, and compared against the release manifest by the
/// self-update loop.
///
/// A release build injects the published tag (`PIERCE_VERSION=v1.4.0`) so the
/// binary reports the version it was actually released as instead of the
/// workspace crate version; without it this falls back to `Cargo.toml`, which
/// keeps plain `cargo build` / `cargo test` working.
pub const VERSION: &str = match option_env!("PIERCE_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};
