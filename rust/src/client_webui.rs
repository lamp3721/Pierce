//! Local WebUI for `pierce-client`: configure the client in the browser.
//!
//! The page is embedded in the binary (no build step, no separate assets).
//! It only edits the bootstrap (how to reach the server + identity); the
//! tunnels / pool settings are managed on the server console and pushed over
//! `CONFIG` — the client applies them hot and writes them back into this file.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::client::{self, ClientFileConfig, ClientStatus, SharedStatus};
use crate::client_update::{self, DirectiveQueue, SharedUpdateStatus, UpdateHandle, UpdateRunner};
use crate::proto::ClientUpdateDirective;

const INDEX_HTML: &str = include_str!("client_webui.html");

/// `--config` may name a file or a directory (a directory means `<dir>/client.toml`).
pub fn resolve_config_path(arg: &str) -> PathBuf {
    let p = PathBuf::from(arg);
    if p.is_dir() {
        p.join("client.toml")
    } else {
        p
    }
}

pub struct Webui {
    config_path: PathBuf,
    config: RwLock<Option<ClientFileConfig>>,
    status: SharedStatus,
    update_status: SharedUpdateStatus,
    /// One install at a time across the self-check loop and server directives.
    update_queue: Arc<DirectiveQueue>,
    /// Directives handed to the worker started by `start()`.
    directive_tx: tokio::sync::mpsc::UnboundedSender<ClientUpdateDirective>,
    directive_rx:
        std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<ClientUpdateDirective>>>,
    /// Wakes the control loop so update states go out on `STATS` at once.
    update_kick: Arc<tokio::sync::Notify>,
    tx: watch::Sender<Option<ClientFileConfig>>,
    shutdown: CancellationToken,
}

/// Bootstrap fields editable from the local WebUI. Server-managed fields
/// (tunnels / pool / pool_max / direct) are never edited here.
#[derive(Debug, Deserialize)]
struct ConfigInput {
    server: String,
    client_id: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    tls: bool,
    #[serde(default)]
    ca_file: Option<String>,
    #[serde(default)]
    update_url: String,
    #[serde(default = "default_update_interval_sec")]
    update_interval_sec: u64,
    #[serde(default = "default_update_timeout_sec")]
    update_timeout_sec: u64,
    #[serde(default = "default_update_keep_backups")]
    update_keep_backups: usize,
}

fn default_update_interval_sec() -> u64 {
    3600
}

fn default_update_timeout_sec() -> u64 {
    300
}

fn default_update_keep_backups() -> usize {
    1
}

impl Webui {
    pub fn new(config_path: PathBuf, initial: Option<ClientFileConfig>) -> Arc<Webui> {
        let (tx, _rx) = watch::channel(initial.clone());
        // Load any update status persisted by a previous (possibly replaced)
        // process so the WebUI shows it right after a restart.
        let update_status: SharedUpdateStatus = Arc::new(RwLock::new(
            client_update::load_status(&config_path).unwrap_or_default(),
        ));
        let (directive_tx, directive_rx) = tokio::sync::mpsc::unbounded_channel();
        Arc::new(Webui {
            config_path,
            config: RwLock::new(initial),
            status: Arc::new(RwLock::new(ClientStatus::default())),
            update_status,
            update_queue: DirectiveQueue::new(),
            directive_tx,
            directive_rx: std::sync::Mutex::new(Some(directive_rx)),
            update_kick: Arc::new(tokio::sync::Notify::new()),
            tx,
            shutdown: CancellationToken::new(),
        })
    }

    /// Start the client supervisor, the self-update loop and the worker that
    /// installs releases the server pushes over `CONFIG`.
    pub fn start(self: &Arc<Self>) {
        let me = self.clone();
        tokio::spawn(async move { me.supervise().await });

        let runner = self.update_runner();
        let r = runner.clone();
        let q = self.update_queue.clone();
        tokio::spawn(async move { client_update::run_update_loop(r, q).await });

        let rx = self
            .directive_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(rx) = rx {
            let runner = runner.clone();
            let queue = self.update_queue.clone();
            let kick = self.update_kick.clone();
            tokio::spawn(async move {
                client_update::run_directive_worker(runner, queue, rx, kick).await
            });
        }
    }

    /// Channel handle the data plane uses to receive update directives and to
    /// report their state back over `STATS`.
    pub fn update_handle(&self) -> UpdateHandle {
        UpdateHandle {
            status: self.update_status.clone(),
            directives: self.directive_tx.clone(),
            kick: self.update_kick.clone(),
        }
    }

