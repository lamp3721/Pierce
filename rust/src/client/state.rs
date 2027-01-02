//! Client runtime state, tunnel stats and atomic file writes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::sync::CancellationToken;

use crate::auth;
use crate::client_update::{is_newer, UpdateHandle, UpdateState};
use crate::proto::{
    ClientUpdateDirective, ClientUpdateReport, ConfigPayload, ConfigTunnel, HelloErrPayload,
    HelloOkPayload, HelloPayload, StatsPayload, StatsTunnel,
};
use crate::CLIENT_VERSION;

use super::config::{render_client_toml, ClientFileConfig, ClientTunnelCfg};
use super::pool_supervisor::{is_unix_local, unix_target};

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

pub(super) struct State {
    pub(super) cfg: ClientFileConfig,
    pub(super) tunnels: RwLock<HashMap<String, ClientTunnelCfg>>,
    pub(super) pool_target: AtomicU32,
    pub(super) pool_max: AtomicU32,
    /// Work connections currently attached (borrowed by the server).
    pub(super) attached: AtomicU32,
    pub(super) heartbeat_sec: AtomicU64,
    pub(super) stats: RwLock<HashMap<String, Arc<ClientTunnelStats>>>,
    pub(super) ready: AtomicBool,
    pub(super) config_seen: AtomicBool,
    pub(super) ready_notify: tokio::sync::Notify,
    pub(super) work_notify: tokio::sync::Notify,
    /// Bound-direct decision used by the current generation of work conns.
    pub(super) binding: RwLock<Option<String>>,
    /// Connections the server explicitly asked for via `NEED_WORK{count}`.
    /// The client cannot observe a `Take` (bound-direct has no frames), so it
    /// honors the server's count when a ready connection was borrowed.
    pub(super) need_work: AtomicU32,
    /// Cancelled when the tunnel table changes in a way that invalidates the
    /// existing work connections (bound tunnel appears/disappears).
    pub(super) generation: RwLock<tokio_util::sync::CancellationToken>,
    pub(super) generation_id: AtomicU64,
    /// Cancelled when this client run is stopped (config reload / shutdown).
    pub(super) shutdown: CancellationToken,
    /// Forced bound-direct mode pushed by the server (`None` = auto).
    pub(super) direct_override: RwLock<Option<bool>>,
    /// Where the server-pushed config is persisted (`--config`), if known.
    pub(super) config_path: Option<PathBuf>,
    /// Server-pushed update machinery (absent when the caller has none, e.g.
    /// a bare `client::run`).
    pub(super) update: Option<UpdateHandle>,
    /// Set once when an hmac client sees an old server and falls back to v1.
    pub(super) auth_downgraded: AtomicBool,
}

/// Reject updates that cannot take effect: container deployments must be
/// replaced by rebuilding the image unless the console explicitly forces it.
fn container_rejection(deploy: &str, force: bool) -> Option<&'static str> {
    if deploy == "container" && !force {
        Some("容器部署：请更新镜像并重建容器")
    } else {
        None
    }
}

impl State {
    #[cfg(test)]
    pub(super) fn new(cfg: ClientFileConfig) -> Arc<State> {
        Self::with_shutdown(cfg, CancellationToken::new(), None, None)
    }

