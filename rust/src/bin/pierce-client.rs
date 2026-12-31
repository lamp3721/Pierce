//! `pierce-client` — the Pierce data plane client: outbound tunnel to a
//! Pierce server, dialing local targets on `ATTACH`.

use anyhow::{Context, Result};
use clap::Parser;

use pierce_core::client;

#[derive(Parser, Debug)]
#[command(
    name = "pierce-client",
    version,
    about = "Pierce data plane client (outbound tunnel)"
)]
struct Args {
    /// Path to the client TOML config.
    #[arg(long)]
    config: String,
    /// Log level: error|warn|info|debug|trace
    #[arg(long, default_value = "info")]
    log_level: String,
}

fn init_logging(level: &str) {
    // Logs must go to stderr only so stdout stays clean.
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

fn main() -> Result<()> {
    let args = Args::parse();
    init_logging(&args.log_level);
    let cfg = client::load_client_config(&args.config)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("pierce-client")
        .build()
        .context("build tokio runtime")?;
    rt.block_on(async move {
        tokio::select! {
            r = client::run(cfg) => r,
            _ = tokio::signal::ctrl_c() => { Ok(()) }
        }
    })
}
