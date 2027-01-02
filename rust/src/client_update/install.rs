//! Archive validation, atomic binary replacement, supervision hand-off and
//! server-pushed update directives.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};

use crate::proto::ClientUpdateDirective;

use super::download::{download, verify_sha256};
use super::manifest::{local_target_id, ManifestArtifact, PackageManifest};
use super::state::{
    marker_path, now_unix, record_update_failure, record_update_success, write_marker,
    SharedUpdateStatus, UpdateMarker, UpdateRunner, UpdateState, MARKER_PENDING,
};
use crate::CLIENT_VERSION;

/// How long the freshly spawned replacement process gets to prove it started
/// before the current process treats the restart as failed.
const RESTART_GRACE: Duration = Duration::from_secs(5);

/// Exit code a supervised client uses to say "the binary was replaced, restart
/// me now". `pierce-client-init` treats it as an immediate restart (no crash
/// count, no backoff) — the same contract `pierced` has with `pierce-init`.
pub const EXIT_RESTART_FOR_UPDATE: i32 = 76;

/// Environment variable `pierce-client-init` sets on the child it supervises.
/// Without it the client keeps its legacy "spawn the replacement myself" path,
/// so a hand-written `./pierce-client` deployment still updates through the
/// same server-directed path.
pub const SUPERVISED_ENV: &str = "PIERCE_SUPERVISED";

/// One pass over a tar archive: the first `manifest.json` and the first
/// requested executable (any directory prefix; basename match).
pub(super) struct TarScan {
    pub(super) manifest: Option<Vec<u8>>,
    pub(super) binary: Option<Vec<u8>>,
}

pub(super) fn scan_tar_gz(tar_gz: &[u8], wanted: &str) -> Result<TarScan> {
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

/// Last non-empty stderr lines from a spawned replacement, capped at 3 lines.
type StderrTail = Arc<Mutex<VecDeque<String>>>;

fn tee_stderr<R: Read + Send + 'static>(stderr: R, tail: StderrTail) {
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let out = std::io::stderr();
                let mut out = out.lock();
                let _ = out.write_all(&buf);
                let _ = out.flush();
                drop(out);
                let text = String::from_utf8_lossy(&buf).trim().to_string();
                if text.is_empty() {
                    continue;
                }
                let text = if text.chars().count() > 512 {
                    let start = text.chars().count() - 512;
                    text.chars().skip(start).collect()
                } else {
                    text
                };
                if let Ok(mut lines) = tail.lock() {
                    lines.push_back(text);
                    while lines.len() > 3 {
                        let _ = lines.pop_front();
                    }
                }
            }
        }
    }
}

fn stderr_summary(tail: &StderrTail) -> Option<String> {
    let line = tail.lock().ok()?.back().cloned()?;
    Some(line)
}

/// Spawn the replacement process and wait for it to prove it started.
/// Returns `(alive, last_non_empty_stderr_line)`.
async fn spawn_replacement_detailed(runner: &UpdateRunner) -> Result<(bool, Option<String>)> {
    runner.shutdown.cancel();
    // Give the WebUI and the client run a moment to release their sockets.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let tail: StderrTail = Arc::new(Mutex::new(VecDeque::new()));
    let mut cmd = Command::new(&runner.exe);
    cmd.args(&runner.args)
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawn replacement {}", runner.exe.display()))?;
    if let Some(stderr) = child.stderr.take() {
        let tail = tail.clone();
        std::thread::spawn(move || tee_stderr(stderr, tail));
    }
    // Poll until the grace period elapses or the child exits.
    let deadline = std::time::Instant::now() + RESTART_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(_status)) => {
                // The stderr pipe reaches EOF when the child exits; give the
                // tee thread a beat to publish its last line.
                tokio::time::sleep(Duration::from_millis(30)).await;
                return Ok((false, stderr_summary(&tail)));
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    return Ok((true, None));
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => return Err(anyhow!("poll child: {e}")),
        }
    }
}

