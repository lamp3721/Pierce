//! `pierce-server` — the Pierce data plane server: public gateway, tunnel
//! listener and unix control port. Configuration comes only from the control
//! plane (`apply` over the control socket).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use tokio::net::UnixListener;

use pierce_core::server::{control, ServerState};

#[derive(Parser, Debug)]
#[command(
    name = "pierce-server",
    version = pierce_core::SERVER_VERSION,
    about = "Pierce data plane server (gateway + tunnel entry + control port)"
)]
struct Args {
    /// Control socket, e.g. `unix:/var/lib/pierce/control.sock`.
    #[arg(long)]
    control: String,
    /// Log level: error|warn|info|debug|trace
    #[arg(long, default_value = "info")]
    log_level: String,
}

fn init_logging(level: &str) {
    // Logs must go to stderr only: the control port speaks NDJSON on its own
    // socket and stdout stays clean.
    let filter = std::env::var("PIERCE_LOG")
        .ok()
        .or_else(|| std::env::var("RUST_LOG").ok())
        .unwrap_or_else(|| level.to_string());
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .with_target(false)
        .try_init();
}

fn control_socket_path(arg: &str) -> Result<PathBuf> {
    if let Some(rest) = arg.strip_prefix("unix:") {
        if rest.is_empty() {
            return Err(anyhow!("--control unix: requires a path"));
        }
        Ok(PathBuf::from(rest))
    } else if arg.starts_with('/') || arg.starts_with('.') {
        Ok(PathBuf::from(arg))
    } else {
        Err(anyhow!(
            "unsupported --control {arg:?}: expected unix:<path>"
        ))
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    init_logging(&args.log_level);
    let path = control_socket_path(&args.control)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("pierce-server")
        .build()
        .context("build tokio runtime")?;
    rt.block_on(async move {
        if let Some(parent) = Path::new(&path).parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)
            .with_context(|| format!("bind control socket {}", path.display()))?;
        tracing::info!(control = %path.display(), "pierce-server starting");

        let data_dir: PathBuf = Path::new(&path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let state = ServerState::new();
        // Best-effort default listeners (tunnel 5000, public 80/443); `apply`
        // rebinds as needed.
        state.start().await;

        let cancel = state.shutdown.clone();
        tokio::spawn(control::run_control_listener(
            listener,
            state.clone(),
            cancel.clone(),
        ));
        pierce_core::server::spawn_stats_pusher(state.clone(), cancel.clone());
        pierce_core::server::spawn_pool_maintenance(state.clone(), cancel.clone());
        pierce_core::server::stats::spawn_stats_history(state.clone(), data_dir, cancel.clone());

        tokio::select! {
            _ = state.shutdown.cancelled() => { tracing::info!("shutdown requested"); }
            _ = tokio::signal::ctrl_c() => { tracing::info!("interrupted"); }
        }
        // Allow the control response to flush.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = std::fs::remove_file(&path);
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
