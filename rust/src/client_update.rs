//! Server-driven updates for `pierce-client`.
//!
//! The client no longer polls a release manifest on its own. A `CONFIG` frame
//! carries a `clients[].update` directive from the control plane; the client
//! downloads that archive (plain `http://` or `https://`), verifies `sha256`
//! (and optional `size`) and the package `manifest.json`, atomically replaces
//! its own executable, then restarts in place. Nothing here touches the data
//! plane: the directive worker runs as an independent background task.
//!
//! Archive integrity never depends on the transport: downloaded bytes are
//! always checked against the directive `sha256` before the binary is replaced.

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
use tokio::sync::Notify;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;

use crate::proto::ClientUpdateDirective;
use crate::CLIENT_VERSION;

/// How long the freshly spawned replacement process gets to prove it started
/// before the current process treats the restart as failed.
const RESTART_GRACE: Duration = Duration::from_secs(5);
/// Upper bound on a downloaded release archive.
const MAX_ARCHIVE: u64 = 512 * 1024 * 1024;
/// Upper bound on a locally uploaded release archive.
pub const MAX_UPLOAD: u64 = 256 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Manifest
// ---------------------------------------------------------------------------

/// `manifest.json` inside a release archive (package contract shared with the
/// console uploader).
#[derive(Debug, Clone, Deserialize)]
pub struct PackageManifest {
    #[serde(default)]
    pub package: String,
    pub kind: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub files: Vec<String>,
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

/// Target platform id, e.g. `linux-x86_64`. `None` when this build's triple
/// has no manifest id (the package `target` check is then skipped).
pub fn local_target_id() -> Option<String> {
    // Must match Go `localTriples` (go/internal/updater/local.go).
    let id = if cfg!(target_os = "linux") {
        if cfg!(target_arch = "x86_64") {
            "linux-x86_64"
        } else if cfg!(target_arch = "aarch64") {
            "linux-aarch64"
        } else if cfg!(target_arch = "x86") {
            "linux-i686"
        } else if cfg!(target_arch = "arm") {
            "linux-armv7"
        } else {
            return None;
        }
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "x86_64") {
            "darwin-x86_64"
        } else if cfg!(target_arch = "aarch64") {
            "darwin-aarch64"
        } else {
            return None;
        }
    } else if cfg!(target_os = "windows") {
        if cfg!(target_arch = "x86_64") {
            "windows-x86_64"
        } else if cfg!(target_arch = "aarch64") {
            "windows-aarch64"
        } else {
            return None;
        }
    } else {
        return None;
    };
    Some(id.to_string())
}

