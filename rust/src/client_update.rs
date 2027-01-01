//! Self-update for `pierce-client` (v1.4).
//!
//! The client pulls a version manifest over HTTPS on a schedule, compares it
//! with its own [`crate::CLIENT_VERSION`], and — when a newer release is published —
//! downloads, verifies and atomically replaces its own executable, then
//! restarts itself in place. Nothing here touches the data plane: the loop
//! runs as an independent background task.
//!
//! The manifest schema is shared with the server and the console: schema 1
//! carries both release versions, and the client only ever compares
//! `client_version` (`version` is the server's release and is only used as a
//! schema 1 fallback):
//!
//! ```json
//! {
//!   "schema": 1,
//!   "version": "v2.4.0",
//!   "server_version": "v2.4.0",
//!   "client_version": "v2.4.0",
//!   "published_at": "2027-01-01T00:00:00Z",
//!   "min_supported": "v0.1.0",
//!   "notes": "one line",
//!   "url_base": "https://github.com/lamp3721/Pierce/releases/download/v2.4.0",
//!   "targets": [
//!     {
//!       "id": "linux-x86_64",
//!       "server": { "name": "...", "sha256": "<hex>", "size": 0 },
//!       "pierced": { "name": "...", "sha256": "<hex>", "size": 0 },
//!       "client": { "name": "...", "sha256": "<hex>", "size": 0 },
//!       "docker": { "server_image": "...", "client_image": "...", "tag": "v2.4.0" }
//!     }
//!   ]
//! }
//! ```
//!
//! Schema 1 `version` is still accepted as a fallback for old manifests and
//! rollbacks; `server_version` / `client_version` win when present. Schema 2
//! remains supported (both version fields required).
//!
//! Transport rules: the **manifest itself must be `https://`** (its `update_url`
//! is the trust root), while **release archives may be downloaded over
//! `http://` or `https://`** — a self-hosted mirror (`<update_base_url>/update/…`)
//! is commonly plain HTTP. Archive integrity never depends on the transport:
//! the downloaded bytes are always checked against the manifest/directive
//! `sha256` before the binary is replaced.

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;

use crate::proto::ClientUpdateDirective;
use crate::CLIENT_VERSION;

/// Newest manifest schema this client understands (schema 1 is still accepted
/// for old manifests / rollbacks: it names a single `version`).
pub const MANIFEST_SCHEMA: u32 = 2;
/// Legacy manifest schema: `version` is both server and client version.
const MANIFEST_SCHEMA_V1: u32 = 1;
/// How long the freshly spawned replacement process gets to prove it started
/// before the current process treats the restart as failed.
const RESTART_GRACE: Duration = Duration::from_secs(5);
/// Upper bound on a downloaded release archive.
const MAX_ARCHIVE: u64 = 512 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Manifest
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    /// Internal, normalized release version. For schema 1 it is the original
    /// `version`; for schema 2 it mirrors `client_version` (the client only
    /// updates itself, the server release is informational here).
    #[serde(default)]
    pub version: String,
    /// Schema 2: server release tag (required when `schema == 2`).
    #[serde(default)]
    pub server_version: String,
    /// Schema 2: client release tag (required when `schema == 2`).
    #[serde(default)]
    pub client_version: String,
    #[serde(default)]
    pub published_at: String,
    #[serde(default)]
    pub min_supported: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub url_base: String,
    #[serde(default)]
    pub targets: Vec<ManifestTarget>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ManifestTarget {
    pub id: String,
    #[serde(default)]
    pub server: Option<ManifestArtifact>,
    #[serde(default)]
    pub pierced: Option<ManifestArtifact>,
    #[serde(default)]
    pub client: Option<ManifestArtifact>,
    #[serde(default)]
    pub docker: Option<ManifestDocker>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ManifestArtifact {
    pub name: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ManifestDocker {
    #[serde(default)]
    pub server_image: String,
    #[serde(default)]
    pub client_image: String,
    #[serde(default)]
    pub tag: String,
}

/// Target platform id, e.g. `linux-x86_64`.
pub fn target_id() -> String {
    let os = if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "unknown"
    };
    let arch = if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else if cfg!(target_arch = "arm") {
        "arm"
    } else {
        "unknown"
    };
    format!("{os}-{arch}")
}

/// Pick the manifest entry matching this host.
pub fn select_target<'a>(manifest: &'a Manifest, id: &str) -> Option<&'a ManifestTarget> {
    manifest.targets.iter().find(|t| t.id == id)
}

