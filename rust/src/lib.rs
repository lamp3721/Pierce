//! pierce_core: the Rust data plane for Pierce (binaries `pierce-server` / `pierce-client`).
//!
//! * [`proto`] — 10-byte header frame codec for the tunnel wire protocol.
//! * [`io`] — one boxed stream type for every tunnel-side socket.
//! * [`splice`] — Linux `splice(2)` zero-copy relay.
//! * [`server`] — public gateway (SNI/Host routing) + tunnel listener + unix control port.
//! * [`client`] — outbound tunnel client.

pub mod auth;
pub mod config;
pub mod error;
pub mod io;
pub mod proto;
pub mod relay;
pub mod splice;
pub mod tls;
pub mod tuning;
pub mod util;

pub mod server;

pub mod client;
pub mod client_update;
pub mod client_webui;

/// Server release version: `PIERCE_SERVER_VERSION` → legacy `PIERCE_VERSION`
/// → workspace crate version. A release build injects the published tag so the
/// binary reports the version it was actually released as.
pub const SERVER_VERSION: &str = match option_env!("PIERCE_SERVER_VERSION") {
    Some(v) => v,
    None => match option_env!("PIERCE_VERSION") {
        Some(v) => v,
        None => env!("CARGO_PKG_VERSION"),
    },
};

/// Client release version: `PIERCE_CLIENT_VERSION` → legacy `PIERCE_VERSION`
/// → workspace crate version. Reported to the control plane
/// (`StatsSnapshot.clients.*.version`), shown in the local WebUI, and compared
/// against a server-pushed update version before it is installed.
pub const CLIENT_VERSION: &str = match option_env!("PIERCE_CLIENT_VERSION") {
    Some(v) => v,
    None => match option_env!("PIERCE_VERSION") {
        Some(v) => v,
        None => env!("CARGO_PKG_VERSION"),
    },
};

#[cfg(test)]
mod version_tests {
    use super::*;

    #[test]
    fn client_version_prefers_its_own_env_then_legacy_then_crate() {
        // Compile-time fallback chain: PIERCE_CLIENT_VERSION first, then the
        // legacy PIERCE_VERSION, then CARGO_PKG_VERSION.
        match option_env!("PIERCE_CLIENT_VERSION") {
            Some(v) => assert_eq!(CLIENT_VERSION, v, "PIERCE_CLIENT_VERSION wins"),
            None => match option_env!("PIERCE_VERSION") {
                Some(v) => assert_eq!(CLIENT_VERSION, v, "legacy PIERCE_VERSION"),
                None => assert_eq!(CLIENT_VERSION, env!("CARGO_PKG_VERSION")),
            },
        }
    }

    #[test]
    fn server_version_prefers_its_own_env_then_legacy_then_crate() {
        match option_env!("PIERCE_SERVER_VERSION") {
            Some(v) => assert_eq!(SERVER_VERSION, v, "PIERCE_SERVER_VERSION wins"),
            None => match option_env!("PIERCE_VERSION") {
                Some(v) => assert_eq!(SERVER_VERSION, v, "legacy PIERCE_VERSION"),
                None => assert_eq!(SERVER_VERSION, env!("CARGO_PKG_VERSION")),
            },
        }
    }
}
