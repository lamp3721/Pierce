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
    version = pierce_core::CLIENT_VERSION,
    about = "Pierce data plane client (outbound tunnel + local config WebUI)"
)]
struct Args {
    /// Path to the client TOML config file.
    ///
    /// Relative paths (including a bare directory name) are resolved against
    /// the `pierce-client` executable's directory, not the current working
    /// directory. A directory means `<dir>/client.toml`. A missing file is
    /// created with commented defaults on first start; an existing file is
    /// never overwritten.
    #[arg(long, default_value = "client.toml")]
    config: String,
    /// Listen address of the local config WebUI.
    #[arg(long, default_value = "127.0.0.1:8081")]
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
    // Absolute, anchored to the executable's directory: the config file (and
    // the update_state.json written next to it) stays inside the package no
    // matter which directory the client was launched from.
    tracing::info!(config = %config_path.display(), "client config path resolved");
    // First start without a config file: write a commented default one so the
    // user finds something to edit instead of an empty directory. An existing
    // file is never touched, and a write failure is not fatal.
    match client::ensure_config_file(&config_path) {
        Ok(true) => {
            let shown = std::path::absolute(&config_path).unwrap_or_else(|_| config_path.clone());
            tracing::info!(
                path = %shown.display(),
                "已生成默认 client.toml；浏览器打开 http://<本机>:8081 填写服务器与 token，保存即写入该文件"
            );
        }
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "生成默认 client.toml 失败，继续启动 WebUI")
        }
    }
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
