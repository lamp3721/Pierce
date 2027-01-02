//! Update status, marker files and the shared runner state.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::CLIENT_VERSION;

// ---------------------------------------------------------------------------
// Update status
// ---------------------------------------------------------------------------

/// Deployment shape reported to the console.
pub fn deploy_mode() -> &'static str {
    if let Ok(v) = std::env::var("PIERCE_DEPLOY") {
        if v.trim().eq_ignore_ascii_case("container") {
            return "container";
        }
        if v.trim().eq_ignore_ascii_case("bare") {
            return "bare";
        }
    }
    if Path::new("/.dockerenv").exists() {
        "container"
    } else {
        "bare"
    }
}

pub fn in_container() -> bool {
    deploy_mode() == "container"
}

pub const CONTAINER_UPDATE_NOTE: &str =
    "当前运行在容器里：包更新只影响本容器，重建后会回到镜像版本；长期更新请拉新镜像并重建容器";
pub const CONTAINER_FORCE_NOTE: &str =
    "临时替换容器可写层；重建容器后会回到镜像版本。长期更新请拉新镜像并重建容器";

/// Lifecycle state of a server-pushed client update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateState {
    Idle,
    Updating,
    Updated,
    Failed,
    RolledBack,
}

impl UpdateState {
    pub fn as_str(&self) -> &'static str {
        match self {
            UpdateState::Idle => "idle",
            UpdateState::Updating => "updating",
            UpdateState::Updated => "updated",
            UpdateState::Failed => "failed",
            UpdateState::RolledBack => "rolled_back",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateStatus {
    pub state: UpdateState,
    pub current_version: String,
    /// Version this update targeted (or the running version when a preflight
    /// validation failed and no target was known yet).
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub latest_version: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub last_updated_at: Option<u64>,
    /// Deployment warning shown by the local page (only when relevant).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl UpdateStatus {
    pub fn new() -> Self {
        Self {
            state: UpdateState::Idle,
            current_version: CLIENT_VERSION.to_string(),
            version: None,
            latest_version: None,
            last_error: None,
            last_updated_at: None,
            note: None,
        }
    }

    pub fn set_state(&mut self, state: UpdateState) {
        self.state = state;
        if state != UpdateState::Updating {
            self.last_updated_at = Some(now_unix());
        }
    }
}

impl Default for UpdateStatus {
    fn default() -> Self {
        Self::new()
    }
}

fn persist_status(runner: &UpdateRunner, status: &UpdateStatus) {
    if let Err(e) = save_status(&runner.config_path, status) {
        tracing::warn!(error = %e, "cannot persist update status");
    }
}

/// Record a successful install before the process hands off to the launcher
/// (or before the replacement is spawned). The new page reads this line.
pub fn record_update_success(runner: &UpdateRunner) {
    runner.with_status(|s| {
        s.version = s
            .latest_version
            .clone()
            .or_else(|| Some(CLIENT_VERSION.to_string()));
        s.last_error = None;
        if s.note.is_none() && in_container() {
            s.note = Some(CONTAINER_UPDATE_NOTE.to_string());
        }
        s.set_state(UpdateState::Updated);
    });
    let st = runner
        .status
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    persist_status(runner, &st);
}

/// Record a failed install. `version` is the target when known, otherwise the
/// running version (the page always has a version to show).
pub fn record_update_failure(runner: &UpdateRunner, version: Option<&str>, error: &str) {
    runner.with_status(|s| {
        s.version = Some(
            version
                .map(str::to_string)
                .unwrap_or_else(|| CLIENT_VERSION.to_string()),
        );
        s.last_error = Some(error.to_string());
        s.set_state(UpdateState::Failed);
    });
    let st = runner
        .status
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    persist_status(runner, &st);
}

pub type SharedUpdateStatus = Arc<RwLock<UpdateStatus>>;

pub(super) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Marker file inside the config directory (`<config dir>/client_update.json`).
pub const UPDATE_MARKER_FILE: &str = "client_update.json";

pub const MARKER_PENDING: &str = "pending";
pub const MARKER_HEALTHY: &str = "healthy";
pub const MARKER_ROLLED_BACK: &str = "rolled_back";

/// Written by the client before it exits 76, resolved by the launcher once the
/// new binary proved (or failed to prove) that it starts, then consumed by the
/// client on its next start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateMarker {
    pub from_version: String,
    pub to_version: String,
    /// The `.bak0` the replaced binary was saved as (rollback source).
    pub backup: String,
    /// `pending` | `healthy` | `rolled_back`.
    pub state: String,
    /// Why the rollback happened (empty for pending/healthy).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    pub at: u64,
}

/// `<config dir>/client_update.json`.
pub fn marker_path(config_path: &Path) -> PathBuf {
    match config_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(UPDATE_MARKER_FILE),
        _ => PathBuf::from(UPDATE_MARKER_FILE),
    }
}