/// Compare `vX.Y.Z` versions (an optional leading `v` is allowed). Returns
/// `true` when `latest` is strictly newer than `current`.
pub fn is_newer(latest: &str, current: &str) -> bool {
    let parse = |s: &str| -> Option<Vec<u64>> {
        let s = s.trim().trim_start_matches('v');
        let mut parts = Vec::new();
        for p in s.split('.') {
            parts.push(p.parse::<u64>().ok()?);
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts)
        }
    };
    match (parse(latest), parse(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// Parse a manifest document, accept schema 1 or 2, and normalize the version
/// fields the client compares against.
///
/// * schema 1: each of `server_version` / `client_version` prefers the
///   manifest's own field and falls back to `version` when it is absent; an
///   empty `version` is fine when both version fields are present. Old
///   single-`version` manifests and rollbacks keep working.
/// * schema 2: `server_version` and `client_version` are both required;
/// * anything else: error.
pub fn parse_manifest(bytes: &[u8]) -> Result<Manifest> {
    let mut manifest: Manifest = serde_json::from_slice(bytes).context("parse version manifest")?;
    let fallback = |field: &str, version: &str| -> String {
        if !field.trim().is_empty() {
            field.trim().to_string()
        } else {
            version.trim().to_string()
        }
    };
    match manifest.schema {
        MANIFEST_SCHEMA_V1 => {
            // All three may be present; `version` alone (legacy) is enough.
            if manifest.version.trim().is_empty()
                && manifest.client_version.trim().is_empty()
                && manifest.server_version.trim().is_empty()
            {
                bail!("manifest has no version");
            }
            manifest.client_version =
                fallback(&manifest.client_version, &manifest.version);
            manifest.server_version =
                fallback(&manifest.server_version, &manifest.version);
        }
        MANIFEST_SCHEMA => {
            if manifest.server_version.trim().is_empty() {
                bail!("manifest has no server_version");
            }
            if manifest.client_version.trim().is_empty() {
                bail!("manifest has no client_version");
            }
            // Downstream bookkeeping (status/skip/rollback) tracks the client.
            manifest.version = manifest.client_version.clone();
        }
        other => bail!(
            "manifest schema {other} unsupported (expected {MANIFEST_SCHEMA_V1} or {MANIFEST_SCHEMA})"
        ),
    }
    Ok(manifest)
}

/// Fetch and parse the manifest at `url` (must be HTTPS).
pub async fn fetch_manifest(url: &str, timeout: Duration) -> Result<Manifest> {
    let bytes = fetch_https(url, timeout).await?;
    parse_manifest(&bytes).with_context(|| format!("read manifest from {url}"))
}

/// Download a release archive to memory.
///
/// Unlike the manifest (HTTPS only), the archive may be fetched over `http://`
/// or `https://`: self-hosted update mirrors are commonly plain HTTP. The
/// archive is still verified against the manifest/directive `sha256` before it
/// is installed, so integrity does not depend on the transport.
pub async fn download(url: &str, timeout: Duration) -> Result<Vec<u8>> {
    fetch_download(url, timeout).await
}

/// sha256 hex digest of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    use ring::digest::{digest, SHA256};
    let d = digest(&SHA256, data);
    let mut out = String::with_capacity(d.as_ref().len() * 2);
    for b in d.as_ref() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Verify `data` against an expected lowercase hex sha256.
pub fn verify_sha256(data: &[u8], expected: &str) -> Result<()> {
    let got = sha256_hex(data);
    if !got.eq_ignore_ascii_case(expected.trim()) {
        bail!("sha256 mismatch: expected {expected}, got {got}");
    }
    Ok(())
}

/// Extract the `pierce-client` executable from a `.tar.gz` archive.
///
/// Only regular-file entries are considered; the match is on the basename so
/// both `pierce-client` and `./pierce-client` work.
pub fn extract_binary(tar_gz: &[u8], wanted: &str) -> Result<Vec<u8>> {
    let raw = gzip_decompress(tar_gz)?;
    let mut rd = Cursor::new(raw.as_slice());
    let mut buf = [0u8; 512];
    loop {
        rd.read_exact(&mut buf).context("tar header truncated")?;
        if buf.iter().all(|&b| b == 0) {
            bail!("binary {wanted} not found in archive");
        }
        let name = tar_string(&buf[0..100]);
        if name.is_empty() {
            // Long-name (GNU 'L') or unexpected entry: skip its body.
        }
        let typeflag = buf[156] as char;
        let size = tar_octal(&buf[124..136])?;
        // A ustar long name may be split across the prefix field.
        let full = if name.is_empty() {
            tar_string(&buf[345..500])
        } else {
            let prefix = tar_string(&buf[345..500]);
            if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            }
        };
        if typeflag == 'L' {
            // GNU long name: the body holds the real name; skip it.
            std::io::copy(&mut rd.by_ref().take(size), &mut std::io::sink()).ok();
            continue;
        }
        if (typeflag == '0' || typeflag == '\0')
            && Path::new(&full)
                .file_name()
                .map(|n| n == wanted)
                .unwrap_or(false)
        {
            let mut body = vec![0u8; size as usize];
            rd.read_exact(&mut body).context("tar body truncated")?;
            return Ok(body);
        }
        // Skip this entry's body (rounded up to 512).
        let skip = ((size + 511) / 512) * 512;
        std::io::copy(&mut rd.by_ref().take(skip), &mut std::io::sink())
            .context("skip tar entry")?;
    }
}

fn gzip_decompress(data: &[u8]) -> Result<Vec<u8>> {
    let mut dec = flate2::read::GzDecoder::new(Cursor::new(data));
    let mut out = Vec::new();
    dec.read_to_end(&mut out)
        .context("gunzip release archive")?;
    Ok(out)
}

fn tar_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

fn tar_octal(bytes: &[u8]) -> Result<u64> {
    let s = tar_string(bytes);
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(&s, 8).with_context(|| format!("bad tar size {s:?}"))
}

// ---------------------------------------------------------------------------
// Atomic replacement + backups
// ---------------------------------------------------------------------------

/// Shift existing `.bakN` files up by one (`.bak0` → `.bak1`, …), dropping
/// any beyond `keep`, so the current executable can become the new `.bak0`.
fn rotate_backups(exe: &Path, keep: usize) -> Result<()> {
    if keep == 0 {
        return Ok(());
    }
    let name = exe
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut paths: Vec<(u32, PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(exe.parent().unwrap_or(Path::new("."))) {
        for e in entries.flatten() {
            let file_name = e.file_name();
            let Some(s) = file_name.to_str() else {
                continue;
            };
            let prefix = format!("{name}.bak");
            if let Some(idx) = s.strip_prefix(&prefix).and_then(|r| r.parse::<u32>().ok()) {
                paths.push((idx, e.path()));
            }
        }
    }
    paths.sort_by_key(|(i, _)| *i);
    // Walk from the highest index down: shifting `i` to `i + 1` must not
    // clobber a file we have not moved yet, and anything that would land on
    // index `keep` (or beyond) is out of the window and is dropped.
    for (i, p) in paths.iter().rev() {
        if *i as usize + 1 >= keep {
            let _ = std::fs::remove_file(p);
            continue;
        }
        let target = exe.with_file_name(format!("{name}.bak{}", i + 1));
        if target != *p {
            std::fs::rename(p, &target)?;
        }
    }
    Ok(())
}

/// Atomically replace the executable at `exe` with `new`, keeping up to
/// `keep` backups of the previous binary.
pub fn replace_binary(exe: &Path, new: &[u8], keep: usize) -> Result<()> {
    let dir = exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| format!("create dir {}", dir.display()))?;
    rotate_backups(exe, keep)?;
    // Preserve the current binary as `.bak0` (if any backups are kept).
    if keep > 0 && exe.exists() {
        let bak = exe.with_file_name(format!(
            "{}.bak0",
            exe.file_name().unwrap_or_default().to_string_lossy()
        ));
        std::fs::rename(exe, &bak).with_context(|| format!("backup {}", bak.display()))?;
    }
    let tmp = dir.join(format!(
        ".{}.update.tmp",
        exe.file_name().unwrap_or_default().to_string_lossy()
    ));
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)
            .with_context(|| format!("create temp {}", tmp.display()))?;
        f.write_all(new)?;
        f.sync_all().context("fsync temp update file")?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
            .context("chmod replacement binary")?;
    }
    std::fs::rename(&tmp, exe).with_context(|| format!("atomic replace {}", exe.display()))?;
    Ok(())
}

/// Restore the newest `.bak` over `exe` (rollback).
pub fn rollback_binary(exe: &Path) -> Result<()> {
    let name = exe
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let bak = exe.with_file_name(format!("{name}.bak0"));
    if !bak.exists() {
        bail!("no backup to roll back to at {}", bak.display());
    }
    std::fs::rename(&bak, exe).with_context(|| format!("rollback {}", exe.display()))?;
    // The rolled-back file is now in place; move the bad binary aside as bak0
    // so the next cycle starts from a known-good file.
    Ok(())
}

// ---------------------------------------------------------------------------
// Update status
// ---------------------------------------------------------------------------

/// Lifecycle state of the self-update loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateState {
    Idle,
    Checking,
    Updating,
    Updated,
    Failed,
    RolledBack,
}

impl UpdateState {
    pub fn as_str(&self) -> &'static str {
        match self {
            UpdateState::Idle => "idle",
            UpdateState::Checking => "checking",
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
    #[serde(default)]
    pub latest_version: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub last_updated_at: Option<u64>,
    /// Release that was installed once and rolled back. The loop refuses to
    /// install it again until a different version is published, so a restart
    /// cannot turn a bad release into a restart storm.
    #[serde(default)]
    pub skipped_version: Option<String>,
}

impl UpdateStatus {
    pub fn new() -> Self {
        Self {
            state: UpdateState::Idle,
            current_version: CLIENT_VERSION.to_string(),
            latest_version: None,
            last_error: None,
            last_updated_at: None,
            skipped_version: None,
        }
    }