/// Target platform id with a stable fallback.
pub fn target_id() -> String {
    local_target_id().unwrap_or_else(|| "unknown-unknown".to_string())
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

/// Download a release archive to memory (`http://` or `https://`). The bytes
/// are always verified against the directive `sha256` before installation, so
/// integrity does not depend on the transport.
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

/// One pass over a tar archive: the first `manifest.json` and the first
/// requested executable (any directory prefix; basename match).
struct TarScan {
    manifest: Option<Vec<u8>>,
    binary: Option<Vec<u8>>,
}

fn scan_tar_gz(tar_gz: &[u8], wanted: &str) -> Result<TarScan> {
    let raw = decompress_archive(tar_gz)?;
    let mut rd = Cursor::new(raw.as_slice());
    let mut buf = [0u8; 512];
    let mut pending_long: Option<String> = None;
    let mut manifest = None;
    let mut binary = None;
    loop {
        match rd.read_exact(&mut buf) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e).context("tar header truncated"),
        }
        if buf.iter().all(|&b| b == 0) {
            break;
        }
        let name = tar_string(&buf[0..100]);
        let typeflag = buf[156] as char;
        let size = tar_octal(&buf[124..136])?;
        if size > raw.len() as u64 {
            bail!("tar entry size {size} exceeds the archive");
        }

        if typeflag == 'L' {
            // GNU long name: the body is the real name of the next entry.
            let mut body = vec![0u8; size as usize];
            rd.read_exact(&mut body)
                .context("tar long name truncated")?;
            pending_long = Some(
                String::from_utf8_lossy(&body)
                    .trim_end_matches('\0')
                    .to_string(),
            );
            let skip = ((size + 511) / 512) * 512 - size;
            std::io::copy(&mut rd.by_ref().take(skip), &mut std::io::sink())
                .context("skip tar long name padding")?;
            continue;
        }

        // A ustar long name may be split across the prefix field.
        let full = if let Some(long) = pending_long.take() {
            long
        } else {
            let prefix = tar_string(&buf[345..500]);
            if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            }
        };
        let basename = Path::new(&full)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let regular = typeflag == '0' || typeflag == '\0';
        if regular && basename == "manifest.json" && manifest.is_none() {
            let mut body = vec![0u8; size as usize];
            rd.read_exact(&mut body)
                .context("manifest.json truncated")?;
            skip_padding(&mut rd, size)?;
            manifest = Some(body);
            continue;
        }
        if regular && basename == wanted && binary.is_none() {
            let mut body = vec![0u8; size as usize];
            rd.read_exact(&mut body).context("tar body truncated")?;
            skip_padding(&mut rd, size)?;
            binary = Some(body);
            continue;
        }
        // Skip this entry's body (rounded up to 512).
        let skip = ((size + 511) / 512) * 512;
        std::io::copy(&mut rd.by_ref().take(skip), &mut std::io::sink())
            .context("skip tar entry")?;
    }
    Ok(TarScan { manifest, binary })
}

/// Extract the `pierce-client` executable from a `.tar.gz` archive.
///
/// Only regular-file entries are considered; the match is on the basename so
/// both `pierce-client` and `./pierce-client` work.
pub fn extract_binary(tar_gz: &[u8], wanted: &str) -> Result<Vec<u8>> {
    scan_tar_gz(tar_gz, wanted)?
        .binary
        .ok_or_else(|| anyhow!("binary {wanted} not found in archive"))
}

/// Enforce the package contract before any install:
/// `manifest.json` exists, `kind == "client"`, the archive contains
/// `pierce-client`, and `target` (when present) matches this build.
pub fn validate_client_package(tar_gz: &[u8]) -> Result<PackageManifest> {
    inspect_client_package(tar_gz).map(|(m, _)| m)
}

/// Errors surfaced by the local upload endpoint, mirroring the console
/// upload contract (code + message).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadError {
    BadPackage(String),
    WrongPackageKind(String),
    WrongTarget(String),
    VersionNotNewer(String),
}

impl UploadError {
    pub fn code(&self) -> &'static str {
        match self {
            UploadError::BadPackage(_) => "bad_package",
            UploadError::WrongPackageKind(_) => "wrong_package_kind",
            UploadError::WrongTarget(_) => "wrong_target",
            UploadError::VersionNotNewer(_) => "version_not_newer",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            UploadError::BadPackage(m) => m,
            UploadError::WrongPackageKind(m) => m,
            UploadError::WrongTarget(m) => m,
            UploadError::VersionNotNewer(m) => m,
        }
    }
}

