//! `pierce-client` — the Pierce data plane client: outbound tunnel to a
//! Pierce server, dialing local targets on `ATTACH`.
//!
//! The local WebUI is the primary way to configure the client: it starts even
//! without a config file, saving writes `--config` and hot-applies it.

use anyhow::{Context, Result};
use clap::Parser;

use pierce_core::client;
use pierce_core::client_webui::{self, Webui};

#[derive(Parser, Debug)]
#[command(
    name = "pierce-client",
    version,
    about = "Pierce data plane client (outbound tunnel + local config WebUI)"
)]
struct Args {
    /// Path to the client TOML config file (a directory means `<dir>/client.toml`).
    #[arg(long, default_value = "./client.toml")]
    config: String,
    /// Listen address of the local config WebUI.
    #[arg(long, default_value = "0.0.0.0:8081")]
    webui_listen: String,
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

    let config_path = client_webui::resolve_config_path(&args.config);
    // A missing or broken config is not fatal: the WebUI comes up and lets
    // the user fill it in (and saving writes the file back).
    let initial = match client::load_client_config(&config_path.to_string_lossy()) {
        Ok(cfg) => Some(cfg),
        Err(e) => {
            tracing::warn!(error = %e, "client config not loaded; starting unconfigured");
            None
        }
    };

    let webui = Webui::new(config_path, initial);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("pierce-client")
        .build()
        .context("build tokio runtime")?;
    rt.block_on(async move {
        webui.start();
        let listen = args.webui_listen.clone();
        let mut web = {
            let webui = webui.clone();
            tokio::spawn(async move { webui.serve(&listen).await })
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            r = &mut web => {
                if let Ok(Err(e)) = r {
                    tracing::error!(error = %e, "client webui unavailable; client keeps running");
                }
                // WebUI is gone (e.g. port in use): keep the data plane alive.
                let _ = tokio::signal::ctrl_c().await;
            }
        }
        Ok(())
    })
}
