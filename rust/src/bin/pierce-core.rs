//! `pierce-core` — Pierce data plane (server + client in one binary).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use clap::{Args, Parser, Subcommand};
use tokio::net::UnixListener;

use pierce_core::client;
use pierce_core::server::{control, ServerState};

#[derive(Parser, Debug)]
#[command(
    name = "pierce-core",
    version,
    about = "Pierce data plane (gateway + tunnel)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Run the server: public gateway, tunnel listener and unix control port.
    Server(ServerArgs),
    /// Run the client: outbound tunnel to a pierce-core server.
    Client(ClientArgs),
}

#[derive(Args, Debug)]
struct ServerArgs {
    /// Control socket, e.g. `unix:/var/lib/pierce/control.sock`.
    #[arg(long)]
    control: String,
    /// Log level: error|warn|info|debug|trace
    #[arg(long, default_value = "info")]
    log_level: String,
}

#[derive(Args, Debug)]
struct ClientArgs {
    /// Path to the client TOML config.
    #[arg(long)]
    config: String,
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
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Server(args) => run_server(args),
        Cmd::Client(args) => run_client(args),
    }
}

fn run_server(args: ServerArgs) -> Result<()> {
    init_logging(&args.log_level);
    let path = control_socket_path(&args.control)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("pierce-core")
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
        tracing::info!(control = %path.display(), "pierce-core server starting");

        let state = ServerState::new();
        // Best-effort default listeners (8443/7000); `apply` rebinds as needed.
        state.start().await;

        let cancel = state.shutdown.clone();
        tokio::spawn(control::run_control_listener(
            listener,
            state.clone(),
            cancel.clone(),
        ));
        pierce_core::server::spawn_stats_pusher(state.clone(), cancel.clone());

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

fn run_client(args: ClientArgs) -> Result<()> {
    init_logging(&args.log_level);
    let cfg = client::load_client_config(&args.config)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("pierce-core-client")
        .build()
        .context("build tokio runtime")?;
    rt.block_on(async move {
        tokio::select! {
            r = client::run(cfg) => r,
            _ = tokio::signal::ctrl_c() => { Ok(()) }
        }
    })
}
