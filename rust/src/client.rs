//! pierce-client: outbound control connection + warm work-connection pool.
//!
//! One transport (the pool). The client keeps `pool_target` work connections
//! ready; in bound direct mode (a single tunnel) each of them is already
//! dialed to `local`, so the server can forward bytes with zero frames.
//! `tls = true` in the TOML connects to the *gateway* port instead, negotiating
//! ALPN `pierce/1` so one public port serves both browsers and the tunnel.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::Context as _;
use anyhow::{anyhow, bail, Result};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;

use crate::auth;
use crate::client_update::{is_newer, UpdateHandle, UpdateState};
use crate::io::{PrefixedStream, Stream};
use crate::proto::{
    base64_decode, write_frame, AttachPayload, AuthPayload, ChallengePayload, ConfigPayload,
    ConfigTunnel, Frame, FrameReader, FrameType, HelloErrPayload, HelloOkPayload, HelloPayload,
    NeedWorkPayload, StatsPayload, StatsTunnel, UdpInPayload, ALPN_TUNNEL,
};
use crate::proto::{ClientUpdateDirective, ClientUpdateReport};
use crate::relay::relay;
use crate::util::{now_ms, rand_u64};
use crate::CLIENT_VERSION;

/// Local dial timeout after `ATTACH` (§1.2.B).
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a UDP relay waits for the local target to answer one datagram.
const UDP_REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// Handshake timeout (§10 ruling 5).
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// Time allowed to answer a v2 `CHALLENGE` with `AUTH`.
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);

type BoxStream = Box<dyn Stream>;
type TunnelReader = FrameReader<ReadHalf<BoxStream>>;
type TunnelWriter = WriteHalf<BoxStream>;

/// `pierce-client --config <toml>` (§5).
#[derive(Debug, Clone, Deserialize)]
pub struct ClientFileConfig {
    pub server: String,
    pub client_id: String,
    #[serde(default)]
    pub token: String,
    /// Handshake authentication: `hmac` (v2 challenge/response, default) or
    /// `token` (v1 plaintext token; requires `allow_plain_token` on the server).
    #[serde(default = "default_auth")]
    pub auth: String,
    /// Connect to `server` over TLS with ALPN `pierce/1` (same-port entry).
    #[serde(default)]
    pub tls: bool,
    /// Optional PEM file to verify the server certificate. Without it the
    /// certificate is not verified (self-signed by default, §2).
    #[serde(default)]
    pub ca_file: Option<String>,
    /// Idle pool target.
    #[serde(default)]
    pub pool: Option<u32>,
    #[serde(default)]
    pub pool_max: Option<u32>,
    /// Force bound direct mode even with more than one tunnel configured.
    #[serde(default)]
    pub direct: Option<bool>,
    /// How many previous binaries to keep as `.bak0`, `.bak1`, … (default 1)
    /// when installing a server-pushed update.
    #[serde(default = "default_update_keep_backups")]
    pub update_keep_backups: usize,
    #[serde(default)]
    pub tunnels: Vec<ClientTunnelCfg>,
}

fn default_auth() -> String {
    "hmac".to_string()
}

fn default_update_keep_backups() -> usize {
    1
}

#[derive(Debug, Clone, Deserialize)]
pub struct ClientTunnelCfg {
    pub name: String,
    /// `http` | `https` | `tcp` | `port` (defaults to `https`).
    #[serde(default = "default_mode")]
    pub mode: String,
    /// `mode=port` transport: `tcp` (default) or `udp`.
    #[serde(default)]
    pub proto: String,
    /// Local target: `host:port` (TCP/UDP) or a unix socket path
    /// (`unix:/path.sock`, or a bare/relative socket path).
    pub local: String,
}

fn default_mode() -> String {
    "https".to_string()
}

pub fn parse_client_config(toml_str: &str) -> Result<ClientFileConfig> {
    let cfg: ClientFileConfig = toml::from_str(toml_str)?;
    if cfg.server.is_empty() {
        bail!("config: `server` is required");
    }
    if cfg.client_id.is_empty() {
        bail!("config: `client_id` is required");
    }
    if !cfg.auth.eq_ignore_ascii_case("hmac") && !cfg.auth.eq_ignore_ascii_case("token") {
        bail!("config: `auth` must be \"hmac\" or \"token\"");
    }
    Ok(cfg)
}

/// Parse a client TOML without the bootstrap checks.
///
/// An auto-generated `client.toml` starts with empty `server` / `client_id`:
/// the local WebUI is where the user fills them in. Reading such a file must
/// succeed (so the WebUI can show it and the next save can rewrite it); the
/// serving path is what refuses to run with an empty bootstrap.
pub fn parse_client_file(toml_str: &str) -> Result<ClientFileConfig> {
    Ok(toml::from_str(toml_str)?)
}

pub fn load_client_config(path: &str) -> Result<ClientFileConfig> {
    let text =
        std::fs::read_to_string(path).map_err(|e| anyhow!("cannot read config {path}: {e}"))?;
    parse_client_file(&text)
}

/// Default `client.toml` written on first start.
///
/// Everything the WebUI cannot edit for you lives here with a comment: the
/// bootstrap stays empty (the browser fills it in) and client updates are
/// pushed by the server.
pub const DEFAULT_CLIENT_TOML: &str = r#"# Pierce 客户端配置（首次启动自动生成；已存在则不会被覆盖）
#
# 默认 client.toml 放在 pierce-client 可执行文件同目录（与当前工作目录无关）；
# 不带 --config 时在此生成这份文件，已存在就一字不改，可放心反复重启。
#
# 接入方式看端口：填服务端隧道端口（默认 5000）→ tls = false；
# 填网关端口（和浏览器共用）→ tls = true，走 ALPN pierce/1。
# 隧道、连接池等运行配置由服务端控制台下发并写回本文件，这里只填接入信息。

server    = ""                  # 例如 "1.2.3.4:5000"
client_id = ""                  # 控制台「客户端」页新建后得到的 id
token     = ""                  # 控制台里生成的一次性 token
auth      = "hmac"              # hmac（挑战应答，默认）/ token（v1 明文 token）
tls       = false               # true 时用 TLS（ALPN pierce/1）连接 server
# ca_file = "/path/ca.pem"      # 可选：校验服务端证书；留空则不校验（适配自签）
pool      = 32                  # 预建的空闲连接数
pool_max  = 128                 # 连接数上限

# ---- 更新（可选）----
# 客户端不再主动拉取清单；更新由服务端控制台下发，客户端收到指令后下载并安装。
update_keep_backups = 1         # 替换后保留几份旧二进制（.bak0…）
"#;

/// Write a commented default `client.toml` when `path` does not exist.
///
/// Never overwrites an existing file, so a running client (and its WebUI) keeps
/// its own settings across restarts. Returns whether a file was created.
pub fn ensure_config_file(path: &Path) -> Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create config dir {}", parent.display()))?;
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    // `create_new` keeps a file that appeared meanwhile (another instance, a
    // config mount) intact: the loop is idempotent and never clobbers.
    let mut f = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => {
            return Err(anyhow!("create config {}: {e}", path.display()));
        }
    };
    use std::io::Write;
    f.write_all(DEFAULT_CLIENT_TOML.as_bytes())
        .with_context(|| format!("write config {}", path.display()))?;
    f.sync_all()
        .with_context(|| format!("fsync config {}", path.display()))?;
    Ok(true)
}

/// Live connection status of the client, shared with the local WebUI.
#[derive(Debug, Clone, Default)]
pub struct ClientStatus {
    pub online: bool,
    pub last_error: Option<String>,
}

pub type SharedStatus = Arc<RwLock<ClientStatus>>;