    pub fn set_state(&mut self, state: UpdateState) {
        self.state = state;
        if state != UpdateState::Checking && state != UpdateState::Updating {
            self.last_updated_at = Some(now_unix());
        }
    }
}

impl Default for UpdateStatus {
    fn default() -> Self {
        Self::new()
    }
}

pub type SharedUpdateStatus = Arc<RwLock<UpdateStatus>>;

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Update marker: the hand-off between pierce-client and pierce-client-init
// ---------------------------------------------------------------------------

/// Exit code a supervised client uses to say "the binary was replaced, restart
/// me now". `pierce-client-init` treats it as an immediate restart (no crash
/// count, no backoff) — the same contract `pierced` has with `pierce-init`.
pub const EXIT_RESTART_FOR_UPDATE: i32 = 76;

/// Environment variable `pierce-client-init` sets on the child it supervises.
/// Without it the client keeps its legacy "spawn the replacement myself" path,
/// so a hand-written `./pierce-client` deployment still self-updates.
pub const SUPERVISED_ENV: &str = "PIERCE_SUPERVISED";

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

fn supervised_from(value: Option<&str>) -> bool {
    matches!(value, Some(v) if v.trim() == "1")
}

/// True when this client runs under `pierce-client-init`.
pub fn is_supervised() -> bool {
    supervised_from(std::env::var(SUPERVISED_ENV).ok().as_deref())
}

/// Marker describing the install that just happened.
fn pending_marker(runner: &UpdateRunner) -> UpdateMarker {
    let to = runner
        .status
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .latest_version
        .clone()
        .unwrap_or_default();
    UpdateMarker {
        from_version: CLIENT_VERSION.to_string(),
        to_version: to,
        backup: runner
            .exe
            .with_file_name(format!(
                "{}.bak0",
                runner.exe.file_name().unwrap_or_default().to_string_lossy()
            ))
            .display()
            .to_string(),
        state: MARKER_PENDING.to_string(),
        error: String::new(),
        at: now_unix(),
    }
}

/// What the updater does once the new binary is in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishMode {
    /// Supervised by `pierce-client-init`: write the marker and exit 76 so the
    /// launcher owns the restart + health verdict + rollback.
    ExitForLauncher,
    /// Legacy unsupervised deployment (`./pierce-client` by hand, old systemd
    /// unit): keep spawning the replacement ourselves.
    SpawnReplacement,
}

/// Pick the post-install path for a given supervision state.
pub fn finish_mode(supervised: bool) -> FinishMode {
    if supervised {
        FinishMode::ExitForLauncher
    } else {
        FinishMode::SpawnReplacement
    }
}

/// Outcome of a completed install, before the caller acts on it.
#[derive(Debug, Clone)]
pub enum UpdateHandoff {
    /// Supervised: the pending marker is on disk, the caller must exit 76.
    ExitForLauncher(UpdateMarker),
    /// Unsupervised fallback: the replacement was spawned and this says whether
    /// it survived the grace period.
    Restarted(bool),
}

/// Decide what happens after `replace_binary` for a given supervision state:
/// supervised writes the marker and reports [`UpdateHandoff::ExitForLauncher`]
/// (the caller exits 76); unsupervised keeps the legacy self-spawn path.
pub async fn finish_update_with(runner: &UpdateRunner, supervised: bool) -> Result<UpdateHandoff> {
    if finish_mode(supervised) == FinishMode::ExitForLauncher {
        let marker = write_pending_handoff(runner)?;
        return Ok(UpdateHandoff::ExitForLauncher(marker));
    }
    let alive = restart_self(runner).await?;
    Ok(UpdateHandoff::Restarted(alive))
}

/// Decide what happens after `replace_binary`: hand off to the launcher (marker
/// + exit 76) when supervised, otherwise self-spawn like before.
pub async fn finish_update(runner: &UpdateRunner) -> Result<bool> {
    match finish_update_with(runner, is_supervised()).await? {
        UpdateHandoff::ExitForLauncher(marker) => {
            tracing::info!(
                from = %marker.from_version,
                to = %marker.to_version,
                "binary replaced; handing off to pierce-client-init (exit {EXIT_RESTART_FOR_UPDATE})"
            );
            std::process::exit(EXIT_RESTART_FOR_UPDATE);
        }
        UpdateHandoff::Restarted(alive) => Ok(alive),
    }
}

/// Write the `pending` marker that describes the install; the caller then exits
/// [`EXIT_RESTART_FOR_UPDATE`] so the launcher restarts and health-gates it.
pub fn write_pending_handoff(runner: &UpdateRunner) -> Result<UpdateMarker> {
    let marker = pending_marker(runner);
    write_marker(&marker_path(&runner.config_path), &marker)?;
    Ok(marker)
}

/// Whether the updater can write next to the binary it has to replace.
fn exe_dir_writable(exe: &Path) -> bool {
    let dir = exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let probe = dir.join(format!(".pierce-write-probe-{}", std::process::id()));
    match std::fs::File::create(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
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
            st.latest_version = Some(m.to_version.clone());
            st.last_error = None;
            tracing::info!(from = %m.from_version, to = %m.to_version, "update confirmed healthy");
        }
        MARKER_ROLLED_BACK => {
            st.set_state(UpdateState::RolledBack);
            st.latest_version = Some(m.to_version.clone());
            st.skipped_version = Some(m.to_version.clone());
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
            live.skipped_version = st.skipped_version.clone();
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
        }
    }

    fn with_status(&self, f: impl FnOnce(&mut UpdateStatus)) {
        if let Ok(mut st) = self.status.write() {
            f(&mut st);
        }
    }

    /// Load the on-disk config (so config edits via the WebUI take effect next
    /// cycle without restarting the loop).
    fn disk_config(&self) -> Option<crate::client::ClientFileConfig> {
        crate::client::load_client_config(&self.config_path.to_string_lossy()).ok()
    }

    fn persist(&self, status: &UpdateStatus) {
        if let Err(e) = save_status(&self.config_path, status) {
            tracing::warn!(error = %e, "cannot persist update status");
        }
    }

    fn set(&self, state: UpdateState, error: Option<String>) {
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

// ---------------------------------------------------------------------------
// HTTP(S) fetch
// ---------------------------------------------------------------------------

/// Scheme of a parsed update URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UrlScheme {
    Http,
    Https,
}

#[derive(Debug)]
pub struct ParsedUrl {
    scheme: UrlScheme,
    host: String,
    port: u16,
    target: String,
}