/// Spawn the replacement process and wait for it to prove it started.
/// Returns `Ok(true)` when the child is alive after the grace period (the
/// caller should exit), `Ok(false)` when the child already died.
///
/// No status is recorded here: this is also the retry used after a rollback,
/// where the state must stay `rolled_back`.
pub async fn spawn_replacement(runner: &UpdateRunner) -> Result<bool> {
    Ok(spawn_replacement_detailed(runner).await?.0)
}

/// Restart into a freshly installed binary and record the outcome: the update
/// only counts as `updated` once the new process survived the grace period.
pub async fn restart_self(runner: &UpdateRunner) -> Result<bool> {
    let (alive, _) = spawn_replacement_detailed(runner).await?;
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
    let (alive, detail) = spawn_replacement_detailed(runner).await?;
    if !alive {
        let suffix = detail.map(|d| format!(": {d}")).unwrap_or_default();
        bail!("replacement exited before becoming healthy{suffix}");
    }
    record_update_success(runner);
    Ok(UpdateHandoff::Restarted(true))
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
pub(super) fn exe_dir_writable(exe: &Path) -> bool {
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
pub(super) fn keep_backups_of(runner: &UpdateRunner) -> usize {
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
pub(crate) mod test_support {
    pub(crate) fn tar_entry(name: &str, body: &[u8]) -> Vec<u8> {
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

    pub(crate) fn tar_gz(name: &str, body: &[u8]) -> Vec<u8> {
        let mut t = tar_entry("README.md", b"not the binary");
        t.extend(tar_entry(name, body));
        t.extend(std::iter::repeat(0u8).take(1024));
        gzip(&t)
    }

    pub(crate) fn gzip(tar: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        use std::io::Write;
        enc.write_all(tar).unwrap();
        enc.finish().unwrap()
    }

    pub(crate) fn tar_package(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut t = Vec::new();
        for (name, body) in entries {
            t.extend(tar_entry(name, body));
        }
        t.extend(std::iter::repeat(0u8).take(1024));
        gzip(&t)
    }

    pub(crate) fn package_manifest_version(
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

    pub(crate) fn package_manifest(kind: &str, target: &str, files: &[&str]) -> Vec<u8> {
        package_manifest_version(kind, target, "v9.9.9", files)
    }

    pub(crate) fn client_package(kind: &str, target: &str, binary: &[u8]) -> Vec<u8> {
        let manifest = package_manifest(kind, target, &["pierce-client"]);
        tar_package(&[
            ("manifest.json", manifest.as_slice()),
            ("./pierce-client", binary),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::super::download::sha256_hex;
    use super::super::install::test_support::*;
    use super::super::manifest::{local_target_id, target_id, ManifestArtifact};
    use super::super::state::{
        load_status, marker_path, read_marker, temp_cfg, UpdateStatus, MARKER_PENDING,
    };
    use super::*;
    use crate::CLIENT_VERSION;
    use std::sync::{Arc, RwLock};
    use tokio_util::sync::CancellationToken;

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
    fn directive(version: &str) -> ClientUpdateDirective {
        ClientUpdateDirective {
            version: version.into(),
            url: format!("https://example.test/{version}.tar.gz"),
            sha256: "ab".repeat(32),
            size: 1024,
            timeout_sec: 0,
            force: false,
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
    #[cfg(unix)]
    #[tokio::test]
    async fn unsupervised_finish_reports_child_stderr_in_the_error() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, cfg) = temp_cfg("stderr");
        let exe = dir.join("pierce-client");
        std::fs::write(
            &exe,
            "#!/bin/sh\necho '/lib/x86_64-linux-gnu/libc.so.6: version GLIBC_2.39 not found' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let r = UpdateRunner::new(
            Arc::new(RwLock::new(UpdateStatus::default())),
            cfg.clone(),
            exe,
            Vec::new(),
            CancellationToken::new(),
        );
        let err = finish_update_with(&r, false)
            .await
            .expect_err("dead replacement must fail");
        let text = format!("{err:#}");
        assert!(text.contains("GLIBC_2.39"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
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
}
