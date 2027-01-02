//! pierce-client: outbound control connection + warm work-connection pool.
//!
//! One transport (the pool). The client keeps `pool_target` work connections
//! ready; in bound direct mode (a single tunnel) each of them is already
//! dialed to `local`, so the server can forward bytes with zero frames.
//! `tls = true` in the TOML connects to the *gateway* port instead, negotiating
//! ALPN `pierce/1` so one public port serves both browsers and the tunnel.

mod config;
mod control_loop;
mod pool_supervisor;
mod state;

pub use config::{
    ensure_config_file, load_client_config, parse_client_config, parse_client_file,
    render_client_toml, ClientFileConfig, ClientTunnelCfg, DEFAULT_CLIENT_TOML,
};
pub use control_loop::{run, run_until};
pub use state::{write_atomic, ClientStatus, ClientTunnelStats, SharedStatus};

#[cfg(test)]
pub(crate) fn temp_dir(tag: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!(
        "pierce-ensure-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&p);
    p
}