/// Read the marker (`None` when absent or unreadable).
pub fn read_marker(path: &Path) -> Option<UpdateMarker> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Atomically write the marker with mode 0600.
pub fn write_marker(path: &Path, marker: &UpdateMarker) -> Result<()> {
    let text = serde_json::to_string_pretty(marker)?;
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let tmp = dir.join(format!(".{}.tmp", std::process::id()));
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp)
            .with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(text.as_bytes())?;
        f.sync_all().context("fsync update marker")?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

/// Remove the marker; a missing file is not an error.
pub fn remove_marker(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(path = %path.display(), error = %e, "remove update marker failed"),
    }
}

/// Apply a terminal marker (`healthy` / `rolled_back`) to the persisted status
/// and delete it. A `pending` marker is left for [`spawn_marker_watcher`].
///
/// Returns `true` while the marker is still pending (the caller then starts the
/// watcher once a runtime exists).
pub fn resolve_update_marker(config_path: &Path) -> bool {
    let path = marker_path(config_path);
    let Some(m) = read_marker(&path) else {
        return false;
    };
    match m.state.as_str() {
        MARKER_HEALTHY | MARKER_ROLLED_BACK => {
            apply_terminal_marker(config_path, &path, &m, None);
            false
        }
        _ => true,
    }
}

fn apply_terminal_marker(
    config_path: &Path,
    path: &Path,
    m: &UpdateMarker,
    shared: Option<&SharedUpdateStatus>,
) {
    let mut st = load_status(config_path).unwrap_or_default();
    match m.state.as_str() {
        MARKER_HEALTHY => {
            st.set_state(UpdateState::Updated);
            st.current_version = CLIENT_VERSION.to_string();
            st.version = Some(m.to_version.clone());
            st.latest_version = Some(m.to_version.clone());
            st.last_error = None;
            tracing::info!(from = %m.from_version, to = %m.to_version, "update confirmed healthy");
        }
        MARKER_ROLLED_BACK => {
            st.set_state(UpdateState::RolledBack);
            st.version = Some(m.to_version.clone());
            st.latest_version = Some(m.to_version.clone());
            st.last_error = Some(if m.error.is_empty() {
                format!("{} failed its health check; rolled back", m.to_version)
            } else {
                m.error.clone()
            });
            tracing::warn!(to = %m.to_version, reason = %m.error, "update rolled back");
        }
        _ => return,
    }
    if let Err(e) = save_status(config_path, &st) {
        tracing::warn!(error = %e, "persist update status failed");
    }
    if let Some(shared) = shared {
        if let Ok(mut live) = shared.write() {
            live.state = st.state;
            live.latest_version = st.latest_version.clone();
            live.last_error = st.last_error.clone();
            live.last_updated_at = st.last_updated_at;
        }
    }
    remove_marker(path);
}