    pub(super) fn with_shutdown(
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
            pool_target: AtomicU32::new(cfg.pool.unwrap_or(64).max(1)),
            pool_max: AtomicU32::new(cfg.pool_max.unwrap_or(512).max(1)),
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
    pub(super) fn direct_tunnel_of(
        &self,
        map: &HashMap<String, ClientTunnelCfg>,
    ) -> Option<String> {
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

    pub(super) fn direct_tunnel(&self) -> Option<String> {
        let map = self.tunnels.read().unwrap_or_else(|e| e.into_inner());
        self.direct_tunnel_of(&map)
    }

    pub(super) fn tunnel_local(&self, name: &str) -> Option<String> {
        self.tunnels
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .map(|t| t.local.clone())
    }

    /// Directory a relative unix-socket `local` is anchored to: the config
    /// file's directory when known, otherwise the executable's directory.
    pub(super) fn local_base_dir(&self) -> PathBuf {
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
    pub(super) fn attach_local(&self, tunnel: &str, upstream: &str) -> Option<String> {
        let local = if upstream.trim().is_empty() {
            self.tunnel_local(tunnel)?
        } else {
            upstream.trim().to_string()
        };
        Some(self.resolve_local(&local))
    }

    /// Resolve a relative unix-socket `local` against [`Self::local_base_dir`].
    /// `host:port` targets and absolute paths are returned unchanged.
    pub(super) fn resolve_local(&self, local: &str) -> String {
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

    pub(super) fn tunnel_stats(&self, name: &str) -> Arc<ClientTunnelStats> {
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

    pub(super) fn set_tunnels(&self, tunnels: Vec<ConfigTunnel>) {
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
    pub(super) fn apply_config(&self, payload: ConfigPayload) {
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
    pub(super) fn apply_update_directive(&self, d: ClientUpdateDirective) {
        let Some(h) = &self.update else {
            tracing::warn!(version = %d.version, "update directive received but no updater in this run");
            return;
        };
        if let Some(reason) = container_rejection(crate::client_update::deploy_mode(), d.force) {
            tracing::warn!(version = %d.version, reason, "update directive rejected");
            if let Ok(mut st) = h.status.write() {
                st.latest_version = Some(d.version.clone());
                st.last_error = Some(reason.to_string());
                st.set_state(UpdateState::Failed);
            }
            h.kick.notify_one();
            return;
        }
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
    pub(super) fn persist_config(&self) {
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

    pub(super) fn cancel_generation(&self) {
        let mut g = self.generation.write().unwrap_or_else(|e| e.into_inner());
        g.cancel();
        *g = CancellationToken::new();
    }

    pub(super) fn generation_token(&self) -> CancellationToken {
        self.generation
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(super) fn update_from_hello_ok(&self, ok: &HelloOkPayload) {
        if ok.pool_target > 0 {
            self.pool_target.store(ok.pool_target, Ordering::Relaxed);
        }
        if ok.heartbeat_sec > 0 {
            self.heartbeat_sec
                .store(ok.heartbeat_sec, Ordering::Relaxed);
        }
    }

    pub(super) fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
        self.ready_notify.notify_waiters();
    }

    pub(super) async fn wait_ready(&self) {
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

    pub(super) fn stats_payload(&self) -> StatsPayload {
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
            deploy: crate::client_update::deploy_mode().to_string(),
            target: crate::client_update::local_target_id().unwrap_or_default(),
        }
    }

    /// What to report over `STATS` about the last server-pushed update.
    ///
    /// Only terminal or in-flight outcomes are reported (`updating`,
    /// `updated`, `failed`); `idle` carries no information the console acts
    /// on, so the field stays absent and the JSON shape is the same as before
    /// for clients that were never updated.
    pub(super) fn update_report(&self) -> Option<ClientUpdateReport> {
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

    pub(super) fn auth_uses_hmac(&self) -> bool {
        self.cfg.auth.eq_ignore_ascii_case("hmac") && !self.auth_downgraded.load(Ordering::Relaxed)
    }

    /// Fall back to v1 token auth once when the server says it does not know
    /// the HMAC HELLO version. Returns true when the caller should reconnect.
    pub(super) fn downgrade_auth(&self, e: &HelloErrPayload) -> bool {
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

    pub(super) fn hello(&self, role: &str) -> HelloPayload {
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

/// `v1.4.0` and `1.4.0` name the same release.
fn same_version(a: &str, b: &str) -> bool {
    a.trim().trim_start_matches('v') == b.trim().trim_start_matches('v')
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
    use crate::client::{parse_client_config, parse_client_file, temp_dir};
    use std::sync::{Arc, RwLock};
    use tokio_util::sync::CancellationToken;

    #[test]
    fn pool_defaults_match_the_contract() {
        let cfg =
            parse_client_config("server = \"127.0.0.1:7000\"\nclient_id = \"home\"\n").unwrap();
        let st = State::new(cfg);
        assert_eq!(st.pool_target.load(Ordering::Relaxed), 64);
        assert_eq!(st.pool_max.load(Ordering::Relaxed), 512);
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
            force: true,
        }
    }

    #[test]
    fn container_directive_without_force_is_reported_as_failed() {
        let old = std::env::var("PIERCE_DEPLOY").ok();
        std::env::set_var("PIERCE_DEPLOY", "container");
        let (h, mut rx) = update_handle();
        let st = state_with_update(h.clone());
        let mut d = directive("v99.0.0");
        d.force = false;
        st.apply_update_directive(d);
        assert!(rx.try_recv().is_err(), "no install may be queued");
        let report = st.stats_payload().update.expect("failure report");
        assert_eq!(report.state, "failed");
        assert!(
            report.error.contains("容器部署") && report.error.contains("重建容器"),
            "{}",
            report.error
        );
        match old {
            Some(v) => std::env::set_var("PIERCE_DEPLOY", v),
            None => std::env::remove_var("PIERCE_DEPLOY"),
        }
    }

    #[test]
    fn container_directive_requires_force() {
        assert_eq!(
            container_rejection("container", false),
            Some("容器部署：请更新镜像并重建容器")
        );
        assert_eq!(container_rejection("container", true), None);
        assert_eq!(container_rejection("bare", false), None);
    }

    #[test]
    fn stats_carry_the_update_state_and_only_when_there_is_one() {
        // No update machinery (bare `client::run`): the field stays absent.
        let plain = State::new(
            parse_client_config("server = \"127.0.0.1:7000\"\nclient_id = \"home\"\n").unwrap(),
        );
        let payload = plain.stats_payload();
        assert!(payload.update.is_none());
        assert!(!payload.deploy.is_empty());
        assert!(
            payload.deploy == "container" || payload.deploy == "bare",
            "{}",
            payload.deploy
        );
        assert_eq!(
            payload.target,
            crate::client_update::local_target_id().unwrap_or_default()
        );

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
}
