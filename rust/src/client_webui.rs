//! Local WebUI for `pierce-client`: configure the client in the browser.
//!
//! The page is embedded in the binary (no build step, no separate assets).
//! It only edits the bootstrap (how to reach the server + identity); the
//! tunnels / pool settings are managed on the server console and pushed over
//! `CONFIG` — the client applies them hot and writes them back into this file.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::CONTENT_LENGTH;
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

/// Directory of the running executable. Every relative default is anchored here
/// so the client never depends on the current working directory: the config
/// file, `update_state.json` and the WebUI write target all stay inside the
/// unpacked package directory next to `pierce-client`.
pub(crate) fn exe_dir() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_default();
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    exe.parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Lexically normalize `.` / `..` without touching the filesystem or symlinks.
fn normalize_lexically(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                // Never climb above a root / prefix; a pop at the root is a no-op.
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve a `--config` argument against an explicit base directory.
///
/// * absolute → used as given;
/// * relative (including a bare directory name) → joined onto `base`;
/// * a directory (existing, or ending in a separator) → `<dir>/client.toml`.
fn resolve_config_at(base: &Path, arg: &str) -> PathBuf {
    let raw = Path::new(arg);
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        base.join(raw)
    };
    let normalized = normalize_lexically(&joined);
    let looks_like_dir = normalized.is_dir() || arg.ends_with('/') || arg.ends_with('\\');
    if looks_like_dir {
        normalized.join("client.toml")
    } else {
        normalized
    }
}

/// Resolve the `--config` argument for the running client.
///
/// Relative arguments are anchored to the executable's directory (not the
/// current working directory). A directory means `<dir>/client.toml`.
pub fn resolve_config_path(arg: &str) -> PathBuf {
    resolve_config_at(&exe_dir(), arg)
}

/// Executable to replace: the running binary, or `<config dir>/pierce-client`.
fn update_exe(config_path: &Path) -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| {
        config_path
            .parent()
            .map(|d| d.join("pierce-client"))
            .unwrap_or_else(|| PathBuf::from("pierce-client"))
    })
}

/// Reuse the current command line for the replacement process.
fn update_args() -> Vec<std::ffi::OsString> {
    std::env::args_os().skip(1).collect()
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
    /// One runner per process, so the local upload and the directive worker
    /// share the same install lock and executable path.
    runner: Arc<UpdateRunner>,
    /// Set by a supervised local upload: exit 76 after the 202 response.
    exit_76: AtomicBool,
    tx: watch::Sender<Option<ClientFileConfig>>,
    shutdown: CancellationToken,
}