/// Poll a `pending` marker until the launcher flips it, then apply the verdict
/// (the marker is written while this process is already running, so the file
/// has to be watched rather than read once).
pub fn spawn_marker_watcher(config_path: PathBuf, shared: Option<SharedUpdateStatus>) {
    let path = marker_path(&config_path);
    let Some(m) = read_marker(&path) else {
        return;
    };
    if m.state != MARKER_PENDING {
        apply_terminal_marker(&config_path, &path, &m, shared.as_ref());
        return;
    }
    tokio::spawn(async move {
        // Bounded: a launcher that died leaves the marker pending forever; the
        // status then simply keeps saying `updating`.
        let deadline = std::time::Instant::now() + Duration::from_secs(300);
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let Some(m) = read_marker(&path) else {
                return;
            };
            if m.state == MARKER_HEALTHY || m.state == MARKER_ROLLED_BACK {
                apply_terminal_marker(&config_path, &path, &m, shared.as_ref());
                return;
            }
            if std::time::Instant::now() >= deadline {
                return;
            }
        }
    });
}

/// Path of the state file inside the config directory.
pub fn state_file(config_path: &Path) -> PathBuf {
    match config_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join("update_state.json"),
        _ => PathBuf::from("update_state.json"),
    }
}

pub fn save_status(config_path: &Path, status: &UpdateStatus) -> Result<()> {
    let text = serde_json::to_string_pretty(status)?;
    crate::client::write_atomic(&state_file(config_path), &text)
        .map_err(|e| anyhow!("write update status: {e}"))
}

pub fn load_status(config_path: &Path) -> Option<UpdateStatus> {
    let text = std::fs::read_to_string(state_file(config_path)).ok()?;
    let mut st: UpdateStatus = serde_json::from_str(&text).ok()?;
    // The running binary is the truth: a state file written by the process this
    // one just replaced still names the old version.
    st.current_version = CLIENT_VERSION.to_string();
    Some(st)
}

// ---------------------------------------------------------------------------
// Runner
// ---------------------------------------------------------------------------

/// Everything the update loop needs: where the binary is, how to restart it,
/// and the shared status.
pub struct UpdateRunner {
    pub status: SharedUpdateStatus,
    pub config_path: PathBuf,
    /// Executable to replace and to (re)start.
    pub exe: PathBuf,
    /// Args to pass to the restarted process (from the current command line).
    pub args: Vec<std::ffi::OsString>,
    /// Cancelled right before a restart so the WebUI and the client run stop
    /// and release their listeners first.
    pub shutdown: CancellationToken,
    /// Serializes the local upload install and the directive worker.
    pub install_lock: Arc<tokio::sync::Mutex<()>>,
}