    /// Build the update runner: replace/restart the current executable, reusing
    /// the current command line for the replacement process.
    pub fn update_runner(&self) -> Arc<UpdateRunner> {
        let exe = std::env::current_exe().unwrap_or_else(|_| {
            // Fallback: the config dir's `pierce-client`.
            self.config_path
                .parent()
                .map(|d| d.join("pierce-client"))
                .unwrap_or_else(|| PathBuf::from("pierce-client"))
        });
        let args = std::env::args_os().skip(1).collect::<Vec<_>>();
        Arc::new(UpdateRunner::new(
            self.update_status.clone(),
            self.config_path.clone(),
            exe,
            args,
            self.shutdown.clone(),
        ))
    }

    async fn supervise(self: Arc<Self>) {
        let mut rx = self.tx.subscribe();
        loop {
            let cur = rx.borrow_and_update().clone();
            let Some(cfg) = cur else {
                if let Ok(mut st) = self.status.write() {
                    st.online = false;
                }
                if rx.changed().await.is_err() {
                    return;
                }
                continue;
            };
            if cfg.server.trim().is_empty() || cfg.client_id.trim().is_empty() {
                // A freshly generated default file has an empty bootstrap: the
                // WebUI is what fills it in, so do not dial an empty address.
                if let Ok(mut st) = self.status.write() {
                    st.online = false;
                    st.last_error = None;
                }
                if rx.changed().await.is_err() {
                    return;
                }
                continue;
            }
            let cancel = CancellationToken::new();
            let mut run = {
                let cancel = cancel.clone();
                let status = self.status.clone();
                let path = self.config_path.clone();
                let update = self.update_handle();
                tokio::spawn(async move {
                    client::run_until(cfg, cancel, status, Some(path), Some(update)).await
                })
            };
            tokio::select! {
                r = &mut run => {
                    match r {
                        Ok(Err(e)) => tracing::warn!(error = %e, "client run stopped"),
                        _ => tracing::debug!("client run stopped"),
                    }
                    // Unexpected exit: wait a moment, then re-read the config.
                    tokio::select! {
                        _ = rx.changed() => {}
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                }
                c = rx.changed() => {
                    cancel.cancel();
                    let _ = run.await;
                    if c.is_err() {
                        return;
                    }
                }
                _ = self.shutdown.cancelled() => {
                    cancel.cancel();
                    let _ = run.await;
                    tracing::info!("client stopped for self-update");
                    return;
                }
            }
        }
    }

    /// Serve the WebUI on `listen` (e.g. `0.0.0.0:8081`).
    pub async fn serve(self: Arc<Self>, listen: &str) -> Result<()> {
        let listener = TcpListener::bind(listen)
            .await
            .with_context(|| format!("bind client webui {listen}"))?;
        tracing::info!(
            listen,
            config = %self.config_path.display(),
            "client webui listening"
        );
        loop {
            let (stream, _) = tokio::select! {
                r = listener.accept() => r?,
                _ = self.shutdown.cancelled() => {
                    tracing::info!("client webui stopping for self-update");
                    return Ok(());
                }
            };
            let me = self.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req| {
                    let me = me.clone();
                    async move { Ok::<_, std::convert::Infallible>(me.handle(req).await) }
                });
                let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    }

    async fn handle(self: Arc<Self>, req: Request<Incoming>) -> Response<Full<Bytes>> {
        let path = req.uri().path().to_string();
        match (req.method().clone(), path.as_str()) {
            (Method::GET, "/") | (Method::GET, "/index.html") => html(INDEX_HTML),
            (Method::GET, "/api/config") => json_resp(200, &self.config_json()),
            (Method::GET, "/api/status") => json_resp(200, &self.status_json()),
            (Method::GET, "/api/update") => json_resp(200, &self.update_json()),
            (Method::PUT, "/api/config") | (Method::POST, "/api/config") => {
                let body = match req.into_body().collect().await {
                    Ok(b) => b.to_bytes(),
                    Err(e) => return err_json(400, &format!("read body: {e}")),
                };
                self.save(&body)
            }
            _ => err_json(404, "not found"),
        }
    }

    /// Current on-disk config (server pushes rewrite the file, so the file is
    /// the freshest view of the server-managed fields).
    fn disk_config(&self) -> Option<ClientFileConfig> {
        client::load_client_config(&self.config_path.to_string_lossy()).ok()
    }

    fn config_json(&self) -> serde_json::Value {
        let disk = self.disk_config();
        let mem = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let cfg = disk.or(mem);
        match cfg {
            Some(c) => json!({
                "configured": true,
                "bootstrap_ready": !c.server.trim().is_empty() && !c.client_id.trim().is_empty(),
                "server": c.server,
                "client_id": c.client_id,
                "token": c.token,
                "tls": c.tls,
                "ca_file": c.ca_file,
                "pool": c.pool,
                "pool_max": c.pool_max,
                "direct": c.direct,
                "update_url": c.update_url,
                "update_interval_sec": c.update_interval_sec,
                "update_timeout_sec": c.update_timeout_sec,
                "update_keep_backups": c.update_keep_backups,
                "tunnels": c.tunnels.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
                "config_path": self.config_path,
            }),
            None => json!({
                "configured": false,
                "bootstrap_ready": false,
                "server": "",
                "client_id": "",
                "token": "",
                "tls": false,
                "ca_file": null,
                "pool": null,
                "pool_max": null,
                "direct": null,
                "update_url": "",
                "update_interval_sec": 3600,
                "update_timeout_sec": 300,
                "update_keep_backups": 1,
                "tunnels": [],
                "config_path": self.config_path,
            }),
        }
    }

    fn status_json(&self) -> serde_json::Value {
        let st = self
            .status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let configured = self.config_path.exists()
            || self
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .is_some();
        // A generated default file exists but has an empty bootstrap: the page
        // must still say "未配置" until the user fills in server + client_id.
        let bootstrap_ready = self
            .disk_config()
            .or_else(|| {
                self.config
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            })
            .map(|c| !c.server.trim().is_empty() && !c.client_id.trim().is_empty())
            .unwrap_or(false);
        json!({
            "online": st.online,
            "last_error": st.last_error,
            "configured": configured,
            "bootstrap_ready": bootstrap_ready,
            "config_path": self.config_path,
            "update": self.update_json(),
        })
    }

    fn update_json(&self) -> serde_json::Value {
        let st = self
            .update_status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        json!({
            "state": st.state.as_str(),
            "current_version": st.current_version,
            "latest_version": st.latest_version,
            "last_error": st.last_error,
            "last_updated_at": st.last_updated_at,
        })
    }

    fn save(&self, body: &[u8]) -> Response<Full<Bytes>> {
        let input: ConfigInput = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(e) => return err_json(400, &format!("请求格式错误: {e}")),
        };
        // Server-managed fields (tunnels / pool / direct) are owned by the
        // server console: keep whatever is on disk (last server push).
        let old = self.disk_config().or_else(|| {
            self.config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        });
        let cfg = ClientFileConfig {
            server: input.server.trim().to_string(),
            client_id: input.client_id.trim().to_string(),
            token: input.token.trim().to_string(),
            tls: input.tls,
            ca_file: input
                .ca_file
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            pool: old.as_ref().and_then(|c| c.pool),
            pool_max: old.as_ref().and_then(|c| c.pool_max),
            direct: old.as_ref().and_then(|c| c.direct),
            update_url: input.update_url.trim().to_string(),
            update_interval_sec: input.update_interval_sec.clamp(60, 86_400),
            update_timeout_sec: input.update_timeout_sec.clamp(30, 3_600),
            update_keep_backups: input.update_keep_backups.min(10),
            tunnels: old.map(|c| c.tunnels).unwrap_or_default(),
        };
        if !cfg.update_url.is_empty() && !cfg.update_url.starts_with("https://") {
            return err_json(400, "update_url must start with https://");
        }
        let text = client::render_client_toml(&cfg);
        if let Err(e) = client::parse_client_config(&text) {
            return err_json(400, &e.to_string());
        }
        if let Err(e) = client::write_atomic(&self.config_path, &text) {
            return err_json(500, &format!("写入配置文件失败: {e}"));
        }
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = Some(cfg.clone());
        if let Ok(mut st) = self.status.write() {
            st.online = false;
            st.last_error = None;
        }
        let _ = self.tx.send(Some(cfg));
        tracing::info!(config = %self.config_path.display(), "client config saved, hot-applying");
        json_resp(200, &json!({"ok": true, "config_path": self.config_path}))
    }
}

fn html(body: &'static str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/html; charset=utf-8")
        .header("cache-control", "no-store")
        .body(Full::new(Bytes::from_static(body.as_bytes())))
        .expect("static response")
}

fn json_resp(status: u16, v: &serde_json::Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json; charset=utf-8")
        .header("cache-control", "no-store")
        .body(Full::new(Bytes::from(v.to_string())))
        .expect("json response")
}

fn err_json(status: u16, msg: &str) -> Response<Full<Bytes>> {
    json_resp(status, &json!({"ok": false, "error": msg}))
}