/// Parse an update URL.
///
/// `allow_http` is `false` for the manifest (HTTPS only, contract §7.6) and
/// `true` for release archives: a self-hosted mirror is usually plain HTTP,
/// and archive integrity is enforced by sha256 rather than by the transport.
fn parse_url(url: &str, allow_http: bool) -> Result<ParsedUrl> {
    let (scheme, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (UrlScheme::Https, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        if !allow_http {
            bail!("update url must use https://");
        }
        (UrlScheme::Http, rest)
    } else if allow_http {
        bail!("update download url must use http:// or https://");
    } else {
        bail!("update url must use https://");
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (userinfo, hostport) = match authority.find('@') {
        Some(i) => (Some(&authority[..i]), &authority[i + 1..]),
        None => (None, authority),
    };
    if userinfo.is_some() {
        bail!("userinfo in update url is not supported");
    }
    let default_port = match scheme {
        UrlScheme::Https => 443,
        UrlScheme::Http => 80,
    };
    let (host, port) = match hostport.rfind(':') {
        Some(i) if hostport[i + 1..].parse::<u16>().is_ok() => {
            (&hostport[..i], hostport[i + 1..].parse::<u16>()?)
        }
        _ => (hostport, default_port),
    };
    if host.is_empty() {
        bail!("empty host in update url");
    }
    Ok(ParsedUrl {
        scheme,
        host: host.to_string(),
        port,
        target: path.to_string(),
    })
}

/// Manifest URL: HTTPS only.
fn parse_https_url(url: &str) -> Result<ParsedUrl> {
    parse_url(url, false)
}

/// Archive download URL: `http://` or `https://`.
pub fn parse_download_url(url: &str) -> Result<ParsedUrl> {
    parse_url(url, true)
}

fn root_store() -> Result<RootCertStore> {
    crate::server::tls::init_crypto_provider();
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // A private mirror (and the local drill) may be signed by a CA that is not
    // in the public webpki bundle. The transport still has to be TLS; only the
    // trust anchor moves.
    if let Ok(path) = std::env::var("PIERCE_UPDATE_CA_FILE") {
        if !path.is_empty() {
            let pem = std::fs::read(&path).with_context(|| format!("read update CA {path}"))?;
            let mut rd = Cursor::new(pem);
            for cert in rustls_pemfile::certs(&mut rd) {
                roots
                    .add(cert.context("parse update CA")?)
                    .context("add update CA to the trust anchors")?;
            }
        }
    }
    Ok(roots)
}

/// One GET on an established connection; returns the whole body.
async fn http_get_body<IO>(io: IO, host: &str, target: &str) -> Result<Vec<u8>>
where
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .context("http handshake")?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(Method::GET)
        .uri(target.to_string())
        .header("host", host)
        .body(Empty::<Bytes>::new())
        .context("build request")?;
    let resp = sender.send_request(req).await.context("send request")?;
    if !resp.status().is_success() {
        bail!("update fetch {target}: HTTP {}", resp.status());
    }
    let body = resp
        .into_body()
        .collect()
        .await
        .context("read response body")?
        .to_bytes();
    if body.len() as u64 > MAX_ARCHIVE {
        bail!("update payload too large ({} bytes)", body.len());
    }
    Ok(body.to_vec())
}

async fn fetch_url(u: ParsedUrl, timeout: Duration) -> Result<Vec<u8>> {
    let fut = async move {
        let addr = format!("{}:{}", u.host, u.port);
        let tcp = TcpStream::connect(&addr)
            .await
            .with_context(|| format!("connect {addr}"))?;
        let host = u.host.clone();
        let target = u.target.clone();
        match u.scheme {
            UrlScheme::Https => {
                #[allow(deprecated)]
                // ring provider + builder, see server::tls::init_crypto_provider
                let tls_config = ClientConfig::builder()
                    .with_root_certificates(root_store()?)
                    .with_no_client_auth();
                let connector = TlsConnector::from(Arc::new(tls_config));
                let name = ServerName::try_from(host.clone())
                    .map_err(|e| anyhow!("bad update host {host}: {e}"))?;
                let tls = connector
                    .connect(name, tcp)
                    .await
                    .context("tls handshake")?;
                http_get_body(tls, &host, &target).await
            }
            UrlScheme::Http => http_get_body(tcp, &host, &target).await,
        }
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| anyhow!("update fetch timed out after {}s", timeout.as_secs()))?
}

/// Minimal HTTPS GET returning the whole response body (manifest path).
pub async fn fetch_https(url: &str, timeout: Duration) -> Result<Vec<u8>> {
    fetch_url(parse_https_url(url)?, timeout).await
}

/// Archive download: `http://` or `https://`.
async fn fetch_download(url: &str, timeout: Duration) -> Result<Vec<u8>> {
    fetch_url(parse_download_url(url)?, timeout).await
}

// ---------------------------------------------------------------------------
// One update pass
// ---------------------------------------------------------------------------

/// Verify, extract and atomically install a release archive. Shared by the
/// live path and the offline drill so both exercise the same code.
pub fn apply_archive(
    exe: &Path,
    archive: &[u8],
    artifact: &ManifestArtifact,
    keep_backups: usize,
) -> Result<()> {
    verify_sha256(archive, &artifact.sha256)?;
    let bin = extract_binary(archive, "pierce-client")?;
    replace_binary(exe, &bin, keep_backups)
}

/// Run one update check and apply it if a newer release is available.
/// Returns `Some(new_version)` when the binary was replaced, `None` when the
/// running version is already the newest.
pub async fn update_once(
    runner: &UpdateRunner,
    update_url: &str,
    timeout: Duration,
    keep_backups: usize,
) -> Result<Option<String>> {
    runner.set(UpdateState::Checking, None);

    let manifest = fetch_manifest(update_url, timeout).await?;
    let tid = target_id();
    let Some(target) = select_target(&manifest, &tid) else {
        bail!("manifest has no target for {tid}");
    };
    let Some(artifact) = target.client.as_ref() else {
        bail!("target {tid} has no client artifact");
    };
    let skipped = runner
        .status
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .skipped_version
        .clone();
    if skipped.as_deref() == Some(manifest.client_version.as_str()) {
        runner.with_status(|s| {
            s.latest_version = Some(manifest.client_version.clone());
            s.set_state(UpdateState::RolledBack);
            s.last_error = Some(format!(
                "{} was rolled back earlier; waiting for a different release",
                manifest.client_version
            ));
        });
        runner.persist(
            &runner
                .status
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        );
        tracing::warn!(client_version = %manifest.client_version, "skipping a release that failed before");
        return Ok(None);
    }

    if !is_newer(&manifest.client_version, CLIENT_VERSION) {
        tracing::info!(
            client_version = %manifest.client_version,
            current = CLIENT_VERSION,
            "no update needed"
        );
        runner.with_status(|s| {
            s.latest_version = Some(manifest.client_version.clone());
            s.last_error = None;
            s.set_state(UpdateState::Idle);
        });
        runner.persist(
            &runner
                .status
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        );
        return Ok(None);
    }

    runner.with_status(|s| {
        s.latest_version = Some(manifest.client_version.clone());
        s.set_state(UpdateState::Updating);
    });
    runner.persist(
        &runner
            .status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
    );

    let url = format!(
        "{}/{}",
        manifest.url_base.trim_end_matches('/'),
        artifact.name
    );
    tracing::info!(client_version = %manifest.client_version, url = %url, "downloading update");
    let data = download(&url, timeout).await?;
    if !exe_dir_writable(&runner.exe) {
        bail!("binary directory is not writable; skipping the self-update");
    }
    apply_archive(&runner.exe, &data, artifact, keep_backups)?;
    tracing::info!(client_version = %manifest.client_version, "binary replaced; restarting");

    runner.with_status(|s| {
        s.latest_version = Some(manifest.client_version.clone());
    });
    runner.persist(
        &runner
            .status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
    );
    Ok(Some(manifest.client_version))
}

/// Spawn the replacement process and wait for it to prove it started.
/// Returns `Ok(true)` when the child is alive after the grace period (the
/// caller should exit), `Ok(false)` when the child already died.
///
/// No status is recorded here: this is also the retry used after a rollback,
/// where the state must stay `rolled_back`.
pub async fn spawn_replacement(runner: &UpdateRunner) -> Result<bool> {
    runner.shutdown.cancel();
    // Give the WebUI and the client run a moment to release their sockets.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut child = Command::new(&runner.exe)
        .args(&runner.args)
        .stdout(Stdio::inherit())
        .spawn()
        .with_context(|| format!("spawn replacement {}", runner.exe.display()))?;
    // Poll until the grace period elapses or the child exits.
    let deadline = std::time::Instant::now() + RESTART_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(_status)) => return Ok(false),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    return Ok(true);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => return Err(anyhow!("poll child: {e}")),
        }
    }
}

/// Restart into a freshly installed binary and record the outcome: the update
/// only counts as `updated` once the new process survived the grace period.
pub async fn restart_self(runner: &UpdateRunner) -> Result<bool> {
    let alive = spawn_replacement(runner).await?;
    if alive {
        runner.set(UpdateState::Updated, None);
    }
    Ok(alive)
}

/// Roll the binary back to the previous version (used after a failed restart).
pub fn rollback(runner: &UpdateRunner) -> Result<()> {
    let st = runner
        .status
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let version = st.latest_version.clone();
    rollback_binary(&runner.exe)?;
    runner.with_status(|s| s.skipped_version = version.clone());
    runner.set(UpdateState::RolledBack, None);
    tracing::warn!(version = %version.unwrap_or_default(), "update rolled back");
    Ok(())
}

// ---------------------------------------------------------------------------
// Server-driven directives
// ---------------------------------------------------------------------------

/// Serialises every update path in one process: the periodic self-check and the
/// directives the console pushes over `CONFIG`.
///
/// Only one install runs at a time. A directive that arrives while an install
/// is in flight only replaces the recorded target (last one wins) instead of
/// starting a second download, and the same version submitted twice while it
/// is being installed is a no-op — so a repeated `CONFIG` is idempotent and can
/// never turn into a restart loop.
#[derive(Debug, Default)]
pub struct DirectiveQueue {
    inner: std::sync::Mutex<QueueInner>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Owner {
    /// A console directive for this version is being installed.
    Directive(String),
    /// The periodic manifest self-check is running.
    SelfCheck,
}

#[derive(Debug, Default)]
struct QueueInner {
    /// Directive waiting to be applied (newest wins).
    pending: Option<ClientUpdateDirective>,
    /// Who owns the install slot right now.
    owner: Option<Owner>,
}

impl DirectiveQueue {
    pub fn new() -> Arc<DirectiveQueue> {
        Arc::new(DirectiveQueue::default())
    }