impl UpdateRunner {
    pub fn new(
        status: SharedUpdateStatus,
        config_path: PathBuf,
        exe: PathBuf,
        args: Vec<std::ffi::OsString>,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            status,
            config_path,
            exe,
            args,
            shutdown,
            install_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub(super) fn with_status(&self, f: impl FnOnce(&mut UpdateStatus)) {
        if let Ok(mut st) = self.status.write() {
            f(&mut st);
        }
    }

    /// Load the on-disk config (so config edits via the WebUI take effect next
    /// cycle without restarting the loop).
    pub(super) fn disk_config(&self) -> Option<crate::client::ClientFileConfig> {
        crate::client::load_client_config(&self.config_path.to_string_lossy()).ok()
    }

    pub(super) fn persist(&self, status: &UpdateStatus) {
        if let Err(e) = save_status(&self.config_path, status) {
            tracing::warn!(error = %e, "cannot persist update status");
        }
    }

    pub(super) fn set(&self, state: UpdateState, error: Option<String>) {
        self.with_status(|st| {
            st.set_state(state);
            if error.is_some() {
                st.last_error = error;
            }
        });
        let st = self
            .status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.persist(&st);
    }
}

#[cfg(test)]
pub(super) fn temp_cfg(tag: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "pierce-marker-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("client.toml");
    (dir, cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, RwLock};
    use tokio_util::sync::CancellationToken;

    #[test]
    fn update_result_success_and_failure_round_trip_on_disk() {
        let (dir, cfg) = temp_cfg("result");
        let r = UpdateRunner::new(
            Arc::new(RwLock::new(UpdateStatus::default())),
            cfg.clone(),
            dir.join("pierce-client"),
            Vec::new(),
            CancellationToken::new(),
        );
        r.status.write().unwrap().latest_version = Some("v9.9.9".into());
        record_update_success(&r);
        let st = load_status(&cfg).expect("success status");
        assert_eq!(st.state, UpdateState::Updated);
        assert_eq!(st.version.as_deref(), Some("v9.9.9"));
        assert!(st.last_updated_at.is_some());

        record_update_failure(&r, Some("v8.0.0"), "download failed");
        let st = load_status(&cfg).expect("failure status");
        assert_eq!(st.state, UpdateState::Failed);
        assert_eq!(st.version.as_deref(), Some("v8.0.0"));
        assert_eq!(st.last_error.as_deref(), Some("download failed"));
        assert!(st.last_updated_at.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn status_moves_through_its_states_and_round_trips_on_disk() {
        let dir = std::env::temp_dir().join(format!("pierce-status-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("client.toml");

        let mut st = UpdateStatus::new();
        assert_eq!(st.state, UpdateState::Idle);
        assert_eq!(st.current_version, CLIENT_VERSION);
        assert_eq!(st.state.as_str(), "idle");
        assert!(st.last_updated_at.is_none());

        st.latest_version = Some("v9.9.9".into());
        st.set_state(UpdateState::Updating);
        assert!(
            st.last_updated_at.is_none(),
            "in-flight state is not a result"
        );
        st.last_error = Some("boom".into());
        st.set_state(UpdateState::Failed);
        assert!(st.last_updated_at.is_some());

        save_status(&cfg, &st).expect("persist");
        let back = load_status(&cfg).expect("reload");
        assert_eq!(back.state, UpdateState::Failed);
        assert_eq!(back.state.as_str(), "failed");
        assert_eq!(back.latest_version.as_deref(), Some("v9.9.9"));
        assert_eq!(back.last_error.as_deref(), Some("boom"));
        assert_eq!(state_file(&cfg), dir.join("update_state.json"));

        let mut rb = UpdateStatus::new();
        rb.set_state(UpdateState::RolledBack);
        assert_eq!(rb.state.as_str(), "rolled_back");
        let mut up = UpdateStatus::new();
        up.set_state(UpdateState::Updated);
        assert_eq!(up.state.as_str(), "updated");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn marker_state_machine_healthy_and_rolled_back() {
        let (dir, cfg) = temp_cfg("states");
        let path = marker_path(&cfg);
        let mk = |state: &str, err: &str| UpdateMarker {
            from_version: "v1.0.0".into(),
            to_version: "v2.0.0".into(),
            backup: dir.join("pierce-client.bak0").display().to_string(),
            state: state.into(),
            error: err.into(),
            at: 1,
        };

        // Pending: left alone for the watcher.
        write_marker(&path, &mk(MARKER_PENDING, "")).unwrap();
        assert!(resolve_update_marker(&cfg), "pending must not be consumed");

        // Healthy: status becomes `updated`, marker removed.
        write_marker(&path, &mk(MARKER_HEALTHY, "")).unwrap();
        assert!(!resolve_update_marker(&cfg));
        assert!(!path.exists(), "marker must be deleted after reading");
        let st = load_status(&cfg).expect("status persisted");
        assert_eq!(st.state, UpdateState::Updated);
        assert_eq!(st.latest_version.as_deref(), Some("v2.0.0"));
        assert!(st.last_error.is_none());

        // Rolled back: status records rolled_back + last_error.
        write_marker(&path, &mk(MARKER_ROLLED_BACK, "health check failed")).unwrap();
        assert!(!resolve_update_marker(&cfg));
        assert!(!path.exists());
        let st = load_status(&cfg).expect("status persisted");
        assert_eq!(st.state, UpdateState::RolledBack);
        assert_eq!(st.last_error.as_deref(), Some("health check failed"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