/// Bootstrap fields editable from the local WebUI. Server-managed fields
/// (tunnels / pool / pool_max / direct) are never edited here.
#[derive(Debug, Deserialize)]
struct ConfigInput {
    server: String,
    client_id: String,
    /// Empty = keep the stored token (the page never receives it back).
    #[serde(default)]
    token: String,
    /// Explicitly clear the stored token (the only way to remove it).
    #[serde(default)]
    clear_token: bool,
    /// Optional auth mode (`hmac` / `token`); absent keeps the stored value.
    #[serde(default)]
    auth: Option<String>,
    #[serde(default)]
    tls: bool,
    #[serde(default)]
    ca_file: Option<String>,
    #[serde(default = "default_update_keep_backups")]
    update_keep_backups: usize,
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
        let shutdown = CancellationToken::new();
        let runner = Arc::new(UpdateRunner::new(
            update_status.clone(),
            config_path.clone(),
            update_exe(&config_path),
            update_args(),
            shutdown.clone(),
        ));
        Arc::new(Webui {
            config_path,
            config: RwLock::new(initial),
            status: Arc::new(RwLock::new(ClientStatus::default())),
            update_status,
            update_queue: DirectiveQueue::new(),
            directive_tx,
            directive_rx: std::sync::Mutex::new(Some(directive_rx)),
            update_kick: Arc::new(tokio::sync::Notify::new()),
            runner,
            exit_76: AtomicBool::new(false),
            tx,
            shutdown,
        })
    }

    /// Apply a launcher marker left on disk: a terminal `healthy` / `rolled_back`
    /// state is merged into the status and the marker deleted; a `pending`
    /// marker is watched until the launcher decides.
    pub fn resolve_update_marker(&self) {
        let path = client_update::marker_path(&self.config_path);
        let Some(m) = client_update::read_marker(&path) else {
            return;
        };
        if m.state == client_update::MARKER_PENDING {
            client_update::spawn_marker_watcher(
                self.config_path.clone(),
                Some(self.update_status.clone()),
            );
        } else {
            client_update::resolve_update_marker(&self.config_path);
            if let Some(st) = client_update::load_status(&self.config_path) {
                let mut live = self
                    .update_status
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                live.state = st.state;
                live.version = st.version;
                live.latest_version = st.latest_version;
                live.last_error = st.last_error;
                live.last_updated_at = st.last_updated_at;
            }
        }
        tracing::debug!(path = %path.display(), "update marker resolved at startup");
    }

    /// Start the client supervisor and the worker that installs releases the
    /// server pushes over `CONFIG`.
    pub fn start(self: &Arc<Self>) {
        // Runs inside the runtime: a pending marker spawns a watcher task.
        self.resolve_update_marker();
        let me = self.clone();
        tokio::spawn(async move { me.supervise().await });

        let runner = self.update_runner();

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

    /// The process-wide update runner (shared with the directive worker).
    pub fn update_runner(&self) -> Arc<UpdateRunner> {
        self.runner.clone()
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
                    tracing::info!("client stopped for update");
                    return;
                }
            }
        }
    }

    /// Serve the WebUI on `listen` (default `127.0.0.1:8081`; remote setup uses an
    /// explicit address or an SSH tunnel).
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
                    tracing::info!("client webui stopping for update");
                    return Ok(());
                }
            };
            let me = self.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req| {
                    let me = me.clone();
                    async move {
                        let resp = me.clone().handle(req).await;
                        if me.exit_76.swap(false, Ordering::SeqCst) {
                            // Let hyper flush the 202 before the supervised
                            // process hands the restart to its launcher.
                            tokio::spawn(async {
                                tokio::time::sleep(Duration::from_millis(300)).await;
                                std::process::exit(client_update::EXIT_RESTART_FOR_UPDATE);
                            });
                        }
                        Ok::<_, std::convert::Infallible>(resp)
                    }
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
            (Method::POST, "/api/update/upload") => self.handle_upload(req).await,
            _ => err_json(404, "not found"),
        }
    }

    /// Raw-body local upload (`POST /api/update/upload?name=<file>`).
    async fn handle_upload(self: &Arc<Self>, req: Request<Incoming>) -> Response<Full<Bytes>> {
        let Some(len) = req
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
        else {
            return upload_err(400, "bad_request", "Content-Length 必须存在");
        };
        if let Some((status, code, message)) = upload_limit_error(len) {
            return upload_err(status, code, &message);
        }
        let filename = query_param(req.uri().query(), "name")
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| "upload.tar.gz".to_string());
        let force = query_param(req.uri().query(), "force")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let container = client_update::in_container();
        if container && !force {
            return upload_err(
                400,
                "container_upload_disabled",
                &format!(
                    "{}（如确需临时替换本容器，请勾选“仍要临时替换本容器”后重试）",
                    client_update::CONTAINER_UPDATE_NOTE
                ),
            );
        }
        let body = match req.into_body().collect().await {
            Ok(b) => b.to_bytes(),
            Err(e) => return upload_err(400, "bad_request", &format!("读取上传内容失败: {e}")),
        };
        if let Some((status, code, message)) = upload_limit_error(body.len() as u64) {
            return upload_err(status, code, &message);
        }
        let runner = self.update_runner();
        let guard = match runner.install_lock.clone().try_lock_owned() {
            Ok(g) => g,
            Err(_) => return upload_err(409, "update_in_progress", "已有更新正在执行"),
        };
        let result = client_update::install_local_archive(
            &runner,
            &body,
            &filename,
            &self.update_kick,
            force,
        )
        .await;
        drop(guard);
        match result {
            Ok(outcome) => {
                if outcome.exit_for_launcher {
                    self.exit_76.store(true, Ordering::SeqCst);
                }
                json_resp(
                    202,
                    &json!({"upload": {
                        "version": outcome.version,
                        "target": outcome.target,
                        "sha256": outcome.sha256,
                        "size": outcome.size,
                        "filename": filename,
                        "restarting": outcome.restarting,
                        "force": force && container,
                        "note": if force && container { client_update::CONTAINER_FORCE_NOTE } else { "" },
                    }}),
                )
            }
            Err(e) => upload_err(400, e.code(), e.message()),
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
        let cfg = disk.as_ref().or(mem.as_ref());
        config_json_for(cfg, &self.config_path)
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
        let deploy = client_update::deploy_mode();
        json!({
            "online": st.online,
            "last_error": st.last_error,
            "configured": configured,
            "bootstrap_ready": bootstrap_ready,
            "config_path": self.config_path,
            "container": deploy == "container",
            "deploy": deploy,
            "target": client_update::local_target_id().unwrap_or_default(),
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
            "version": st.version,
            "latest_version": st.latest_version,
            "last_error": st.last_error,
            "last_updated_at": st.last_updated_at,
            "note": st.note,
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
        let cfg = match merge_config(old.as_ref(), input) {
            Ok(c) => c,
            Err(e) => return err_json(400, &e),
        };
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

/// Token display hint: first 4 / last 4 characters, fully masked when short.
fn mask_token(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    if chars.len() <= 8 {
        return "•".repeat(chars.len());
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

/// One JSON shape for both "configured" and "no file yet" (no plaintext token).
fn config_json_for(cfg: Option<&ClientFileConfig>, config_path: &Path) -> serde_json::Value {
    let server = cfg.map(|c| c.server.clone()).unwrap_or_default();
    let client_id = cfg.map(|c| c.client_id.clone()).unwrap_or_default();
    let token = cfg.map(|c| c.token.as_str()).unwrap_or("");
    let tunnels: Vec<String> = cfg
        .map(|c| c.tunnels.iter().map(|t| t.name.clone()).collect())
        .unwrap_or_default();
    json!({
        "configured": cfg.is_some(),
        "bootstrap_ready": !server.trim().is_empty() && !client_id.trim().is_empty(),
        "server": server,
        "client_id": client_id,
        "token_set": !token.is_empty(),
        "token_hint": mask_token(token),
        "auth": cfg.map(|c| c.auth.clone()).unwrap_or_else(|| "hmac".to_string()),
        "tls": cfg.map(|c| c.tls).unwrap_or(false),
        "ca_file": cfg.and_then(|c| c.ca_file.clone()),
        "pool": cfg.and_then(|c| c.pool),
        "pool_max": cfg.and_then(|c| c.pool_max),
        "direct": cfg.and_then(|c| c.direct),
        "update_keep_backups": cfg.map(|c| c.update_keep_backups).unwrap_or(1),
        "tunnels": tunnels,
        "config_path": config_path,
    })
}

/// Merge the editable bootstrap fields with the stored config. Empty `token`
/// keeps the stored token; `clear_token` is the only way to erase it. Server
/// managed fields (tunnels / pool / direct) always come from `old`.
fn merge_config(
    old: Option<&ClientFileConfig>,
    input: ConfigInput,
) -> Result<ClientFileConfig, String> {
    let old_token = old.map(|c| c.token.clone()).unwrap_or_default();
    let typed = input.token.trim();
    let token = if input.clear_token {
        String::new()
    } else if typed.is_empty() {
        old_token
    } else {
        typed.to_string()
    };
    let auth = match input.auth {
        Some(a) if !a.trim().is_empty() => a.trim().to_ascii_lowercase(),
        _ => old
            .map(|c| c.auth.clone())
            .filter(|a| !a.trim().is_empty())
            .unwrap_or_else(|| "hmac".to_string()),
    };
    let cfg = ClientFileConfig {
        server: input.server.trim().to_string(),
        client_id: input.client_id.trim().to_string(),
        token,
        auth,
        tls: input.tls,
        ca_file: input
            .ca_file
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        pool: old.and_then(|c| c.pool),
        pool_max: old.and_then(|c| c.pool_max),
        direct: old.and_then(|c| c.direct),
        update_keep_backups: input.update_keep_backups.min(10),
        tunnels: old.map(|c| c.tunnels.clone()).unwrap_or_default(),
    };
    Ok(cfg)
}

/// Split a `host:port` value on the last colon, keeping IPv6 brackets
/// intact. Mirrors the JS in `INDEX_HTML`; the page itself does not call this.
#[cfg(test)]
fn split_server_host_port(server: &str) -> (String, String) {
    let raw = server.trim();
    if raw.is_empty() {
        return (String::new(), String::new());
    }
    if raw.starts_with('[') {
        if let Some(idx) = raw.find("]:") {
            return (raw[..idx + 1].to_string(), raw[idx + 2..].to_string());
        }
        return (raw.to_string(), String::new());
    }
    match raw.rfind(':') {
        Some(idx) => (raw[..idx].to_string(), raw[idx + 1..].to_string()),
        None => (raw.to_string(), String::new()),
    }
}

/// Rejoin host + port into the `server` string the API expects.
#[cfg(test)]
fn join_server_host_port(host: &str, port: &str) -> String {
    format!("{}:{}", host.trim(), port.trim())
}

/// Chinese validation message for the split server fields (empty = valid).
#[cfg(test)]
fn server_validation_error(host: &str, port: &str) -> Option<String> {
    if host.trim().is_empty() {
        return Some("服务器主机不能为空".to_string());
    }
    let port = port.trim();
    if port.is_empty() {
        return Some("服务器端口不能为空".to_string());
    }
    if !port.chars().all(|c| c.is_ascii_digit()) {
        return Some("服务器端口必须是 1–65535 的整数".to_string());
    }
    match port.parse::<u32>() {
        Ok(n) if (1..=65535).contains(&n) => None,
        _ => Some("服务器端口必须是 1–65535 的整数".to_string()),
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

fn upload_err(status: u16, code: &str, message: &str) -> Response<Full<Bytes>> {
    json_resp(
        status,
        &json!({"error": {"code": code, "message": message}}),
    )
}

/// `Some(413 payload_too_large)` when the upload exceeds the client limit.
fn upload_limit_error(len: u64) -> Option<(u16, &'static str, String)> {
    if len > client_update::MAX_UPLOAD {
        Some((
            413,
            "payload_too_large",
            format!("更新包超过 {} MiB", client_update::MAX_UPLOAD / 1024 / 1024),
        ))
    } else {
        None
    }
}

/// First value of `key` in a raw query string, percent-decoded.
fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    for pair in query.unwrap_or("").split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(decode_component(v));
        }
    }
    None
}

fn decode_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    out.push(((hi << 4) | lo) as u8);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod path_tests {
    use super::*;

    fn temp_base(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pierce-cfgpath-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn default_config_lands_in_exe_dir() {
        // ① no --config → <exeDir>/client.toml, absolute, independent of cwd.
        let got = resolve_config_path("client.toml");
        assert!(
            got.is_absolute(),
            "default config path must be absolute: {got:?}"
        );
        assert_eq!(got, exe_dir().join("client.toml"));
        // The "./client.toml" spelling must resolve to the same place.
        assert_eq!(
            resolve_config_path("./client.toml"),
            exe_dir().join("client.toml")
        );
    }

    #[test]
    fn relative_path_resolves_against_exe_dir() {
        // ② explicit relative path is joined onto the base, not cwd.
        let base = temp_base("rel");
        let got = resolve_config_at(&base, "sub/custom.toml");
        assert_eq!(got, base.join("sub").join("custom.toml"));
        // Dot segments are normalized but stay under the base.
        let got = resolve_config_at(&base, "./sub/./x.toml");
        assert_eq!(got, base.join("sub").join("x.toml"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn absolute_path_is_used_as_given() {
        // ③ absolute path untouched.
        let base = temp_base("abs");
        let got = resolve_config_at(&base, "/etc/pierce/client.toml");
        assert_eq!(got, PathBuf::from("/etc/pierce/client.toml"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn directory_argument_appends_client_toml() {
        // ④ an existing directory → <base>/<dir>/client.toml.
        let base = temp_base("dir");
        std::fs::create_dir_all(base.join("conf")).unwrap();
        assert_eq!(
            resolve_config_at(&base, "conf"),
            base.join("conf").join("client.toml")
        );
        // An absolute directory works the same way.
        let abs = base.join("conf");
        assert_eq!(
            resolve_config_at(&base, abs.to_str().unwrap()),
            abs.join("client.toml")
        );
        // A trailing separator is treated as a directory even if not created yet.
        assert_eq!(
            resolve_config_at(&base, "newdir/"),
            base.join("newdir").join("client.toml")
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_is_independent_of_current_working_directory() {
        // ⑤ anchored to the base; a base outside cwd still wins.
        let base = temp_base("cwd");
        let got = resolve_config_at(&base, "client.toml");
        assert_eq!(got, base.join("client.toml"));
        // And the public entry point always resolves under the exe dir.
        assert!(resolve_config_path("client.toml").starts_with(exe_dir()));
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;

    fn sample(token: &str) -> ClientFileConfig {
        client::parse_client_file(&format!(
            "server = \"1.2.3.4:5000\"\nclient_id = \"home\"\ntoken = \"{token}\"\nauth = \"hmac\"\npool = 16\n"
        ))
        .unwrap()
    }

    fn input(token: &str, clear_token: bool) -> ConfigInput {
        ConfigInput {
            server: " 1.2.3.4:5000 ".into(),
            client_id: " home ".into(),
            token: token.into(),
            clear_token,
            auth: None,
            tls: false,
            ca_file: None,
            update_keep_backups: 1,
        }
    }

    #[test]
    fn token_mask_is_head4_tail4_and_short_tokens_are_fully_masked() {
        assert_eq!(mask_token(""), "");
        assert_eq!(mask_token("12345678"), "••••••••");
        assert_eq!(mask_token("short"), "•••••");
        assert_eq!(mask_token("abcdefghijkl"), "abcd…ijkl");
        assert_eq!(mask_token("abcdefghijklmnop"), "abcd…mnop");
    }

    #[test]
    fn api_config_never_returns_the_plaintext_token() {
        let cfg = sample("abcdefghijkl");
        let v = config_json_for(Some(&cfg), Path::new("/tmp/client.toml"));
        assert!(v.get("token").is_none(), "{v}");
        assert_eq!(v["token_set"], true);
        assert_eq!(v["token_hint"], "abcd…ijkl");
        assert!(
            !v.to_string().contains("abcdefghijkl"),
            "plaintext token leaked: {v}"
        );

        let empty = config_json_for(None, Path::new("/tmp/client.toml"));
        assert_eq!(empty["token_set"], false);
        assert_eq!(empty["token_hint"], "");
    }

    #[test]
    fn saving_with_an_empty_token_keeps_the_stored_one() {
        let old = sample("abcdefghijkl");
        let cfg = merge_config(Some(&old), input("", false)).unwrap();
        assert_eq!(cfg.token, "abcdefghijkl");
        assert_eq!(cfg.server, "1.2.3.4:5000");
        assert_eq!(cfg.client_id, "home");
        assert_eq!(cfg.auth, "hmac");
        // Server-managed fields survive.
        assert_eq!(cfg.pool, Some(16));
    }

    #[test]
    fn upload_limit_is_413_and_page_has_the_upload_controls() {
        assert!(upload_limit_error(client_update::MAX_UPLOAD).is_none());
        let (status, code, message) =
            upload_limit_error(client_update::MAX_UPLOAD + 1).expect("over the cap");
        assert_eq!(status, 413);
        assert_eq!(code, "payload_too_large");
        assert!(message.contains("MiB"), "{message}");

        let html = INDEX_HTML;
        assert!(html.contains("id=\"update_file\""), "missing file input");
        assert!(html.contains("id=\"upload\""), "missing upload button");
        assert!(html.contains("id=\"upload_result\""), "missing result area");
        assert!(
            html.contains("/api/update/upload?name="),
            "page must call the local upload endpoint"
        );
        assert!(
            html.contains("id=\"last_update\""),
            "missing last-update line"
        );
        assert!(html.contains("上次更新：成功"), "missing success wording");
        assert!(html.contains(".zip"), "zip uploads must be accepted");
        assert!(
            html.contains("id=\"force_container\""),
            "missing container force checkbox"
        );
        assert!(
            html.contains("id=\"container_note\""),
            "missing container notice"
        );
        assert!(
            html.contains("仍要临时替换本容器"),
            "missing explicit container force wording"
        );
        assert!(
            html.contains("安装完成，正在重启并自检…（结果会在重启后显示）"),
            "missing post-install wording"
        );
    }

    #[test]
    fn a_typed_token_replaces_and_clear_token_erases_it() {
        let old = sample("abcdefghijkl");
        let cfg = merge_config(Some(&old), input("new-token", false)).unwrap();
        assert_eq!(cfg.token, "new-token");
        let cfg = merge_config(Some(&old), input("", true)).unwrap();
        assert_eq!(cfg.token, "");
    }
}

#[cfg(test)]
mod server_addr_tests {
    use super::*;

    #[test]
    fn splits_and_joins_host_port_including_ipv6() {
        assert_eq!(
            split_server_host_port("127.0.0.1:5000"),
            ("127.0.0.1".to_string(), "5000".to_string())
        );
        assert_eq!(
            split_server_host_port("[::1]:5000"),
            ("[::1]".to_string(), "5000".to_string())
        );
        assert_eq!(
            split_server_host_port("localhost:8080"),
            ("localhost".to_string(), "8080".to_string())
        );
        assert_eq!(
            split_server_host_port("example.com"),
            ("example.com".to_string(), String::new())
        );
        assert_eq!(join_server_host_port("127.0.0.1", "5000"), "127.0.0.1:5000");
        assert_eq!(join_server_host_port("[::1]", "5000"), "[::1]:5000");
    }

    #[test]
    fn invalid_port_reports_a_chinese_message() {
        assert!(server_validation_error("127.0.0.1", "1").is_none());
        assert!(server_validation_error("127.0.0.1", "65535").is_none());
        assert_eq!(
            server_validation_error("127.0.0.1", ""),
            Some("服务器端口不能为空".to_string())
        );
        assert_eq!(
            server_validation_error("127.0.0.1", "abc"),
            Some("服务器端口必须是 1–65535 的整数".to_string())
        );
        assert_eq!(
            server_validation_error("127.0.0.1", "0"),
            Some("服务器端口必须是 1–65535 的整数".to_string())
        );
        assert_eq!(
            server_validation_error("127.0.0.1", "65536"),
            Some("服务器端口必须是 1–65535 的整数".to_string())
        );
        assert_eq!(
            server_validation_error("", "5000"),
            Some("服务器主机不能为空".to_string())
        );
    }

    #[test]
    fn page_uses_two_inputs_and_submits_a_joined_server_string() {
        let html = INDEX_HTML;
        assert!(html.contains("id=\"server_host\""), "missing host input");
        assert!(html.contains("id=\"server_port\""), "missing port input");
        assert!(
            html.contains("inputmode=\"numeric\""),
            "port must be numeric"
        );
        assert!(html.contains("id=\"server_err\""), "missing error element");
        assert!(html.contains("splitServerHostPort"), "missing split helper");
        assert!(html.contains("joinServerHostPort"), "missing join helper");
        assert!(
            html.contains("server: joinServerHostPort("),
            "save must submit the joined `server` string"
        );
        assert!(
            !html.contains("$('server').value"),
            "the single #server input must be gone"
        );
    }
}