/// Validate a locally uploaded package and extract its client binary.
///
/// Accepts `tar.gz` / `tgz` (plain `tar` also works); `zip` is rejected with
/// the same `bad_package` code as a non-unpackable archive.
pub fn validate_upload_package(
    archive: &[u8],
    filename: &str,
) -> Result<(PackageManifest, Vec<u8>), UploadError> {
    let name = filename.trim().to_ascii_lowercase();
    if name.ends_with(".zip") || archive.starts_with(&[b'P', b'K', 0x03, 0x04]) {
        return Err(UploadError::BadPackage(
            "不支持 zip 包，请上传 tar.gz / tgz".to_string(),
        ));
    }
    let scan = scan_tar_gz(archive, "pierce-client")
        .map_err(|e| UploadError::BadPackage(format!("无法解压更新包: {e}")))?;
    let raw = scan
        .manifest
        .ok_or_else(|| UploadError::BadPackage("安装包缺少 manifest.json".to_string()))?;
    let manifest: PackageManifest = serde_json::from_slice(&raw)
        .map_err(|_| UploadError::BadPackage("安装包缺少 manifest.json 或格式无效".to_string()))?;
    let kind = manifest.kind.trim();
    if kind != "client" {
        return Err(UploadError::WrongPackageKind(
            "这是 server 包，不能用于更新客户端".to_string(),
        ));
    }
    let binary = scan
        .binary
        .ok_or_else(|| UploadError::BadPackage("安装包里没有 pierce-client".to_string()))?;
    let target = manifest.target.trim();
    if !target.is_empty() {
        if let Some(local) = local_target_id() {
            if target != local {
                return Err(UploadError::WrongTarget(format!(
                    "包 target {target} 与本机 target {local} 不符"
                )));
            }
        }
    }
    let version = manifest.version.trim();
    if version.is_empty() || !is_newer(version, CLIENT_VERSION) {
        return Err(UploadError::VersionNotNewer(format!(
            "更新包版本 {version:?} 不是合法的 vX.Y.Z 或不比当前版本 {CLIENT_VERSION} 新"
        )));
    }
    Ok((manifest, binary))
}

/// Outcome of a successful local upload install.
#[derive(Debug, Clone)]
pub struct LocalInstallOutcome {
    pub version: String,
    pub target: String,
    pub sha256: String,
    pub size: u64,
    pub restarting: bool,
    pub exit_for_launcher: bool,
}

/// Install an archive uploaded through the local WebUI: validate, replace,
/// then hand off to the launcher or spawn the replacement.
pub async fn install_local_archive(
    runner: &Arc<UpdateRunner>,
    archive: &[u8],
    filename: &str,
    kick: &Arc<Notify>,
) -> Result<LocalInstallOutcome, UploadError> {
    let result = install_local_archive_inner(runner, archive, filename, kick).await;
    if let Err(e) = &result {
        record_update_failure(runner, None, e.message());
    }
    result
}