    /// Queue `d`.
    ///
    /// Returns `true` when the caller has to hand it to a worker (the slot was
    /// free), `false` when an install is already in flight: the target was
    /// overridden, no second run is started.
    pub fn submit(&self, d: ClientUpdateDirective) -> bool {
        let mut q = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if q.owner == Some(Owner::Directive(d.version.clone())) {
            // The very same release is already being installed: a repeated
            // CONFIG must not queue a second (identical) run.
            return false;
        }
        if q.owner.is_some() {
            tracing::info!(
                version = %d.version,
                target = ?q.target_version(),
                "update already in flight; overriding the target version"
            );
            q.pending = Some(d);
            return false;
        }
        q.pending = Some(d);
        true
    }

    /// Reserve the slot for the periodic self-check. `false` = an install (or a
    /// queued directive) owns it, so this cycle must be skipped.
    pub fn begin_self_check(&self) -> bool {
        let mut q = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if q.owner.is_some() || q.pending.is_some() {
            return false;
        }
        q.owner = Some(Owner::SelfCheck);
        true
    }

    /// Release the slot after a self-check pass.
    pub fn end_self_check(&self) {
        let mut q = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if q.owner == Some(Owner::SelfCheck) {
            q.owner = None;
        }
    }

    /// Take the next directive to install, marking the slot busy.
    fn next(&self) -> Option<ClientUpdateDirective> {
        let mut q = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let d = q.pending.take()?;
        q.owner = Some(Owner::Directive(d.version.clone()));
        Some(d)
    }

    fn finished(&self) {
        let mut q = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        q.owner = None;
    }

    /// True while an install (directive or self-check) is running.
    pub fn is_busy(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .owner
            .is_some()
    }