/// Atomically replace `path` with `text` (write temp + rename in same dir).
pub fn write_atomic(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "client.toml".to_string());
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    // The file carries the token / update state: create it 0600 before any
    // byte is written, so it is never group/world readable even briefly.
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    {
        use std::io::Write;
        let mut f = opts.open(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

/// Render a client config back to TOML (used by the local WebUI when saving).
pub fn render_client_toml(cfg: &ClientFileConfig) -> String {
    fn q(s: &str) -> String {
        toml::Value::String(s.to_string()).to_string()
    }
    let mut out = String::new();
    out.push_str("# Managed by pierce-client: bootstrap edited in the local WebUI,\n# tunnels / pool pushed by the server console. Hot-reloaded on change.\n");
    out.push_str(&format!("server    = {}\n", q(&cfg.server)));
    out.push_str(&format!("client_id = {}\n", q(&cfg.client_id)));
    out.push_str(&format!("token     = {}\n", q(&cfg.token)));
    out.push_str(&format!("auth      = {}\n", q(&cfg.auth)));
    out.push_str(&format!("tls       = {}\n", cfg.tls));
    if let Some(ca) = &cfg.ca_file {
        out.push_str(&format!("ca_file   = {}\n", q(ca)));
    }
    if let Some(p) = cfg.pool {
        out.push_str(&format!("pool      = {p}\n"));
    }
    if let Some(p) = cfg.pool_max {
        out.push_str(&format!("pool_max  = {p}\n"));
    }
    if let Some(d) = cfg.direct {
        out.push_str(&format!("direct    = {d}\n"));
    }
    out.push_str(&format!(
        "update_keep_backups = {}\n",
        cfg.update_keep_backups
    ));
    for t in &cfg.tunnels {
        out.push_str(&format!(
            "\n[[tunnels]]\nname  = {}\nmode  = {}\nlocal = {}\n",
            q(&t.name),
            q(&t.mode),
            q(&t.local)
        ));
        if !t.proto.is_empty() && t.proto != "tcp" {
            out.push_str(&format!("proto = {}\n", q(&t.proto)));
        }
    }
    out
}

#[derive(Debug, Default)]
pub struct ClientTunnelStats {
    pub rx_bytes: AtomicU64,
    pub tx_bytes: AtomicU64,
    pub dial_errors: AtomicU64,
}

impl crate::relay::ByteCounter for ClientTunnelStats {
    fn add_rx(&self, n: u64) {
        self.rx_bytes.fetch_add(n, Ordering::Relaxed);
    }

    fn add_tx(&self, n: u64) {
        self.tx_bytes.fetch_add(n, Ordering::Relaxed);
    }
}

struct State {
    cfg: ClientFileConfig,
    tunnels: RwLock<HashMap<String, ClientTunnelCfg>>,
    pool_target: AtomicU32,
    pool_max: AtomicU32,
    /// Work connections currently attached (borrowed by the server).
    attached: AtomicU32,
    heartbeat_sec: AtomicU64,
    stats: RwLock<HashMap<String, Arc<ClientTunnelStats>>>,
    ready: AtomicBool,
    config_seen: AtomicBool,
    ready_notify: tokio::sync::Notify,
    work_notify: tokio::sync::Notify,
    /// Bound-direct decision used by the current generation of work conns.
    binding: RwLock<Option<String>>,
    /// Connections the server explicitly asked for via `NEED_WORK{count}`.
    /// The client cannot observe a `Take` (bound-direct has no frames), so it
    /// honors the server's count when a ready connection was borrowed.
    need_work: AtomicU32,
    /// Cancelled when the tunnel table changes in a way that invalidates the
    /// existing work connections (bound tunnel appears/disappears).
    generation: RwLock<tokio_util::sync::CancellationToken>,
    generation_id: AtomicU64,
    /// Cancelled when this client run is stopped (config reload / shutdown).
    shutdown: CancellationToken,
    /// Forced bound-direct mode pushed by the server (`None` = auto).
    direct_override: RwLock<Option<bool>>,
    /// Where the server-pushed config is persisted (`--config`), if known.
    config_path: Option<PathBuf>,
    /// Server-pushed update machinery (absent when the caller has none, e.g.
    /// a bare `client::run`).
    update: Option<UpdateHandle>,
    /// Set once when an hmac client sees an old server and falls back to v1.
    auth_downgraded: AtomicBool,
}

impl State {
    #[cfg(test)]
    fn new(cfg: ClientFileConfig) -> Arc<State> {
        Self::with_shutdown(cfg, CancellationToken::new(), None, None)
    }

    fn with_shutdown(
        cfg: ClientFileConfig,
        shutdown: CancellationToken,
        config_path: Option<PathBuf>,
        update: Option<UpdateHandle>,
    ) -> Arc<State> {
        let mut tunnels = HashMap::new();
        for t in &cfg.tunnels {
            tunnels.insert(t.name.clone(), t.clone());
        }
        let direct_override = cfg.direct;
        Arc::new(State {
            pool_target: AtomicU32::new(cfg.pool.unwrap_or(32).max(1)),
            pool_max: AtomicU32::new(cfg.pool_max.unwrap_or(128).max(1)),
            attached: AtomicU32::new(0),
            heartbeat_sec: AtomicU64::new(crate::config::default_heartbeat_sec()),
            cfg,
            tunnels: RwLock::new(tunnels),
            stats: RwLock::new(HashMap::new()),
            ready: AtomicBool::new(false),
            config_seen: AtomicBool::new(false),
            ready_notify: tokio::sync::Notify::new(),
            work_notify: tokio::sync::Notify::new(),
            binding: RwLock::new(None),
            need_work: AtomicU32::new(0),
            generation: RwLock::new(CancellationToken::new()),
            generation_id: AtomicU64::new(0),
            shutdown,
            direct_override: RwLock::new(direct_override),
            config_path,
            update,
            auth_downgraded: AtomicBool::new(false),
        })
    }

    /// Bound direct mode (§1.2.A) applies when the client has exactly one
    /// tunnel (or `direct = true`): work connections are dialed to the local
    /// target ahead of time and the gateway forwards bytes with zero frames.
    fn direct_tunnel_of(&self, map: &HashMap<String, ClientTunnelCfg>) -> Option<String> {
        if map.is_empty() {
            return None;
        }
        // A `proto=udp` port tunnel has no pre-dialable stream, so it can never
        // be a bound-direct target (it uses the ATTACH + datagram path).
        let stream_target = |t: &ClientTunnelCfg| {
            !(t.mode.eq_ignore_ascii_case("port") && t.proto.eq_ignore_ascii_case("udp"))
        };
        let candidate = map
            .iter()
            .find(|(_, t)| stream_target(t))
            .map(|(name, _)| name.clone());
        let forced = *self
            .direct_override
            .read()
            .unwrap_or_else(|e| e.into_inner());
        match forced {
            Some(true) => candidate,
            // Explicit off: the server needs generic work connections so it
            // can pick per-request targets via ATTACH (TLS passthrough / path
            // splits).
            Some(false) => None,
            None if map.len() == 1 => candidate,
            None => None,
        }
    }

    fn direct_tunnel(&self) -> Option<String> {
        let map = self.tunnels.read().unwrap_or_else(|e| e.into_inner());
        self.direct_tunnel_of(&map)
    }

    fn tunnel_local(&self, name: &str) -> Option<String> {
        self.tunnels
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .map(|t| t.local.clone())
    }

    /// Directory a relative unix-socket `local` is anchored to: the config
    /// file's directory when known, otherwise the executable's directory.
    fn local_base_dir(&self) -> PathBuf {
        if let Some(p) = &self.config_path {
            if let Some(dir) = p.parent() {
                if !dir.as_os_str().is_empty() {
                    return dir.to_path_buf();
                }
            }
        }
        crate::client_webui::exe_dir()
    }

    /// Target for an `ATTACH`: the optional v3 `upstream` (L7 path split), else
    /// the tunnel's configured `local`, resolved like any other local target.
    fn attach_local(&self, tunnel: &str, upstream: &str) -> Option<String> {
        let local = if upstream.trim().is_empty() {
            self.tunnel_local(tunnel)?
        } else {
            upstream.trim().to_string()
        };
        Some(self.resolve_local(&local))
    }

    /// Resolve a relative unix-socket `local` against [`Self::local_base_dir`].
    /// `host:port` targets and absolute paths are returned unchanged.
    fn resolve_local(&self, local: &str) -> String {
        let t = local.trim();
        if !is_unix_local(t) {
            return local.to_string();
        }
        let raw = unix_target(t);
        if raw.is_empty() || Path::new(raw).is_absolute() {
            return local.to_string();
        }
        let resolved = self.local_base_dir().join(raw);
        format!("unix:{}", resolved.display())
    }

    fn tunnel_stats(&self, name: &str) -> Arc<ClientTunnelStats> {
        {
            let map = self.stats.read().unwrap_or_else(|e| e.into_inner());
            if let Some(s) = map.get(name) {
                return s.clone();
            }
        }
        let mut map = self.stats.write().unwrap_or_else(|e| e.into_inner());
        map.entry(name.to_string())
            .or_insert_with(|| Arc::new(ClientTunnelStats::default()))
            .clone()
    }

    fn set_tunnels(&self, tunnels: Vec<ConfigTunnel>) {
        let mut new_map: HashMap<String, ClientTunnelCfg> = HashMap::new();
        for t in tunnels {
            new_map.insert(
                t.name.clone(),
                ClientTunnelCfg {
                    name: t.name,
                    mode: t.mode,
                    proto: t.proto,
                    local: t.local,
                },
            );
        }
        // Compute the bound-direct decision from the *new* table and publish the
        // generation bump before the table itself, so a reader that sees the new
        // table always sees the new generation (no half-applied state).
        let new_binding = self.direct_tunnel_of(&new_map);
        let changed = {
            let mut b = self.binding.write().unwrap_or_else(|e| e.into_inner());
            if *b != new_binding {
                *b = new_binding;
                true
            } else {
                false
            }
        };
        if changed {
            tracing::debug!(
                binding = ?self.binding.read().unwrap_or_else(|e| e.into_inner()),
                "tunnel binding changed, resetting work pool"
            );
            {
                let mut g = self.generation.write().unwrap_or_else(|e| e.into_inner());
                g.cancel();
                *g = tokio_util::sync::CancellationToken::new();
            }
            self.generation_id.fetch_add(1, Ordering::Relaxed);
        }
        {
            let mut map = self.tunnels.write().unwrap_or_else(|e| e.into_inner());
            *map = new_map;
        }
        self.config_seen.store(true, Ordering::Release);
        if changed {
            self.work_notify.notify_one();
        }
    }

    /// Apply a server-pushed `CONFIG`: tunnel table, pool sizes and forced
    /// bound-direct mode. Everything is hot; the merged result is written back
    /// to the local config file so a restart comes up with the same config.
    fn apply_config(&self, payload: ConfigPayload) {
        if let Some(t) = payload.pool_target {
            self.pool_target.store(t.max(1), Ordering::Relaxed);
        }
        if let Some(m) = payload.pool_max {
            self.pool_max.store(m.max(1), Ordering::Relaxed);
        }
        {
            let mut d = self
                .direct_override
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *d = payload.direct;
        }
        self.set_tunnels(payload.tunnels);
        self.persist_config();
        if let Some(d) = payload.update {
            self.apply_update_directive(d);
        }
    }

    /// Handle the release the console ordered for this client.
    ///
    /// The version gate runs here, not in the worker: an order that is not
    /// newer than the running binary is answered with an `updated` report and
    /// never restarts, so a re-sent `CONFIG` stays idempotent.
    fn apply_update_directive(&self, d: ClientUpdateDirective) {
        let Some(h) = &self.update else {
            tracing::warn!(version = %d.version, "update directive received but no updater in this run");
            return;
        };
        if !is_newer(&d.version, CLIENT_VERSION) {
            tracing::info!(
                version = %d.version,
                current = CLIENT_VERSION,
                "update directive ignored: already at this version"
            );
            if let Ok(mut st) = h.status.write() {
                // Report the release that actually runs: the order is already
                // satisfied by this binary (same or older).
                st.latest_version = Some(CLIENT_VERSION.to_string());
                st.last_error = None;
                st.set_state(UpdateState::Updated);
            }
            h.kick.notify_one();
            return;
        }
        tracing::info!(version = %d.version, "server ordered an update; applying now");
        if let Err(e) = h.directives.send(d) {
            tracing::warn!(error = %e, "cannot hand the update directive to the updater");
        }
    }

    /// Write the server-managed fields (tunnels, pool, direct) back into the
    /// local TOML file, keeping the bootstrap fields (server / client_id /
    /// token / tls / ca_file) untouched. No-op when the file already matches.
    fn persist_config(&self) {
        let Some(path) = &self.config_path else {
            return;
        };
        let mut tunnels: Vec<ClientTunnelCfg> = self
            .tunnels
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        tunnels.sort_by(|a, b| a.name.cmp(&b.name));
        let direct = *self
            .direct_override
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let cfg = ClientFileConfig {
            server: self.cfg.server.clone(),
            client_id: self.cfg.client_id.clone(),
            token: self.cfg.token.clone(),
            auth: self.cfg.auth.clone(),
            tls: self.cfg.tls,
            ca_file: self.cfg.ca_file.clone(),
            pool: Some(self.pool_target.load(Ordering::Relaxed)),
            pool_max: Some(self.pool_max.load(Ordering::Relaxed)),
            direct,
            update_keep_backups: self.cfg.update_keep_backups,
            tunnels,
        };
        let text = render_client_toml(&cfg);
        if std::fs::read_to_string(path).ok().as_deref() == Some(text.as_str()) {
            return;
        }
        if let Err(e) = write_atomic(path, &text) {
            tracing::warn!(error = %e, path = %path.display(), "persist client config failed");
        } else {
            tracing::info!(path = %path.display(), "client config written from server push");
        }
    }

    fn cancel_generation(&self) {
        let mut g = self.generation.write().unwrap_or_else(|e| e.into_inner());
        g.cancel();
        *g = CancellationToken::new();
    }

    fn generation_token(&self) -> CancellationToken {
        self.generation
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn update_from_hello_ok(&self, ok: &HelloOkPayload) {
        if ok.pool_target > 0 {
            self.pool_target.store(ok.pool_target, Ordering::Relaxed);
        }
        if ok.heartbeat_sec > 0 {
            self.heartbeat_sec
                .store(ok.heartbeat_sec, Ordering::Relaxed);
        }
    }

    fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
        self.ready_notify.notify_waiters();
    }

    async fn wait_ready(&self) {
        loop {
            if self.ready.load(Ordering::Acquire) || self.shutdown.is_cancelled() {
                return;
            }
            tokio::select! {
                _ = self.shutdown.cancelled() => return,
                _ = self.ready_notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
    }

    fn stats_payload(&self) -> StatsPayload {
        let map = self.stats.read().unwrap_or_else(|e| e.into_inner());
        let mut tunnels = std::collections::BTreeMap::new();
        for (name, st) in map.iter() {
            tunnels.insert(
                name.clone(),
                StatsTunnel {
                    rx_bytes: st.rx_bytes.load(Ordering::Relaxed),
                    tx_bytes: st.tx_bytes.load(Ordering::Relaxed),
                    dial_errors: st.dial_errors.load(Ordering::Relaxed),
                },
            );
        }
        StatsPayload {
            tunnels,
            update: self.update_report(),
        }
    }

    /// What to report over `STATS` about the last server-pushed update.
    ///
    /// Only terminal or in-flight outcomes are reported (`updating`,
    /// `updated`, `failed`); `idle` carries no information the console acts
    /// on, so the field stays absent and the JSON shape is the same as before
    /// for clients that were never updated.
    fn update_report(&self) -> Option<ClientUpdateReport> {
        let h = self.update.as_ref()?;
        let st = h.status.read().unwrap_or_else(|e| e.into_inner()).clone();
        let target = st.latest_version.clone();
        match st.state {
            UpdateState::Updating => {
                let mut r = ClientUpdateReport::new("updating", target);
                if let Some(e) = st.last_error {
                    r = r.with_error(e);
                }
                Some(r)
            }
            UpdateState::Updated => {
                // Only claim success for the binary that is actually running: a
                // status file left by a hand-swapped install must not make the
                // console believe this client is on that release.
                let t = target?;
                if !same_version(&t, CLIENT_VERSION) {
                    return None;
                }
                Some(ClientUpdateReport::new("updated", Some(t)))
            }
            UpdateState::Failed => Some(
                ClientUpdateReport::new("failed", target)
                    .with_error(st.last_error.unwrap_or_default()),
            ),
            UpdateState::RolledBack => Some(
                ClientUpdateReport::new("failed", target).with_error(
                    st.last_error
                        .unwrap_or_else(|| "update rolled back to the previous binary".into()),
                ),
            ),
            UpdateState::Idle => None,
        }
    }

    fn auth_uses_hmac(&self) -> bool {
        self.cfg.auth.eq_ignore_ascii_case("hmac") && !self.auth_downgraded.load(Ordering::Relaxed)
    }

    /// Fall back to v1 token auth once when the server says it does not know
    /// the HMAC HELLO version. Returns true when the caller should reconnect.
    fn downgrade_auth(&self, e: &HelloErrPayload) -> bool {
        if !self.cfg.auth.eq_ignore_ascii_case("hmac") {
            return false;
        }
        let msg = e.message.to_ascii_lowercase();
        let unsupported = e.code == "unsupported_version"
            || msg.contains("unsupported version")
            || msg.contains("unsupported magic or version")
            // Pre-v3.3 servers deserialize `HELLO.token` as a required field,
            // so they reject a v2 HELLO before the version check.
            || (msg.contains("bad hello payload") && msg.contains("token"));
        if !unsupported {
            return false;
        }
        // Every in-flight v2 connection must retry as v1; only the first one
        // logs (the flag may already be set by a parallel work connection).
        if !self.auth_downgraded.swap(true, Ordering::SeqCst) {
            tracing::warn!(
                code = %e.code,
                message = %e.message,
                "server does not support auth v2; falling back to plaintext token (v1)"
            );
        }
        true
    }

    fn hello(&self, role: &str) -> HelloPayload {
        let hmac = self.auth_uses_hmac();
        HelloPayload {
            magic: HelloPayload::MAGIC.to_string(),
            version: if hmac {
                HelloPayload::VERSION_HMAC
            } else {
                HelloPayload::VERSION_TOKEN
            },
            client_id: self.cfg.client_id.clone(),
            token: if hmac {
                String::new()
            } else {
                self.cfg.token.clone()
            },
            auth: if hmac {
                auth::AUTH_HMAC_SHA256.to_string()
            } else {
                String::new()
            },
            role: role.to_string(),
            work_conns: 0,
            client_version: CLIENT_VERSION.to_string(),
            tunnel: if role == "work" {
                self.direct_tunnel()
            } else {
                None
            },
        }
    }
}

/// Open the tunnel socket: plain TCP, or TLS with ALPN `pierce/1` when the
/// config asks for it (the same public port then doubles as tunnel entry).
async fn connect_tunnel(state: &Arc<State>) -> Result<Box<dyn Stream>> {
    let tcp = TcpStream::connect(&state.cfg.server)
        .await
        .map_err(|e| anyhow!("connect {}: {e}", state.cfg.server))?;
    crate::util::tune_tcp(&tcp);
    if !state.cfg.tls {
        return Ok(Box::new(tcp));
    }
    let cfg = tls_client_config(state)?;
    let connector = tokio_rustls::TlsConnector::from(cfg);
    let name = rustls::pki_types::ServerName::try_from(state.cfg.server_host())
        .unwrap_or_else(|_| rustls::pki_types::ServerName::try_from("pierce.local").unwrap());
    // Same send-buffer limit as the server side (rustls exposes it on the
    // connection, so configure it through `connect_with`).
    let connect = connector.connect_with(name, tcp, |conn| {
        conn.set_buffer_limit(Some(crate::server::tls::TLS_BUF_LIMIT))
    });
    let stream = tokio::time::timeout(Duration::from_secs(10), connect)
        .await
        .map_err(|_| anyhow!("tls handshake timeout"))?
        .map_err(|e| anyhow!("tls handshake: {e}"))?;
    Ok(Box::new(stream))
}

#[allow(deprecated)] // ring provider + builder, see server::tls::init_crypto_provider
fn tls_client_config(state: &Arc<State>) -> Result<Arc<rustls::ClientConfig>> {
    crate::server::tls::init_crypto_provider();
    let mut cfg = match &state.cfg.ca_file {
        Some(path) => {
            let pem = std::fs::read(path).map_err(|e| anyhow!("read ca_file {path}: {e}"))?;
            let mut rd = std::io::BufReader::new(&pem[..]);
            let mut roots = rustls::RootCertStore::empty();
            for cert in rustls_pemfile::certs(&mut rd) {
                let cert = cert.map_err(|e| anyhow!("parse ca_file {path}: {e}"))?;
                let _ = roots.add(cert);
            }
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth()
        }
        // No CA configured: the server self-signs on first start, so accept
        // whatever it presents (contract §2 / spec ruling 12).
        None => rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(crate::server::tls::NoVerifier::new()))
            .with_no_client_auth(),
    };
    cfg.alpn_protocols = vec![ALPN_TUNNEL.as_bytes().to_vec()];
    Ok(Arc::new(cfg))
}

impl ClientFileConfig {
    /// Host part of `server` (used as the TLS server name).
    fn server_host(&self) -> String {
        let s = self.server.rsplit(']').next().unwrap_or(&self.server);
        match s.rsplit_once(':') {
            Some((host, _)) => host.trim_matches(|c| c == '[' || c == ']').to_string(),
            None => s.trim_matches(|c| c == '[' || c == ']').to_string(),
        }
    }
}

/// `v1.4.0` and `1.4.0` name the same release.
fn same_version(a: &str, b: &str) -> bool {
    a.trim().trim_start_matches('v') == b.trim().trim_start_matches('v')
}

/// Run the client forever: control connection + work connection pool.
pub async fn run(cfg: ClientFileConfig) -> Result<()> {
    let status: SharedStatus = Arc::new(RwLock::new(ClientStatus::default()));
    run_until(cfg, CancellationToken::new(), status, None, None).await
}

/// Run the client until `cancel` fires. Every state owned by this run (control
/// loop, pool supervisor, work connections) is torn down before returning, so
/// the caller can immediately start a new run with a fresh config.
pub async fn run_until(
    cfg: ClientFileConfig,
    cancel: CancellationToken,
    status: SharedStatus,
    config_path: Option<PathBuf>,
    update: Option<UpdateHandle>,
) -> Result<()> {
    let state = State::with_shutdown(cfg, cancel.clone(), config_path, update);
    tracing::info!(
        server = %state.cfg.server,
        client_id = %state.cfg.client_id,
        tls = state.cfg.tls,
        pool = state.pool_target.load(Ordering::Relaxed),
        "pierce client starting"
    );

    // Cancelling the run also invalidates the current work-connection
    // generation, which is what idle/bound work loops select on.
    {
        let st = state.clone();
        tokio::spawn(async move {
            st.shutdown.cancelled().await;
            st.cancel_generation();
            st.work_notify.notify_one();
        });
    }
    let pool = {
        let st = state.clone();
        tokio::spawn(async move { pool_supervisor(st).await })
    };

    let mut backoff = 1u64;
    loop {
        let outcome = tokio::select! {
            _ = cancel.cancelled() => break,
            r = control_once(state.clone(), status.clone()) => r,
        };
        match outcome {
            Ok(()) => {
                backoff = 1;
                tracing::debug!("control connection closed, reconnecting");
            }
            Err(e) => {
                tracing::warn!(error = %e, "control connection failed");
                if let Ok(mut st) = status.write() {
                    st.online = false;
                    st.last_error = Some(e.to_string());
                }
            }
        }
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_secs(backoff)) => {}
        }
        backoff = next_control_backoff(backoff);
    }
    pool.abort();
    Ok(())
}

/// Open a tunnel connection and complete the handshake (v2 HMAC, with a
/// one-time automatic v1 fallback for old servers).
///
/// The challenge/response adds one RTT only when the connection is *created*;
/// work connections are pre-dialed, so request paths never pay for it.
async fn open_authed(
    state: &Arc<State>,
    role: &str,
) -> Result<(TunnelReader, TunnelWriter, HelloOkPayload)> {
    loop {
        let io = connect_tunnel(state).await?;
        let (rd, mut wr) = tokio::io::split(io);
        let mut reader = FrameReader::new(rd);

        let hello = state.hello(role);
        let hmac = hello.version == HelloPayload::VERSION_HMAC;
        write_frame(&mut wr, &Frame::json(FrameType::Hello, 0, &hello)?).await?;

        let mut frame = tokio::time::timeout(HELLO_TIMEOUT, reader.read_frame())
            .await
            .map_err(|_| anyhow!("handshake timeout"))??;
        if frame.typ == FrameType::Challenge {
            if !hmac {
                bail!("unexpected CHALLENGE for token authentication");
            }
            let challenge: ChallengePayload = frame.json_payload()?;
            let message = auth::hmac_message(&state.cfg.client_id, role, &challenge.nonce);
            let mac = auth::hmac_sha256_hex(&state.cfg.token, &message);
            let reply = Frame::json(FrameType::Auth, 0, &AuthPayload { mac })?;
            write_frame(&mut wr, &reply).await?;
            frame = tokio::time::timeout(AUTH_TIMEOUT, reader.read_frame())
                .await
                .map_err(|_| anyhow!("authentication response timeout"))??;
        }

        match frame.typ {
            FrameType::HelloOk => {
                let ok: HelloOkPayload = frame.json_payload()?;
                state.update_from_hello_ok(&ok);
                return Ok((reader, wr, ok));
            }
            FrameType::HelloErr => {
                let e: HelloErrPayload = frame.json_payload().unwrap_or_else(|_| HelloErrPayload {
                    code: "unknown".into(),
                    message: String::new(),
                });
                if hmac && state.downgrade_auth(&e) {
                    continue;
                }
                bail!("{role} HELLO rejected: {} ({})", e.code, e.message);
            }
            other => bail!("unexpected handshake frame {other:?}"),
        }
    }
}

/// Next control reconnect delay: 1 → 2 → 4 → 5 s (capped at 5 s).
fn next_control_backoff(current_sec: u64) -> u64 {
    (current_sec.saturating_mul(2)).min(crate::tuning::CONTROL_RECONNECT_MAX_SEC)
}

/// Next work dial backoff: 0 → 500 ms → 1 → 2 → 4 → 5 s (capped at 5 s).
fn next_work_backoff(current_ms: u64) -> u64 {
    if current_ms == 0 {
        500
    } else {
        current_ms
            .saturating_mul(2)
            .min(crate::tuning::WORK_RECONNECT_MAX_MS)
    }
}

async fn control_once(state: Arc<State>, status: SharedStatus) -> Result<()> {
    let (mut reader, mut wr, ok) = open_authed(&state, "control").await?;
    tracing::info!(
        session = %ok.session,
        pool_target = ok.pool_target,
        heartbeat_sec = ok.heartbeat_sec,
        "control connection established"
    );
    state.mark_ready();
    state.work_notify.notify_one();
    if let Ok(mut st) = status.write() {
        st.online = true;
        st.last_error = None;
    }

    let heartbeat = Duration::from_secs(state.heartbeat_sec.load(Ordering::Relaxed).max(1));
    let dead_after_ms = crate::tuning::heartbeat_dead_after_ms(heartbeat.as_secs());
    let mut hb_ticker = tokio::time::interval(heartbeat);
    hb_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut stats_ticker = tokio::time::interval(Duration::from_secs(5));
    stats_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_rx = now_ms();
    // Woken by the updater after every state change so `STATS` carries
    // `updating` / `failed` / `updated` right away instead of on the 5 s tick.
    let kick = state.update.as_ref().map(|u| u.kick.clone());

    loop {
        tokio::select! {
            _ = state.shutdown.cancelled() => return Ok(()),
            _ = async {
                match &kick {
                    Some(k) => k.notified().await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                let payload = state.stats_payload();
                let f = Frame::json(FrameType::Stats, 0, &payload)?;
                write_frame(&mut wr, &f).await?;
            }
            _ = hb_ticker.tick() => {
                if now_ms().saturating_sub(last_rx) > dead_after_ms {
                    bail!("heartbeat timeout");
                }
                write_frame(&mut wr, &Frame::ping(&rand_u64().to_be_bytes())).await?;
            }
            _ = stats_ticker.tick() => {
                let payload = state.stats_payload();
                let f = Frame::json(FrameType::Stats, 0, &payload)?;
                write_frame(&mut wr, &f).await?;
            }
            r = reader.read_frame() => match r {
                Ok(frame) => {
                    last_rx = now_ms();
                    match frame.typ {
                        FrameType::Config => {
                            let p: ConfigPayload = frame.json_payload()?;
                            tracing::info!(
                                tunnels = p.tunnels.len(),
                                pool_target = ?p.pool_target,
                                pool_max = ?p.pool_max,
                                direct = ?p.direct,
                                "received CONFIG (server-managed)"
                            );
                            state.apply_config(p);
                        }
                        FrameType::NeedWork => {
                            let p: NeedWorkPayload = frame.json_payload()?;
                            tracing::debug!(count = p.count, "NEED_WORK");
                            // Both bound-direct and multi-tunnel clients honor
                            // the server's demand count; the supervisor takes
                            // max(local target shortfall, asked) and caps by
                            // pool_max - attached.
                            state.need_work.fetch_add(p.count, Ordering::Relaxed);
                            state.work_notify.notify_one();
                        }
                        FrameType::Ping => {
                            write_frame(&mut wr, &Frame::pong(&frame.payload)).await?;
                        }
                        FrameType::Pong => {}
                        FrameType::GoAway => {
                            tracing::info!("server sent GOAWAY");
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

async fn pool_supervisor(state: Arc<State>) {
    state.wait_ready().await;
    // Wait for the first CONFIG frame (sent right after HELLO_OK): the tunnel
    // table decides whether this client is in bound direct mode, and spawning
    // work connections with the wrong binding would waste a whole generation.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1000);
    while !state.config_seen.load(Ordering::Acquire) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    pool_worker_supervisor(state).await;
}

#[derive(Clone)]
struct WorkerSlot {
    idle: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    attached: Arc<AtomicBool>,
    ever_idle: Arc<AtomicBool>,
}

impl WorkerSlot {
    fn new() -> WorkerSlot {
        WorkerSlot {
            idle: Arc::new(AtomicBool::new(false)),
            done: Arc::new(AtomicBool::new(false)),
            attached: Arc::new(AtomicBool::new(false)),
            ever_idle: Arc::new(AtomicBool::new(false)),
        }
    }
}

async fn pool_worker_supervisor(state: Arc<State>) {
    let mut slots: Vec<WorkerSlot> = Vec::new();
    let mut backoff_ms: u64 = 0;
    let mut retry_at: u64 = 0;
    let mut generation = state.generation_id.load(Ordering::Relaxed);
    loop {
        let cur_generation = state.generation_id.load(Ordering::Relaxed);
        if cur_generation != generation {
            // Tunnel table changed: old workers are being cancelled, start over.
            generation = cur_generation;
            slots.clear();
            state.attached.store(0, Ordering::Relaxed);
            backoff_ms = 0;
            retry_at = 0;
        }
        let mut failed = 0u32;
        slots.retain(|s| {
            let finished = s.done.load(Ordering::Acquire) || s.attached.load(Ordering::Acquire);
            if finished && !s.ever_idle.load(Ordering::Acquire) {
                failed += 1;
            }
            !finished
        });
        if failed > 0 {
            backoff_ms = if backoff_ms == 0 {
                500
            } else {
                next_work_backoff(backoff_ms)
            };
            retry_at = now_ms() + backoff_ms;
        }

        // §10 ruling 7: idle + attached <= pool_max.
        let max = state.pool_max.load(Ordering::Relaxed).max(1);
        let attached = state.attached.load(Ordering::Relaxed);
        let target = state
            .pool_target
            .load(Ordering::Relaxed)
            .min(max.saturating_sub(attached));
        // Bound-direct connections have no frame signal for `Take`, so the
        // client cannot tell a still-ready socket from one the server already
        // borrowed. `NEED_WORK{count}` is the server's explicit answer: add
        // that many on top of the local target, capped by `pool_max`.
        let asked = state.need_work.swap(0, Ordering::Relaxed) as usize;
        let shortfall = (target as usize).saturating_sub(slots.len());
        // Server NEED_WORK is the extra demand beyond the local target for
        // multi-tunnel clients (and the full demand for bound-direct, whose
        // local shortfall is normally zero). Add it to the local shortfall,
        // then cap by pool_max - attached - existing slots.
        let want = shortfall.saturating_add(asked);
        let urgent = asked > 0;
        if want > 0 && (urgent || now_ms() >= retry_at) {
            let room = (max as usize)
                .saturating_sub(attached as usize)
                .saturating_sub(slots.len());
            for _ in 0..want.min(room) {
                let slot = WorkerSlot::new();
                slots.push(slot.clone());
                let st = state.clone();
                tokio::spawn(async move { work_conn_loop(st, slot).await });
            }
        }
        let idle = slots
            .iter()
            .filter(|s| s.idle.load(Ordering::Acquire))
            .count() as u32;
        if idle >= target && attached == 0 {
            backoff_ms = 0;
        }

        tokio::select! {
            _ = state.shutdown.cancelled() => return,
            _ = state.work_notify.notified() => {}
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
    }
}

async fn work_conn_loop(state: Arc<State>, slot: WorkerSlot) {
    if let Err(e) = work_conn_once(state.clone(), slot.clone()).await {
        tracing::debug!(error = %e, "work connection failed");
    }
    slot.idle.store(false, Ordering::Release);
    slot.done.store(true, Ordering::Release);
    if slot.attached.load(Ordering::Acquire) {
        state.attached.fetch_sub(1, Ordering::Relaxed);
    }
    // The slot is free again: refill without waiting for the fallback tick.
    state.work_notify.notify_one();
}

async fn work_conn_once(state: Arc<State>, slot: WorkerSlot) -> Result<()> {
    let (mut reader, wr, _ok) = open_authed(&state, "work").await?;
    let bound = state.direct_tunnel();
    let gen_token = state.generation_token();

    if let Some(tunnel) = bound {
        return direct_relay(state, slot, tunnel, reader, wr, gen_token).await;
    }

    slot.ever_idle.store(true, Ordering::Release);
    slot.idle.store(true, Ordering::Release);

    // Idle in the pool: wait for ATTACH (or GOAWAY). No application-level
    // keepalive here: the socket's TCP keepalive keeps the path alive.
    loop {
        let frame = tokio::select! {
            _ = gen_token.cancelled() => return Ok(()),
            r = reader.read_frame() => match r {
                Ok(f) => f,
                Err(_) => return Ok(()),
            },
        };
        match frame.typ {
            FrameType::GoAway => return Ok(()),
            FrameType::Attach => {
                let p: AttachPayload = match frame.json_payload() {
                    Ok(p) => p,
                    Err(_) => return Ok(()),
                };
                slot.idle.store(false, Ordering::Release);
                state.attached.fetch_add(1, Ordering::Relaxed);
                slot.attached.store(true, Ordering::Release);
                // One connection left the idle pool: let the supervisor refill
                // right away instead of waiting for its fallback tick.
                state.work_notify.notify_one();
                // UDP port tunnels are connectionless: keep the frame stream
                // and relay datagrams instead of dialing a TCP/unix stream.
                if p.proto == "udp" {
                    return udp_relay(state, p.tunnel, reader, wr, gen_token).await;
                }
                // Optimistic attach (§1.2.B): dial now; bytes that arrived
                // meanwhile stay in the socket buffer / our leftover prefix.
                let Some(local) = state.attach_local(&p.tunnel, &p.upstream) else {
                    tracing::debug!(tunnel = %p.tunnel, "ATTACH for unknown tunnel, closing");
                    return Ok(());
                };
                let stats = state.tunnel_stats(&p.tunnel);
                let conn = match dial_local(&local).await {
                    Some(c) => c,
                    None => {
                        stats.dial_errors.fetch_add(1, Ordering::Relaxed);
                        tracing::debug!(tunnel = %p.tunnel, local = %local, "dial local failed");
                        return Ok(());
                    }
                };
                tracing::debug!(tunnel = %p.tunnel, local = %local, mode = %p.mode, "attached");
                let (rd, leftover) = reader.into_parts();
                let tunnel_io = PrefixedStream::new(leftover, rd.unsplit(wr));
                let local_io = PrefixedStream::boxed(conn);
                let _ = relay(local_io, tunnel_io, gen_token, stats).await;
                return Ok(());
            }
            _ => {}
        }
    }
}

/// Whether `local` names a unix socket rather than a `host:port` target.
///
/// Explicit `unix:` always wins; a bare path that is absolute, starts with
/// `./`, or ends in `.sock` is treated as a socket too.
fn is_unix_local(local: &str) -> bool {
    let t = local.trim();
    if t.starts_with("unix:") {
        return true;
    }
    !t.is_empty() && (t.starts_with('/') || t.starts_with("./") || t.ends_with(".sock"))
}

/// Path part of a `local` (strips the optional `unix:` prefix).
fn unix_target(local: &str) -> &str {
    local.trim().strip_prefix("unix:").unwrap_or(local.trim())
}

/// Dial the tunnel's local target: a TCP stream, or a unix stream when
/// `local` is a socket path. Both are streaming, so the same relay applies.
async fn dial_local(local: &str) -> Option<Box<dyn Stream>> {
    if is_unix_local(local) {
        let path = unix_target(local);
        #[cfg(unix)]
        {
            let conn = tokio::time::timeout(DIAL_TIMEOUT, UnixStream::connect(path))
                .await
                .ok()?
                .ok()?;
            tracing::debug!(local = %local, path = %path, "dialed unix socket");
            return Some(Box::new(conn));
        }
        #[cfg(not(unix))]
        {
            tracing::warn!(local = %local, "unix socket targets are not supported here");
            return None;
        }
    }
    let conn = tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(local))
        .await
        .ok()?
        .ok()?;
    crate::util::tune_tcp(&conn);
    Some(Box::new(conn))
}

/// `proto=udp`: relay datagrams between the tunnel and one local UDP target.
///
/// The server sends `UDP_DATAGRAM{src,data}` frames; each is sent to `local`
/// and the first reply within [`UDP_REPLY_TIMEOUT`] goes back as
/// `UDP_DATAGRAM{dst:src,data}` so the server can answer the original peer.
async fn udp_relay(
    state: Arc<State>,
    tunnel: String,
    mut reader: FrameReader<tokio::io::ReadHalf<Box<dyn Stream>>>,
    mut wr: tokio::io::WriteHalf<Box<dyn Stream>>,
    gen_token: tokio_util::sync::CancellationToken,
) -> Result<()> {
    let Some(local) = state.tunnel_local(&tunnel) else {
        tracing::debug!(tunnel = %tunnel, "UDP ATTACH for unknown tunnel, closing");
        return Ok(());
    };
    let local = state.resolve_local(&local);
    let stats = state.tunnel_stats(&tunnel);
    if is_unix_local(&local) {
        stats.dial_errors.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(tunnel = %tunnel, local = %local, "UDP target must be host:port");
        return Ok(());
    }
    let sock = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    if let Err(e) = sock.connect(&local).await {
        stats.dial_errors.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(tunnel = %tunnel, local = %local, error = %e, "UDP connect local failed");
        return Ok(());
    }
    tracing::debug!(tunnel = %tunnel, local = %local, "UDP session attached");
    let mut buf = vec![0u8; 65_535];
    loop {
        let frame = tokio::select! {
            _ = gen_token.cancelled() => return Ok(()),
            r = reader.read_frame() => match r {
                Ok(f) => f,
                Err(_) => return Ok(()),
            },
        };
        match frame.typ {
            FrameType::UdpDatagram => {
                let Ok(p) = frame.json_payload::<UdpInPayload>() else {
                    continue;
                };
                let Some(data) = base64_decode(&p.data) else {
                    continue;
                };
                if let Err(e) = sock.send(&data).await {
                    tracing::debug!(tunnel = %tunnel, error = %e, "UDP send to local failed");
                    continue;
                }
                stats
                    .rx_bytes
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
                match tokio::time::timeout(UDP_REPLY_TIMEOUT, sock.recv(&mut buf)).await {
                    Ok(Ok(n)) => {
                        stats.tx_bytes.fetch_add(n as u64, Ordering::Relaxed);
                        let f = Frame::udp_out(&p.src, &buf[..n])?;
                        write_frame(&mut wr, &f).await?;
                    }
                    _ => {
                        tracing::debug!(tunnel = %tunnel, src = %p.src,
                            "no UDP reply from local within timeout");
                    }
                }
            }
            FrameType::Ping => write_frame(&mut wr, &Frame::pong(&frame.payload)).await?,
            FrameType::Pong => {}
            FrameType::GoAway => return Ok(()),
            other => tracing::debug!(tunnel = %tunnel, typ = other.name(),
                "ignoring frame on UDP session"),
        }
    }
}

/// Bound direct mode: the local target is dialed before the server ever asks
/// for the connection, so the ready pool holds already-connected sockets.
async fn direct_relay(
    state: Arc<State>,
    slot: WorkerSlot,
    tunnel: String,
    reader: FrameReader<tokio::io::ReadHalf<Box<dyn Stream>>>,
    wr: tokio::io::WriteHalf<Box<dyn Stream>>,
    gen_token: tokio_util::sync::CancellationToken,
) -> Result<()> {
    let local = state
        .tunnel_local(&tunnel)
        .ok_or_else(|| anyhow!("unknown tunnel {tunnel}"))?;
    let local = state.resolve_local(&local);
    let stats = state.tunnel_stats(&tunnel);
    let Some(conn) = dial_local(&local).await else {
        stats.dial_errors.fetch_add(1, Ordering::Relaxed);
        bail!("dial {local} failed");
    };
    // Bound direct: `HELLO_OK` is the last frame. From here on both directions
    // are raw bytes and the relay owns both sockets. A local banner is just
    // payload; a local close ends the relay and the server sees EOF.
    slot.ever_idle.store(true, Ordering::Release);
    slot.idle.store(true, Ordering::Release);
    let (rd, leftover) = reader.into_parts();
    let tunnel_io = PrefixedStream::new(leftover, rd.unsplit(wr));
    let local_io = PrefixedStream::boxed(conn);
    let _ = relay(local_io, tunnel_io, gen_token, stats).await;
    Ok(())
}

/// Kept so tests can assert the counter without touching the data path.
#[allow(dead_code)]
struct LocalCounting<S> {
    inner: S,
    stats: Arc<ClientTunnelStats>,
}

impl<S: AsyncRead + Unpin> AsyncRead for LocalCounting<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &r {
            let n = buf.filled().len() - before;
            if n > 0 {
                self.stats.rx_bytes.fetch_add(n as u64, Ordering::Relaxed);
            }
        }
        r
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for LocalCounting<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &r {
            if *n > 0 {
                self.stats.tx_bytes.fetch_add(*n as u64, Ordering::Relaxed);
            }
        }
        r
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        if let Poll::Ready(Ok(n)) = &r {
            if *n > 0 {
                self.stats.tx_bytes.fetch_add(*n as u64, Ordering::Relaxed);
            }
        }
        r
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_contract_client_toml() {
        let toml_str = r#"
server    = "127.0.0.1:7000"
client_id = "home"
token     = "abc"
pool      = 32
pool_max  = 128

[[tunnels]]
name  = "web1"
mode  = "https"
local = "127.0.0.1:8080"
"#;
        let cfg = parse_client_config(toml_str).unwrap();
        assert_eq!(cfg.server, "127.0.0.1:7000");
        assert_eq!(cfg.client_id, "home");
        assert_eq!(cfg.pool, Some(32));
        assert_eq!(cfg.pool_max, Some(128));
        assert!(!cfg.tls);
        assert_eq!(cfg.tunnels.len(), 1);
        assert_eq!(cfg.tunnels[0].mode, "https");
        assert_eq!(cfg.tunnels[0].local, "127.0.0.1:8080");
    }

    #[test]
    fn parses_tls_and_ca_options() {
        let cfg = parse_client_config(
            "server = \"gw.example.com:18443\"\nclient_id = \"home\"\ntls = true\nca_file = \"/etc/ca.pem\"\n",
        )
        .unwrap();
        assert!(cfg.tls);
        assert_eq!(cfg.ca_file.as_deref(), Some("/etc/ca.pem"));
        assert_eq!(cfg.server_host(), "gw.example.com");
        let cfg2 =
            parse_client_config("server = \"127.0.0.1:7000\"\nclient_id = \"home\"\n").unwrap();
        assert_eq!(cfg2.server_host(), "127.0.0.1");
    }

    #[test]
    fn pool_defaults_match_the_contract() {
        let cfg =
            parse_client_config("server = \"127.0.0.1:7000\"\nclient_id = \"home\"\n").unwrap();
        let st = State::new(cfg);
        assert_eq!(st.pool_target.load(Ordering::Relaxed), 32);
        assert_eq!(st.pool_max.load(Ordering::Relaxed), 128);
    }

    #[test]
    fn missing_server_is_an_error() {
        assert!(parse_client_config("client_id = \"home\"").is_err());
    }

    #[test]
    fn legacy_client_toml_tunnels_with_mode_still_parse() {
        // The only real reason the data plane still understands v2 `mode`:
        // hand-written / old `client.toml` files must keep loading.
        let cfg = parse_client_config(
            "server = \"127.0.0.1:5000\"\nclient_id = \"home\"\n\n[[tunnels]]\nname = \"web1\"\nmode = \"https\"\nlocal = \"127.0.0.1:80\"\n",
        )
        .unwrap();
        assert_eq!(cfg.tunnels.len(), 1);
        assert_eq!(cfg.tunnels[0].name, "web1");
        assert_eq!(cfg.tunnels[0].mode, "https");
        assert_eq!(cfg.tunnels[0].local, "127.0.0.1:80");
    }

    #[test]
    fn tunnel_table_follows_config_frames() {
        let cfg =
            parse_client_config("server = \"127.0.0.1:7000\"\nclient_id = \"home\"\n").unwrap();
        let st = State::new(cfg);
        assert!(st.tunnel_local("web1").is_none());
        st.set_tunnels(vec![ConfigTunnel {
            name: "web1".into(),
            mode: "https".into(),
            local: "127.0.0.1:8080".into(),
            proto: String::new(),
        }]);
        assert_eq!(st.tunnel_local("web1").as_deref(), Some("127.0.0.1:8080"));
        st.set_tunnels(vec![]);
        assert!(st.tunnel_local("web1").is_none());
    }

    #[test]
    fn single_tunnel_enables_bound_direct_mode() {
        let cfg = parse_client_config(
            "server = \"127.0.0.1:7000\"\nclient_id = \"home\"\n\n[[tunnels]]\nname = \"web1\"\nmode = \"https\"\nlocal = \"127.0.0.1:8080\"\n",
        )
        .unwrap();
        let st = State::new(cfg);
        assert_eq!(st.direct_tunnel().as_deref(), Some("web1"));
        st.set_tunnels(vec![
            ConfigTunnel {
                name: "web1".into(),
                mode: "https".into(),
                local: "127.0.0.1:8080".into(),
                proto: String::new(),
            },
            ConfigTunnel {
                name: "web2".into(),
                mode: "https".into(),
                local: "127.0.0.1:8081".into(),
                proto: String::new(),
            },
        ]);
        assert!(st.direct_tunnel().is_none());
        // An explicit server override of false disables bound-direct even for
        // a single tunnel (generic work connections carry ATTACH targets).
        *st.direct_override.write().unwrap() = Some(false);
        assert!(st.direct_tunnel().is_none());
    }

    #[test]
    fn detects_unix_local_targets() {
        assert!(is_unix_local("unix:/run/app.sock"));
        assert!(is_unix_local("unix:relative/app.sock"));
        assert!(is_unix_local("/run/app.sock"));
        assert!(is_unix_local("./app.sock"));
        assert!(is_unix_local("app.sock"));
        assert!(!is_unix_local("127.0.0.1:8080"));
        assert!(!is_unix_local("localhost:80"));
        assert!(!is_unix_local("example.com:443"));
        assert_eq!(unix_target("unix:/run/app.sock"), "/run/app.sock");
        assert_eq!(unix_target("/run/app.sock"), "/run/app.sock");
    }

    #[test]
    fn attach_uses_the_optional_upstream_else_the_configured_local() {
        let cfg = parse_client_config(
            "server = \"127.0.0.1:5000\"\nclient_id = \"home\"\n\n[[tunnels]]\nname = \"nas\"\nmode = \"site\"\nlocal = \"127.0.0.1:80\"\n",
        )
        .unwrap();
        let st = State::new(cfg);
        // No upstream: dial the line's configured local (v2 behaviour).
        assert_eq!(st.attach_local("nas", "").as_deref(), Some("127.0.0.1:80"));
        // L7 path split: dial the ATTACH upstream instead.
        assert_eq!(
            st.attach_local("nas", "127.0.0.1:8080").as_deref(),
            Some("127.0.0.1:8080")
        );
        // Unknown tunnel without an upstream cannot be dialed.
        assert!(st.attach_local("missing", "").is_none());
    }

    #[test]
    fn relative_unix_local_anchors_to_the_config_dir() {
        let dir = temp_dir("localbase");
        std::fs::create_dir_all(&dir).unwrap();
        let cfg =
            parse_client_config("server = \"127.0.0.1:5000\"\nclient_id = \"home\"\n").unwrap();
        let st = State::with_shutdown(
            cfg,
            CancellationToken::new(),
            Some(dir.join("client.toml")),
            None,
        );
        assert_eq!(
            st.resolve_local("app.sock"),
            format!("unix:{}", dir.join("app.sock").display())
        );
        assert_eq!(
            st.resolve_local("unix:sub/app.sock"),
            format!("unix:{}", dir.join("sub/app.sock").display())
        );
        assert_eq!(st.resolve_local("/abs/app.sock"), "/abs/app.sock");
        assert_eq!(st.resolve_local("unix:/abs/app.sock"), "unix:/abs/app.sock");
        assert_eq!(st.resolve_local("127.0.0.1:8080"), "127.0.0.1:8080");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dial_local_connects_a_unix_socket() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = temp_dir("unixdial");
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("echo.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 16];
            let n = conn.read(&mut buf).await.unwrap();
            conn.write_all(&buf[..n]).await.unwrap();
        });
        let mut io = dial_local(&format!("unix:{}", sock.display()))
            .await
            .expect("unix dial must succeed");
        io.write_all(b"ping").await.unwrap();
        let mut got = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(2), io.read_exact(&mut got))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&got, b"ping");
        let _ = server.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "pierce-ensure-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn ensure_config_file_writes_a_parseable_default() {
        let dir = temp_dir("new");
        let path = dir.join("client.toml");
        assert!(
            ensure_config_file(&path).expect("write default"),
            "a missing file must be created"
        );
        assert!(path.exists());

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("更新由服务端控制台下发"),
            "template explains server-driven updates: {text}"
        );
        assert!(
            !text.contains("update_url") && !text.contains("update_interval_sec"),
            "self-check keys must be gone: {text}"
        );

        // Exactly the call the binary makes: the generated file must load.
        let cfg = load_client_config(&path.to_string_lossy()).expect("default file parses");
        assert_eq!(cfg.server, "");
        assert_eq!(cfg.client_id, "");
        assert_eq!(cfg.token, "");
        assert!(!cfg.tls);
        assert_eq!(cfg.pool, Some(32));
        assert_eq!(cfg.pool_max, Some(128));
        assert_eq!(cfg.update_keep_backups, 1);
        assert!(cfg.tunnels.is_empty());

        // The bootstrap check still rejects it, so the client never dials "".
        assert!(parse_client_config(&text).is_err());

        // Idempotent: a second call neither recreates nor rewrites.
        assert!(!ensure_config_file(&path).expect("second call"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_config_file_never_overwrites_an_existing_file() {
        let dir = temp_dir("keep");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("client.toml");
        let custom = "server = \"10.0.0.1:7000\"
client_id = \"home\"
token = \"secret\"
";
        std::fs::write(&path, custom).unwrap();

        assert!(!ensure_config_file(&path).expect("existing file is left alone"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), custom);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_config_file_creates_missing_parent_directories() {
        let dir = temp_dir("nested");
        let path = dir.join("a").join("b").join("client.toml");
        assert!(ensure_config_file(&path).expect("nested create"));
        assert!(path.exists());
        assert!(load_client_config(&path.to_string_lossy()).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_v2_downgrades_once_for_old_servers_only() {
        let cfg =
            parse_client_file("server = \"127.0.0.1:5000\"\nclient_id = \"home\"\ntoken = \"t\"\n")
                .unwrap();
        let state = State::new(cfg);
        let tunnel_err = HelloErrPayload {
            code: "bad_request".into(),
            message: "tunnel not found".into(),
        };
        assert!(!state.downgrade_auth(&tunnel_err));
        let old_server = HelloErrPayload {
            code: "bad_request".into(),
            message: "bad HELLO payload: missing field `token`".into(),
        };
        assert!(state.downgrade_auth(&old_server));
        // A parallel in-flight v2 connection still gets told to retry; the
        // flag (and warning) is only recorded once.
        assert!(state.downgrade_auth(&old_server));
        assert!(!state.auth_uses_hmac(), "subsequent hellos use v1");
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_is_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("atomicmode");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("update_state.json");
        write_atomic(&path, "{\"token\":\"secret\"}").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "config / data files carry secrets");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn legacy_self_update_keys_are_ignored() {
        // Old client.toml files may still carry the removed self-check keys.
        let cfg = parse_client_config(
            "server = \"127.0.0.1:5000\"\nclient_id = \"home\"\n\
             update_url = \"https://example.test/manifest.json\"\n\
             update_interval_sec = 60\nupdate_timeout_sec = 30\n\
             update_keep_backups = 3\n",
        )
        .expect("legacy keys must be ignored");
        assert_eq!(cfg.server, "127.0.0.1:5000");
        assert_eq!(cfg.update_keep_backups, 3);
    }

    #[test]
    fn ensure_config_file_is_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("mode");
        let path = dir.join("client.toml");
        assert!(ensure_config_file(&path).unwrap());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the config carries the token");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn update_handle() -> (
        UpdateHandle,
        tokio::sync::mpsc::UnboundedReceiver<ClientUpdateDirective>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let h = UpdateHandle {
            status: Arc::new(RwLock::new(crate::client_update::UpdateStatus::default())),
            directives: tx,
            kick: Arc::new(tokio::sync::Notify::new()),
        };
        (h, rx)
    }

    fn state_with_update(h: UpdateHandle) -> Arc<State> {
        let cfg =
            parse_client_config("server = \"127.0.0.1:7000\"\nclient_id = \"home\"\n").unwrap();
        State::with_shutdown(cfg, CancellationToken::new(), None, Some(h))
    }

    fn directive(version: &str) -> ClientUpdateDirective {
        ClientUpdateDirective {
            version: version.into(),
            url: format!("https://example.test/{version}.tar.gz"),
            sha256: "ab".repeat(32),
            size: 0,
            timeout_sec: 0,
        }
    }

    #[test]
    fn stats_carry_the_update_state_and_only_when_there_is_one() {
        // No update machinery (bare `client::run`): the field stays absent.
        let plain = State::new(
            parse_client_config("server = \"127.0.0.1:7000\"\nclient_id = \"home\"\n").unwrap(),
        );
        assert!(plain.stats_payload().update.is_none());

        let (h, _rx) = update_handle();
        let st = state_with_update(h.clone());
        assert!(
            st.stats_payload().update.is_none(),
            "idle: nothing worth reporting"
        );

        h.status.write().unwrap().set_state(UpdateState::Updating);
        h.status.write().unwrap().latest_version = Some("v9.0.0".into());
        let r = st.stats_payload().update.expect("updating is reported");
        assert_eq!(r.state, "updating");
        assert_eq!(r.target_version.as_deref(), Some("v9.0.0"));
        assert!(r.error.is_empty());

        {
            let mut s = h.status.write().unwrap();
            s.set_state(UpdateState::Failed);
            s.last_error = Some("sha256 mismatch".into());
        }
        let r = st.stats_payload().update.expect("failure is reported");
        assert_eq!(r.state, "failed");
        assert_eq!(r.error, "sha256 mismatch");

        // A rollback has no state of its own on the wire: it is a failure.
        {
            let mut s = h.status.write().unwrap();
            s.set_state(UpdateState::RolledBack);
            s.last_error = None;
        }
        let r = st.stats_payload().update.expect("rollback is reported");
        assert_eq!(r.state, "failed");
        assert!(r.error.contains("rolled back"), "{}", r.error);

        // A stale `updated` (the binary in place is not that release) is not
        // reported: the console would otherwise believe a wrong version.
        h.status.write().unwrap().set_state(UpdateState::Updated);
        assert!(
            st.stats_payload().update.is_none(),
            "do not claim a version this binary is not running"
        );

        let running = format!("v{CLIENT_VERSION}");
        h.status.write().unwrap().latest_version = Some(running.clone());
        let r = st.stats_payload().update.expect("success is reported");
        assert_eq!(r.state, "updated");
        assert_eq!(r.target_version.as_deref(), Some(running.as_str()));
    }

    #[tokio::test]
    async fn directive_that_is_not_newer_is_acknowledged_without_installing() {
        let (h, mut rx) = update_handle();
        let st = state_with_update(h.clone());

        let same = format!("v{CLIENT_VERSION}");
        st.apply_update_directive(directive(&same));
        assert!(
            rx.try_recv().is_err(),
            "no install is queued for the running version"
        );
        let r = st.stats_payload().update.expect("acknowledged over STATS");
        assert_eq!(r.state, "updated");
        assert_eq!(r.target_version.as_deref(), Some(CLIENT_VERSION));

        // An older order is acknowledged the same way, and still installs nothing.
        st.apply_update_directive(directive("v0.0.1"));
        assert!(rx.try_recv().is_err(), "an older release never installs");
        let r = st.stats_payload().update.expect("still acknowledged");
        assert_eq!(r.state, "updated");
        assert_eq!(
            r.target_version.as_deref(),
            Some(CLIENT_VERSION),
            "the console is told which release is really running"
        );
    }

    #[tokio::test]
    async fn newer_directive_is_handed_to_the_updater() {
        let (h, mut rx) = update_handle();
        let st = state_with_update(h);
        st.apply_update_directive(directive("v99.0.0"));
        let got = rx.try_recv().expect("the updater receives the directive");
        assert_eq!(got.version, "v99.0.0");
        assert_eq!(got.url, "https://example.test/v99.0.0.tar.gz");
        assert_eq!(got.sha256, "ab".repeat(32));
    }
    #[test]
    fn reconnect_backoff_and_heartbeat_deadline_match_the_fast_profile() {
        let mut c = 1u64;
        let mut seq = vec![c];
        for _ in 0..5 {
            c = next_control_backoff(c);
            seq.push(c);
        }
        assert_eq!(seq, vec![1, 2, 4, 5, 5, 5], "control backoff caps at 5 s");

        let mut w = 0u64;
        let mut wseq = vec![w];
        for _ in 0..7 {
            w = next_work_backoff(w);
            wseq.push(w);
        }
        assert_eq!(
            wseq,
            vec![0, 500, 1000, 2000, 4000, 5000, 5000, 5000],
            "work dial backoff caps at 5 s"
        );
        assert_eq!(crate::tuning::heartbeat_dead_after_ms(15), 30_000);
        assert_eq!(crate::tuning::heartbeat_dead_after_ms(5), 20_000);
        assert_eq!(crate::tuning::heartbeat_dead_after_ms(1), 20_000);
    }
}