async fn install_local_archive_inner(
    runner: &Arc<UpdateRunner>,
    archive: &[u8],
    filename: &str,
    kick: &Arc<Notify>,
) -> Result<LocalInstallOutcome, UploadError> {
    let (manifest, binary) = validate_upload_package(archive, filename)?;
    if !exe_dir_writable(&runner.exe) {
        return Err(UploadError::BadPackage(
            "二进制目录不可写，无法执行本地更新".to_string(),
        ));
    }
    runner.with_status(|s| {
        s.latest_version = Some(manifest.version.clone());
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

    let keep = keep_backups_of(runner);
    replace_binary(&runner.exe, &binary, keep)
        .map_err(|e| UploadError::BadPackage(format!("替换二进制失败: {e}")))?;
    tracing::info!(version = %manifest.version, "local upload binary replaced");

    match finish_update_with(runner, is_supervised()).await {
        Ok(UpdateHandoff::ExitForLauncher(_)) => Ok(LocalInstallOutcome {
            version: manifest.version.clone(),
            target: manifest.target.clone(),
            sha256: sha256_hex(archive),
            size: archive.len() as u64,
            restarting: true,
            exit_for_launcher: true,
        }),
        Ok(UpdateHandoff::Restarted(alive)) => {
            if alive {
                Ok(LocalInstallOutcome {
                    version: manifest.version.clone(),
                    target: manifest.target.clone(),
                    sha256: sha256_hex(archive),
                    size: archive.len() as u64,
                    restarting: true,
                    exit_for_launcher: false,
                })
            } else {
                let err = format!("{} 安装后未正常启动", manifest.version);
                if let Err(e) = rollback_binary(&runner.exe) {
                    tracing::error!(error = %format!("{e:#}"), "rollback failed");
                }
                Err(UploadError::BadPackage(err))
            }
        }
        Err(e) => {
            let err = format!("{e:#}");
            if let Err(rb) = rollback_binary(&runner.exe) {
                tracing::error!(error = %format!("{rb:#}"), "rollback failed");
            }
            Err(UploadError::BadPackage(err))
        }
    }
}

fn inspect_client_package(tar_gz: &[u8]) -> Result<(PackageManifest, Vec<u8>)> {
    let scan = scan_tar_gz(tar_gz, "pierce-client")?;
    let raw = scan
        .manifest
        .ok_or_else(|| anyhow!("安装包缺少 manifest.json"))?;
    let manifest: PackageManifest =
        serde_json::from_slice(&raw).context("安装包缺少 manifest.json")?;
    let kind = manifest.kind.trim();
    if kind != "client" {
        if kind == "server" {
            bail!("这是 server 包，不能更新客户端");
        }
        bail!("包类型是 {kind:?}，不能更新客户端");
    }
    let binary = scan
        .binary
        .ok_or_else(|| anyhow!("安装包里没有 pierce-client"))?;
    let target = manifest.target.trim();
    if !target.is_empty() {
        if let Some(local) = local_target_id() {
            if target != local {
                bail!("包 target {target} 与本机 target {local} 不符");
            }
        }
    }
    Ok((manifest, binary))
}

/// Tar entry bodies are padded to a 512-byte boundary.
fn skip_padding(rd: &mut Cursor<&[u8]>, size: u64) -> Result<()> {
    let pad = ((size + 511) / 512) * 512 - size;
    std::io::copy(&mut rd.take(pad), &mut std::io::sink()).context("skip tar padding")?;
    Ok(())
}

fn gzip_decompress(data: &[u8]) -> Result<Vec<u8>> {
    let mut dec = flate2::read::GzDecoder::new(Cursor::new(data));
    let mut out = Vec::new();
    dec.read_to_end(&mut out)
        .context("gunzip release archive")?;
    Ok(out)
}

/// Decompress a release archive: gzip (`tar.gz` / `tgz`) or plain `tar`.
fn decompress_archive(data: &[u8]) -> Result<Vec<u8>> {
    if data.starts_with(&[0x1f, 0x8b]) {
        gzip_decompress(data)
    } else {
        Ok(data.to_vec())
    }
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
/// so a hand-written `./pierce-client` deployment still updates through the
/// same server-directed path.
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
        record_update_success(runner);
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

/// Parse a release download URL (`http://` or `https://`).
fn parse_url(url: &str) -> Result<ParsedUrl> {
    let (scheme, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (UrlScheme::Https, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (UrlScheme::Http, rest)
    } else {
        bail!("update download url must use http:// or https://");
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

/// Archive download URL: `http://` or `https://`.
pub fn parse_download_url(url: &str) -> Result<ParsedUrl> {
    parse_url(url)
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

/// Archive download: `http://` or `https://`.
async fn fetch_download(url: &str, timeout: Duration) -> Result<Vec<u8>> {
    fetch_url(parse_download_url(url)?, timeout).await
}

// ---------------------------------------------------------------------------
// One update pass
// ---------------------------------------------------------------------------

/// Verify, validate and atomically install a release archive. Used by the
/// offline update drill (the live path installs through `install_directive`).
pub fn apply_archive(
    exe: &Path,
    archive: &[u8],
    artifact: &ManifestArtifact,
    keep_backups: usize,
) -> Result<()> {
    verify_sha256(archive, &artifact.sha256)?;
    let (_, bin) = inspect_client_package(archive)?;
    replace_binary(exe, &bin, keep_backups)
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
        record_update_success(runner);
    }
    Ok(alive)
}

/// Roll the binary back to the previous version (used after a failed restart).
pub fn rollback(runner: &UpdateRunner) -> Result<()> {
    rollback_binary(&runner.exe)?;
    runner.set(UpdateState::RolledBack, None);
    tracing::warn!("update rolled back");
    Ok(())
}

// ---------------------------------------------------------------------------
// Server-driven directives
// ---------------------------------------------------------------------------

/// Serialises the server-pushed update directives.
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

    /// True while a directive install is running.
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
/// A failed push stays retryable from the console: the error is reported and
/// the same version may be pushed again later.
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
        record_update_failure(runner, Some(&d.version), &text);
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
    // Hard guarantee: never extract or replace from a package that is not a
    // client package for this target. The exact reason travels through the
    // existing failure report (STATS `update.error`).
    let (_, bin) = inspect_client_package(&data)?;
    if !exe_dir_writable(&runner.exe) {
        bail!("binary directory is not writable; skipping the update");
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
            // Serialize with a local upload install; a queued directive waits
            // rather than touching the binary concurrently.
            let guard = runner.install_lock.clone().lock_owned().await;
            // The error is already reported through the shared status.
            let _ = apply_directive(&runner, &d, &kick).await;
            drop(guard);
            queue.finished();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// The directive gate compares the pushed version against
    /// [`CLIENT_VERSION`], so a release build that injects
    /// `PIERCE_CLIENT_VERSION` / legacy `PIERCE_VERSION` must not keep
    /// "upgrading" to the release it already runs.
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
        gzip(&t)
    }

    fn gzip(tar: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        use std::io::Write;
        enc.write_all(tar).unwrap();
        enc.finish().unwrap()
    }

    fn tar_package(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut t = Vec::new();
        for (name, body) in entries {
            t.extend(tar_entry(name, body));
        }
        t.extend(std::iter::repeat(0u8).take(1024));
        gzip(&t)
    }

    fn package_manifest_version(
        kind: &str,
        target: &str,
        version: &str,
        files: &[&str],
    ) -> Vec<u8> {
        serde_json::json!({
            "package": "pierce",
            "kind": kind,
            "version": version,
            "target": target,
            "files": files,
        })
        .to_string()
        .into_bytes()
    }

    fn package_manifest(kind: &str, target: &str, files: &[&str]) -> Vec<u8> {
        package_manifest_version(kind, target, "v9.9.9", files)
    }

    fn client_package(kind: &str, target: &str, binary: &[u8]) -> Vec<u8> {
        let manifest = package_manifest(kind, target, &["pierce-client"]);
        tar_package(&[
            ("manifest.json", manifest.as_slice()),
            ("./pierce-client", binary),
        ])
    }

    fn install_error_keeps_the_old_binary(tag: &str, archive: &[u8], expected: &str) {
        let dir = std::env::temp_dir().join(format!("pierce-pkg-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("pierce-client");
        std::fs::write(&exe, b"old-binary").unwrap();
        let art = ManifestArtifact {
            name: "c.tar.gz".into(),
            sha256: sha256_hex(archive),
            size: archive.len() as u64,
        };
        let err = apply_archive(&exe, archive, &art, 1).expect_err("package must be rejected");
        let text = format!("{err:#}");
        assert!(
            text.contains(expected),
            "expected {expected:?}, got: {text}"
        );
        assert_eq!(
            std::fs::read(&exe).unwrap(),
            b"old-binary",
            "validation failure must not replace the binary"
        );
        assert!(
            !dir.join("pierce-client.bak0").exists(),
            "validation failure must not rotate a backup"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_upload_accepts_a_valid_client_package() {
        let archive = client_package("client", &target_id(), b"#!/bin/sh\necho v9\n");
        let (manifest, binary) =
            validate_upload_package(&archive, "pierce-client-v9.9.9.tar.gz").expect("valid upload");
        assert_eq!(manifest.kind, "client");
        assert_eq!(manifest.version, "v9.9.9");
        assert_eq!(binary, b"#!/bin/sh\necho v9\n");
    }

    #[test]
    fn local_upload_rejects_a_server_package() {
        let archive = client_package("server", &target_id(), b"#!/bin/sh\n");
        let err = validate_upload_package(&archive, "x.tar.gz").expect_err("server package");
        assert_eq!(err.code(), "wrong_package_kind");
        assert!(err.message().contains("server 包"), "{err:?}");
    }

    #[test]
    fn local_upload_rejects_a_package_without_the_client_binary() {
        let manifest = package_manifest("client", &target_id(), &["pierce-client"]);
        let archive = tar_package(&[("manifest.json", manifest.as_slice())]);
        let err = validate_upload_package(&archive, "x.tar.gz").expect_err("missing binary");
        assert_eq!(err.code(), "bad_package");
        assert!(err.message().contains("没有 pierce-client"), "{err:?}");
    }

    #[test]
    fn local_upload_rejects_a_wrong_target() {
        let local = local_target_id().expect("this test host has a target id");
        let archive = client_package("client", "not-a-real-target", b"#!/bin/sh\n");
        let err = validate_upload_package(&archive, "x.tar.gz").expect_err("wrong target");
        assert_eq!(err.code(), "wrong_target");
        assert!(err.message().contains("not-a-real-target"), "{err:?}");
        assert!(err.message().contains(&local), "{err:?}");
    }

    #[test]
    fn local_upload_rejects_zip_with_a_clear_hint() {
        let err = validate_upload_package(b"PK\x03\x04not-a-tar", "release.zip")
            .expect_err("zip is unsupported");
        assert_eq!(err.code(), "bad_package");
        assert!(err.message().contains("tar.gz"), "{err:?}");
    }

    #[test]
    fn local_upload_rejects_a_non_newer_version() {
        let manifest =
            package_manifest_version("client", &target_id(), CLIENT_VERSION, &["pierce-client"]);
        let archive = tar_package(&[
            ("manifest.json", manifest.as_slice()),
            ("pierce-client", b"#!/bin/sh\n"),
        ]);
        let err = validate_upload_package(&archive, "x.tar.gz").expect_err("old version");
        assert_eq!(err.code(), "version_not_newer");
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
        // apply_archive enforces the package manifest; the raw extract above
        // does not.
        let normal = client_package("client", &target_id(), b"#!/bin/sh\necho v2\n");
        let art = ManifestArtifact {
            name: "c.tar.gz".into(),
            sha256: sha256_hex(&normal),
            size: normal.len() as u64,
        };
        apply_archive(&exe, &normal, &art, 1).expect("good package installs");
        assert_eq!(std::fs::read(&exe).unwrap(), b"#!/bin/sh\necho v2\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn package_without_manifest_is_rejected_without_replacing_the_binary() {
        let archive = tar_package(&[("./pierce-client", b"#!/bin/sh\necho evil\n")]);
        install_error_keeps_the_old_binary("nomanifest", &archive, "安装包缺少 manifest.json");
    }

    #[test]
    fn server_package_cannot_update_the_client() {
        let archive = client_package("server", &target_id(), b"#!/bin/sh\necho evil\n");
        install_error_keeps_the_old_binary(
            "serverkind",
            &archive,
            "这是 server 包，不能更新客户端",
        );
    }

    #[test]
    fn client_package_without_the_client_binary_is_rejected() {
        let manifest = package_manifest("client", &target_id(), &["pierce-client"]);
        let archive = tar_package(&[("manifest.json", manifest.as_slice())]);
        install_error_keeps_the_old_binary("nobinary", &archive, "安装包里没有 pierce-client");
    }

    #[test]
    fn client_package_for_another_target_is_rejected() {
        let local = local_target_id().expect("this test host has a manifest target id");
        let archive = client_package("client", "not-a-real-target", b"#!/bin/sh\necho evil\n");
        install_error_keeps_the_old_binary(
            "target",
            &archive,
            &format!("包 target not-a-real-target 与本机 target {local} 不符"),
        );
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
        let st = load_status(&cfg).expect("success recorded before hand-off");
        assert_eq!(st.state, UpdateState::Updated);
        assert_eq!(st.version.as_deref(), Some("v9.9.9"));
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

        // Rolled back: status records rolled_back + last_error.
        write_marker(&path, &mk(MARKER_ROLLED_BACK, "health check failed")).unwrap();
        assert!(!resolve_update_marker(&cfg));
        assert!(!path.exists());
        let st = load_status(&cfg).expect("status persisted");
        assert_eq!(st.state, UpdateState::RolledBack);
        assert_eq!(st.last_error.as_deref(), Some("health check failed"));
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