    /// Version the queue is working towards (running or queued).
    pub fn target(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .target_version()
    }
}

impl QueueInner {
    fn target_version(&self) -> Option<String> {
        match (&self.owner, &self.pending) {
            (Some(Owner::Directive(v)), _) => Some(v.clone()),
            (_, Some(d)) => Some(d.version.clone()),
            _ => None,
        }
    }
}

/// What the data-plane side needs to execute server-pushed updates.
#[derive(Clone)]
pub struct UpdateHandle {
    /// Shared with the local WebUI, which reads `/api/update` from it.
    pub status: SharedUpdateStatus,
    /// Queue a directive to the worker thread.
    pub directives: tokio::sync::mpsc::UnboundedSender<ClientUpdateDirective>,
    /// Wakes the control loop so a fresh state goes out on `STATS` at once.
    pub kick: Arc<tokio::sync::Notify>,
}

/// Keep the number of `.bakN` files a directive may create inside the range the
/// config allows.
fn keep_backups_of(runner: &UpdateRunner) -> usize {
    runner
        .disk_config()
        .map(|c| c.update_keep_backups.min(10))
        .unwrap_or(1)
}

/// Apply one console directive: download → verify → install → restart.
///
/// Unlike the self-check path this never records `skipped_version`: a failed
/// push must stay retryable from the console instead of being silenced for
/// this release forever.
pub async fn apply_directive(
    runner: &Arc<UpdateRunner>,
    d: &ClientUpdateDirective,
    kick: &Arc<tokio::sync::Notify>,
) -> Result<()> {
    let timeout = Duration::from_secs(if d.timeout_sec == 0 {
        300
    } else {
        d.timeout_sec.clamp(30, 3_600)
    });
    runner.with_status(|s| {
        s.latest_version = Some(d.version.clone());
        s.last_error = None;
        s.set_state(UpdateState::Updating);
    });
    runner.persist(
        &runner
            .status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
    );
    kick.notify_one();

    let outcome = install_directive(runner, d, timeout).await;
    if let Err(e) = &outcome {
        let text = format!("{e:#}");
        tracing::warn!(version = %d.version, error = %text, "server-directed update failed");
        runner.set(UpdateState::Failed, Some(text));
        kick.notify_one();
    }
    outcome
}

async fn install_directive(
    runner: &Arc<UpdateRunner>,
    d: &ClientUpdateDirective,
    timeout: Duration,
) -> Result<()> {
    tracing::info!(version = %d.version, url = %d.url, "downloading pushed update");
    let data = download(&d.url, timeout).await?;
    if d.size > 0 && data.len() as u64 != d.size {
        bail!(
            "archive size mismatch: manifest says {} bytes, got {}",
            d.size,
            data.len()
        );
    }
    verify_sha256(&data, &d.sha256)?;
    let bin = extract_binary(&data, "pierce-client")?;
    if !exe_dir_writable(&runner.exe) {
        bail!("binary directory is not writable; skipping the client self-update");
    }
    let keep = keep_backups_of(runner);
    replace_binary(&runner.exe, &bin, keep)?;
    tracing::info!(version = %d.version, "binary replaced; restarting");

    match finish_update(runner).await {
        Ok(true) => {
            // The replacement process is up and running the new binary.
            std::process::exit(0);
        }
        Ok(false) => {
            let err = format!("{} did not come up after the restart", d.version);
            match rollback_binary(&runner.exe) {
                Ok(()) => Err(anyhow!(err)),
                Err(e) => {
                    tracing::error!(error = %format!("{e:#}"), "rollback failed");
                    Err(anyhow!("{err}; rollback failed: {e:#}"))
                }
            }
        }
        Err(e) => {
            if let Err(rb) = rollback_binary(&runner.exe) {
                tracing::error!(error = %format!("{rb:#}"), "rollback failed");
            }
            Err(e)
        }
    }
}

/// Worker: takes directives off the channel and applies them one at a time.
///
/// The process exits on success (the replacement is already serving), so this
/// loop only keeps running for failures, which are reported over `STATS` and
/// stay retryable from the console.
pub async fn run_directive_worker(
    runner: Arc<UpdateRunner>,
    queue: Arc<DirectiveQueue>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<ClientUpdateDirective>,
    kick: Arc<tokio::sync::Notify>,
) {
    while let Some(first) = rx.recv().await {
        queue.submit(first);
        while let Some(d) = queue.next() {
            // The error is already reported through the shared status.
            let _ = apply_directive(&runner, &d, &kick).await;
            queue.finished();
        }
    }
}

// ---------------------------------------------------------------------------
// Background loop
// ---------------------------------------------------------------------------

/// Run the self-update loop forever: check on start and every interval.
/// Never touches the data plane; failures are recorded and retried next cycle.
///
/// `queue` is the same slot the directive worker takes, so a console push and
/// a periodic check can never install at the same time.
pub async fn run_update_loop(runner: Arc<UpdateRunner>, queue: Arc<DirectiveQueue>) {
    let interval = Duration::from_secs(3600);
    loop {
        let Some(cfg) = runner.disk_config() else {
            tracing::debug!("no config yet; deferring update check");
            tokio::time::sleep(interval).await;
            continue;
        };
        let url = cfg.update_url.trim().to_string();
        if url.is_empty() {
            runner.with_status(|s| s.set_state(UpdateState::Idle));
            runner.persist(
                &runner
                    .status
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            );
            tokio::time::sleep(interval).await;
            continue;
        }
        let interval = Duration::from_secs(cfg.update_interval_sec.clamp(60, 86_400));
        let timeout = Duration::from_secs(cfg.update_timeout_sec.clamp(30, 3_600));
        let keep = cfg.update_keep_backups.min(10);
        if !queue.begin_self_check() {
            // A console directive is being installed: it wins, we just retry
            // on the next tick.
            tracing::debug!("self-update check skipped: an update is in flight");
            tokio::time::sleep(interval).await;
            continue;
        }
        let outcome = update_once(&runner, &url, timeout, keep).await;
        queue.end_self_check();
        match outcome {
            Ok(None) => {
                // Already current: nothing to restart.
            }
            Ok(Some(version)) => {
                tracing::info!(version = %version, "update applied");
                match finish_update(&runner).await {
                    Ok(true) => {
                        // The replacement is up; hand over by exiting.
                        std::process::exit(0);
                    }
                    Ok(false) => {
                        // Replacement died: roll back and retry the restart once.
                        if rollback(&runner).is_ok() {
                            match spawn_replacement(&runner).await {
                                Ok(true) => std::process::exit(0),
                                Ok(false) => {
                                    runner.set(
                                        UpdateState::Failed,
                                        Some("rollback restart also failed".into()),
                                    );
                                    // Both binaries are unusable from here on:
                                    // exit so systemd / docker restarts us
                                    // cleanly instead of leaving a half-dead
                                    // process with no WebUI and no data plane.
                                    std::process::exit(1);
                                }
                                Err(e) => {
                                    runner.set(UpdateState::Failed, Some(e.to_string()));
                                    std::process::exit(1);
                                }
                            }
                        } else {
                            runner.set(UpdateState::Failed, Some("rollback failed".into()));
                            std::process::exit(1);
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %format!("{e:#}"), "restart failed");
                        runner.set(UpdateState::Failed, Some(e.to_string()));
                    }
                }
            }
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "update check failed");
                runner.set(UpdateState::Failed, Some(e.to_string()));
            }
        }
        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST_JSON: &str = r#"{
      "schema": 1,
      "version": "v1.2.3",
      "published_at": "2027-01-01T00:00:00Z",
      "min_supported": "v0.1.0",
      "notes": "test",
      "url_base": "https://example.test/releases/download/v1.2.3",
      "targets": [
        {
          "id": "linux-x86_64",
          "server": {"name": "s.tar.gz", "sha256": "aa", "size": 1},
          "pierced": {"name": "p.tar.gz", "sha256": "bb", "size": 2},
          "client": {"name": "c.tar.gz", "sha256": "cc", "size": 3},
          "docker": {"server_image": "i/s", "client_image": "i/c", "tag": "v1.2.3"}
        }
      ]
    }"#;

    const MANIFEST_JSON_V2: &str = r#"{
      "schema": 2,
      "server_version": "v2.4.0",
      "client_version": "v2.5.1",
      "published_at": "2027-01-01T00:00:00Z",
      "min_supported": "v0.1.0",
      "notes": "test",
      "url_base": "https://example.test/releases/download/v2.4.0",
      "targets": [
        {
          "id": "linux-x86_64",
          "server": {"name": "s.tar.gz", "sha256": "aa", "size": 1},
          "client": {"name": "c.tar.gz", "sha256": "cc", "size": 3},
          "docker": {"server_image": "i/s", "client_image": "i/c", "tag": "v2.4.0"}
        }
      ]
    }"#;

    #[test]
    fn schema1_manifest_fills_both_versions_from_the_legacy_field() {
        let m = parse_manifest(MANIFEST_JSON.as_bytes()).expect("manifest must parse");
        assert_eq!(m.schema, 1);
        assert_eq!(m.server_version, "v1.2.3");
        assert_eq!(m.client_version, "v1.2.3");
        assert_eq!(m.version, "v1.2.3");
    }

    #[test]
    fn schema1_dual_fields_compare_the_client_version_only() {
        // A schema 1 manifest may carry the server release in `version` while
        // naming the client release in `client_version`. The update decision
        // must follow `client_version` (here: the running client), not the
        // much newer server release.
        let body = format!(
            r#"{{"schema":1,"version":"v9.9.9","server_version":"v9.9.9","client_version":"{ver}","targets":[]}}"#,
            ver = CLIENT_VERSION
        );
        let m = parse_manifest(body.as_bytes()).expect("dual-field schema 1 must parse");
        assert_eq!(m.server_version, "v9.9.9");
        assert_eq!(m.client_version, CLIENT_VERSION);
        assert!(
            !is_newer(&m.client_version, CLIENT_VERSION),
            "already running that client release: no update"
        );
        // Comparing the server release would have triggered an update.
        assert!(
            is_newer("v9.9.9", CLIENT_VERSION),
            "the server release is newer, so the client decision must not use it"
        );
    }

    #[test]
    fn schema1_accepts_an_empty_version_when_both_fields_are_present() {
        let body = r#"{"schema":1,"version":"","server_version":"v2.4.0","client_version":"v2.4.1","targets":[]}"#;
        let m = parse_manifest(body.as_bytes()).expect("empty version is fine with both fields");
        assert_eq!(m.server_version, "v2.4.0");
        assert_eq!(m.client_version, "v2.4.1");
    }

    #[test]
    fn schema1_falls_back_to_version_when_a_field_is_absent() {
        // Only `version` (legacy): both fields inherit it.
        let m = parse_manifest(MANIFEST_JSON.as_bytes()).unwrap();
        assert_eq!(m.client_version, "v1.2.3");
        assert_eq!(m.server_version, "v1.2.3");
        // Only `client_version`: the server falls back to `version`.
        let body = r#"{"schema":1,"version":"v2.0.0","client_version":"v2.0.1","targets":[]}"#;
        let m = parse_manifest(body.as_bytes()).unwrap();
        assert_eq!(m.client_version, "v2.0.1");
        assert_eq!(m.server_version, "v2.0.0");
        // Nothing at all: rejected.
        let err =
            parse_manifest(br#"{"schema":1,"targets":[]}"#).expect_err("a version is required");
        assert!(err.to_string().contains("no version"), "{err}");
    }

    #[test]
    fn schema2_manifest_reads_server_and_client_versions() {
        let m = parse_manifest(MANIFEST_JSON_V2.as_bytes()).expect("schema 2 must parse");
        assert_eq!(m.schema, 2);
        assert_eq!(m.server_version, "v2.4.0");
        assert_eq!(m.client_version, "v2.5.1");
        // Internally normalized to the client release.
        assert_eq!(m.version, "v2.5.1");
        let t = select_target(&m, "linux-x86_64").unwrap();
        assert_eq!(t.client.as_ref().unwrap().name, "c.tar.gz");
    }

    #[test]
    fn schema2_manifest_rejects_missing_versions() {
        let no_client =
            MANIFEST_JSON_V2.replace("\"client_version\": \"v2.5.1\"", "\"client_version\": \"\"");
        let err = parse_manifest(no_client.as_bytes()).expect_err("missing client_version");
        assert!(err.to_string().contains("no client_version"), "{err}");

        let no_server =
            MANIFEST_JSON_V2.replace("\"server_version\": \"v2.4.0\"", "\"server_version\": \"\"");
        let err = parse_manifest(no_server.as_bytes()).expect_err("missing server_version");
        assert!(err.to_string().contains("no server_version"), "{err}");
    }

    #[test]
    fn download_url_accepts_http_and_https() {
        let h = parse_download_url("http://127.0.0.1:8080/update/pierce-client.tar.gz")
            .expect("http download url");
        assert_eq!(h.scheme, UrlScheme::Http);
        assert_eq!(h.host, "127.0.0.1");
        assert_eq!(h.port, 8080);
        assert_eq!(h.target, "/update/pierce-client.tar.gz");

        let s = parse_download_url("https://example.test/a.tgz").expect("https download url");
        assert_eq!(s.scheme, UrlScheme::Https);
        assert_eq!(s.port, 443);
        assert_eq!(s.target, "/a.tgz");

        // Default ports follow the scheme.
        assert_eq!(
            parse_download_url("http://example.test/a.tgz")
                .unwrap()
                .port,
            80
        );
    }

    #[test]
    fn download_url_rejects_other_schemes_with_a_clear_error() {
        for url in [
            "ftp://example.test/a.tgz",
            "file:///tmp/a.tgz",
            "example.test/a",
        ] {
            let err = parse_download_url(url).expect_err("unsupported scheme");
            assert!(
                err.to_string().contains("http:// or https://"),
                "{url}: {err}"
            );
        }
    }

    #[test]
    fn manifest_url_stays_https_only() {
        let err = parse_https_url("http://127.0.0.1:8080/manifest.json")
            .expect_err("manifest must be https");
        assert!(err.to_string().contains("https://"), "{err}");
    }

    #[tokio::test]
    async fn fetch_manifest_rejects_http_without_touching_the_network() {
        let err = fetch_manifest("http://127.0.0.1:9/manifest.json", Duration::from_secs(1))
            .await
            .expect_err("http manifest must be rejected");
        assert!(err.to_string().contains("https://"), "{err}");
    }

    #[test]
    fn manifest_parses_and_selects_the_host_target() {
        let m = parse_manifest(MANIFEST_JSON.as_bytes()).expect("manifest must parse");
        assert_eq!(m.schema, 1);
        assert_eq!(m.version, "v1.2.3");
        assert_eq!(m.client_version, "v1.2.3");
        assert_eq!(m.url_base, "https://example.test/releases/download/v1.2.3");
        let t = select_target(&m, "linux-x86_64").expect("target present");
        assert_eq!(t.client.as_ref().unwrap().name, "c.tar.gz");
        assert_eq!(t.client.as_ref().unwrap().size, 3);
        assert_eq!(t.docker.as_ref().unwrap().tag, "v1.2.3");
        assert!(select_target(&m, "plan9-vax").is_none(), "unknown target");
        assert_eq!(target_id().split('-').count(), 2);
    }

    #[test]
    fn manifest_rejects_unknown_schema_and_missing_version() {
        let bad = MANIFEST_JSON.replace("\"schema\": 1", "\"schema\": 9");
        let err = parse_manifest(bad.as_bytes()).expect_err("schema 9 must be rejected");
        assert!(err.to_string().contains("schema 9"), "{err}");
        let nover = MANIFEST_JSON.replace("\"version\": \"v1.2.3\"", "\"version\": \"\"");
        let err = parse_manifest(nover.as_bytes()).expect_err("empty version must be rejected");
        assert!(err.to_string().contains("no version"), "{err}");
        assert!(parse_manifest(b"not json").is_err());
    }

    #[test]
    fn version_comparison_only_moves_forward() {
        assert!(is_newer("v1.2.3", "1.2.2"));
        assert!(is_newer("1.2.3", "1.2.2"));
        assert!(is_newer("v2.0.0", "1.99.99"));
        assert!(!is_newer("v1.2.3", "1.2.3"), "same version is not newer");
        assert!(
            !is_newer("v1.2.2", "1.2.3"),
            "an older release must not downgrade"
        );
        assert!(!is_newer("garbage", "1.2.3"), "unparseable never wins");
    }

    /// The update loop compares the manifest against [`CLIENT_VERSION`], so a
    /// release build that injects `PIERCE_CLIENT_VERSION` / legacy
    /// `PIERCE_VERSION` must not keep "upgrading" to the release it already
    /// runs (the v1.4.0 bug: `0.1.0` vs `v1.4.0` always looked newer).
    #[test]
    fn version_compares_against_the_injected_version() {
        match option_env!("PIERCE_CLIENT_VERSION") {
            Some(v) => assert_eq!(CLIENT_VERSION, v, "PIERCE_CLIENT_VERSION wins"),
            None => match option_env!("PIERCE_VERSION") {
                Some(v) => assert_eq!(CLIENT_VERSION, v, "legacy PIERCE_VERSION"),
                None => assert_eq!(CLIENT_VERSION, env!("CARGO_PKG_VERSION")),
            },
        }
        assert!(
            is_newer("v99.0.0", CLIENT_VERSION),
            "newer release still wins"
        );
        assert!(
            !is_newer(CLIENT_VERSION, CLIENT_VERSION),
            "never newer than itself"
        );
        let same = format!("v{}", CLIENT_VERSION.trim_start_matches('v'));
        assert!(
            !is_newer(&same, CLIENT_VERSION),
            "same tag with or without 'v'"
        );
        if is_newer(CLIENT_VERSION, "v0.0.1") {
            assert!(
                !is_newer("v0.0.1", CLIENT_VERSION),
                "an older release must not downgrade"
            );
        }
    }

    fn tar_entry(name: &str, body: &[u8]) -> Vec<u8> {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..108].copy_from_slice(b"0000755\0");
        let size = format!("{:011o}\0", body.len());
        h[124..136].copy_from_slice(size.as_bytes());
        h[156] = b'0';
        for b in h[148..156].iter_mut() {
            *b = b' ';
        }
        let sum: u32 = h.iter().map(|&b| b as u32).sum();
        let cs = format!("{:06o}\0 ", sum);
        h[148..156].copy_from_slice(cs.as_bytes());
        let mut out = h.to_vec();
        out.extend_from_slice(body);
        let pad = (512 - body.len() % 512) % 512;
        out.extend(std::iter::repeat(0u8).take(pad));
        out
    }

    fn tar_gz(name: &str, body: &[u8]) -> Vec<u8> {
        let mut t = tar_entry("README.md", b"not the binary");
        t.extend(tar_entry(name, body));
        t.extend(std::iter::repeat(0u8).take(1024));
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        use std::io::Write;
        enc.write_all(&t).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn archive_extracts_the_client_binary_and_rejects_a_bad_sha() {
        let archive = tar_gz("./pierce-client", b"#!/bin/sh\necho v2\n");
        let body = extract_binary(&archive, "pierce-client").expect("binary found");
        assert_eq!(body, b"#!/bin/sh\necho v2\n");
        assert!(extract_binary(&archive, "pierced").is_err(), "other name");
        verify_sha256(&archive, &sha256_hex(&archive)).expect("matching digest");

        let dir = std::env::temp_dir().join(format!("pierce-sha-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("pierce-client");
        std::fs::write(&exe, b"old").unwrap();
        let mut art = ManifestArtifact {
            name: "c.tar.gz".into(),
            sha256: "11".repeat(32),
            size: archive.len() as u64,
        };
        let err = apply_archive(&exe, &archive, &art, 1).expect_err("sha mismatch must fail");
        assert!(err.to_string().contains("sha256 mismatch"), "{err}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"old", "file untouched");
        assert!(!dir.join("pierce-client.bak0").exists());
        art.sha256 = sha256_hex(&archive);
        apply_archive(&exe, &archive, &art, 1).expect("good archive installs");
        assert_eq!(std::fs::read(&exe).unwrap(), b"#!/bin/sh\necho v2\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replacement_is_atomic_and_rollback_restores_the_previous_binary() {
        let dir = std::env::temp_dir().join(format!("pierce-atomic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("pierce-client");
        std::fs::write(&exe, b"v1").unwrap();

        replace_binary(&exe, b"v2", 2).expect("first replace");
        assert_eq!(std::fs::read(&exe).unwrap(), b"v2");
        assert_eq!(
            std::fs::read(dir.join("pierce-client.bak0")).unwrap(),
            b"v1"
        );
        assert!(!dir.join(".pierce-client.update.tmp").exists());

        replace_binary(&exe, b"v3", 2).expect("second replace");
        assert_eq!(std::fs::read(&exe).unwrap(), b"v3");
        assert_eq!(
            std::fs::read(dir.join("pierce-client.bak0")).unwrap(),
            b"v2"
        );
        assert_eq!(
            std::fs::read(dir.join("pierce-client.bak1")).unwrap(),
            b"v1"
        );
        assert!(
            !dir.join("pierce-client.bak2").exists(),
            "only 2 backups kept"
        );

        rollback_binary(&exe).expect("rollback");
        assert_eq!(
            std::fs::read(&exe).unwrap(),
            b"v2",
            "previous binary restored"
        );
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

        st.set_state(UpdateState::Checking);
        assert!(
            st.last_updated_at.is_none(),
            "in-flight states are not a result"
        );
        st.latest_version = Some("v9.9.9".into());
        st.set_state(UpdateState::Updating);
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

    fn directive(version: &str) -> ClientUpdateDirective {
        ClientUpdateDirective {
            version: version.into(),
            url: format!("https://example.test/{version}.tar.gz"),
            sha256: "ab".repeat(32),
            size: 1024,
            timeout_sec: 0,
        }
    }

    #[test]
    fn one_install_at_a_time_and_the_last_target_wins() {
        let q = DirectiveQueue::new();
        assert!(!q.is_busy());

        // Idle queue: the caller starts the worker.
        assert!(q.submit(directive("v2.0.0")));
        assert!(!q.is_busy(), "submitting does not start anything");
        assert_eq!(q.target().as_deref(), Some("v2.0.0"));

        // The worker takes it: the slot is now busy.
        let taken = q.next().expect("worker picks it up");
        assert_eq!(taken.version, "v2.0.0");
        assert!(q.is_busy());

        // Same version while it installs: idempotent, nothing queued.
        assert!(!q.submit(directive("v2.0.0")));
        assert_eq!(q.target().as_deref(), Some("v2.0.0"));
        assert_eq!(q.next(), None, "no second identical run");

        // A newer order only overrides the target, never runs concurrently.
        assert!(!q.submit(directive("v2.1.0")));
        assert_eq!(
            q.target().as_deref(),
            Some("v2.0.0"),
            "still the running one"
        );
        assert!(q.is_busy());

        // When the running install releases, the overridden target runs.
        q.finished();
        assert!(!q.is_busy());
        let next = q.next().expect("the overridden target runs next");
        assert_eq!(next.version, "v2.1.0");
        q.finished();
        assert_eq!(q.next(), None);
        assert!(!q.is_busy());
    }

    #[test]
    fn the_self_check_cannot_run_alongside_a_directive() {
        let q = DirectiveQueue::new();
        assert!(q.begin_self_check(), "idle: the periodic check may run");
        assert!(!q.begin_self_check(), "and not twice at the same time");
        assert!(!q.submit(directive("v3.0.0")), "a push waits for the check");
        q.end_self_check();

        // The queued directive now wins over the next self-check tick.
        assert!(!q.begin_self_check(), "queued directive takes priority");
        let d = q.next().expect("directive runs");
        assert_eq!(d.version, "v3.0.0");
        assert!(!q.begin_self_check(), "still busy while installing");
        q.finished();
        assert!(q.begin_self_check(), "free again afterwards");
        q.end_self_check();
    }

    fn temp_cfg(tag: &str) -> (PathBuf, PathBuf) {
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

    #[test]
    fn supervised_handoff_writes_a_pending_marker() {
        let (dir, cfg) = temp_cfg("pending");
        let r = UpdateRunner::new(
            Arc::new(RwLock::new(UpdateStatus::default())),
            cfg.clone(),
            dir.join("pierce-client"),
            Vec::new(),
            CancellationToken::new(),
        );
        r.status.write().unwrap().latest_version = Some("v9.9.9".into());
        let m = write_pending_handoff(&r).expect("write pending marker");
        assert_eq!(m.state, MARKER_PENDING);
        assert_eq!(m.from_version, CLIENT_VERSION);
        assert_eq!(m.to_version, "v9.9.9");
        assert!(m.backup.ends_with("pierce-client.bak0"), "{}", m.backup);
        let on_disk = read_marker(&marker_path(&cfg)).expect("marker on disk");
        assert_eq!(on_disk, m);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(marker_path(&cfg))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "marker must be private");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finish_mode_picks_the_launcher_only_when_supervised() {
        assert_eq!(EXIT_RESTART_FOR_UPDATE, 76);
        assert_eq!(finish_mode(true), FinishMode::ExitForLauncher);
        assert_eq!(finish_mode(false), FinishMode::SpawnReplacement);
        assert!(supervised_from(Some("1")));
        assert!(supervised_from(Some(" 1 ")));
        assert!(!supervised_from(Some("0")));
        assert!(!supervised_from(Some("")));
        assert!(!supervised_from(None));
    }

    #[tokio::test]
    async fn supervised_finish_writes_the_marker_and_reports_exit_76() {
        let (dir, cfg) = temp_cfg("supervised");
        let exe = dir.join("pierce-client");
        std::fs::write(&exe, b"#!/bin/sh\nexit 0\n").unwrap();
        let r = UpdateRunner::new(
            Arc::new(RwLock::new(UpdateStatus::default())),
            cfg.clone(),
            exe,
            Vec::new(),
            CancellationToken::new(),
        );
        r.status.write().unwrap().latest_version = Some("v9.9.9".into());
        let out = finish_update_with(&r, true)
            .await
            .expect("supervised finish");
        match out {
            UpdateHandoff::ExitForLauncher(m) => {
                assert_eq!(m.state, MARKER_PENDING);
                assert_eq!(m.to_version, "v9.9.9");
                let on_disk = read_marker(&marker_path(&cfg)).expect("marker written");
                assert_eq!(on_disk, m);
            }
            UpdateHandoff::Restarted(_) => panic!("supervised mode must exit 76, not spawn"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unsupervised_finish_falls_back_to_spawning_the_replacement() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, cfg) = temp_cfg("fallback");
        let exe = dir.join("pierce-client");
        let started = dir.join("started");
        let body = format!(
            "#!/bin/sh\necho up > '{}'\nexec sleep 7\n",
            started.display()
        );
        std::fs::write(&exe, &body).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let r = UpdateRunner::new(
            Arc::new(RwLock::new(UpdateStatus::default())),
            cfg.clone(),
            exe,
            Vec::new(),
            CancellationToken::new(),
        );
        let out = finish_update_with(&r, false)
            .await
            .expect("fallback finish");
        match out {
            UpdateHandoff::Restarted(true) => {
                assert!(started.exists(), "replacement process must have started");
                assert_eq!(r.status.read().unwrap().state, UpdateState::Updated);
            }
            UpdateHandoff::Restarted(false) => panic!("replacement died during the grace period"),
            UpdateHandoff::ExitForLauncher(_) => {
                panic!("unsupervised must not use the launcher path")
            }
        }
        assert!(
            !marker_path(&cfg).exists(),
            "unsupervised path must not write the launcher marker"
        );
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

        // Rolled back: status records rolled_back + last_error + skipped.
        write_marker(&path, &mk(MARKER_ROLLED_BACK, "health check failed")).unwrap();
        assert!(!resolve_update_marker(&cfg));
        assert!(!path.exists());
        let st = load_status(&cfg).expect("status persisted");
        assert_eq!(st.state, UpdateState::RolledBack);
        assert_eq!(st.last_error.as_deref(), Some("health check failed"));
        assert_eq!(st.skipped_version.as_deref(), Some("v2.0.0"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn directive_version_gating_only_moves_forward() {
        // The gate the data plane uses before queueing a directive.
        assert!(
            !is_newer(&format!("v{CLIENT_VERSION}"), CLIENT_VERSION),
            "same version"
        );
        assert!(
            !is_newer("v0.0.1", CLIENT_VERSION),
            "an older release never installs"
        );
        assert!(is_newer("v99.0.0", CLIENT_VERSION), "a newer release does");
    }
}
