//! Local WebUI upload package handling (`POST /api/update/upload`).

use std::io::{Cursor, Read};
use std::sync::Arc;

use tokio::sync::Notify;

use crate::CLIENT_VERSION;

use super::download::sha256_hex;
use super::install::{
    exe_dir_writable, finish_update_with, is_supervised, keep_backups_of, replace_binary,
    rollback_binary, scan_tar_gz, UpdateHandoff,
};
use super::manifest::{is_newer, local_target_id, PackageManifest};
use super::state::{record_update_failure, UpdateRunner, UpdateState};

/// Upper bound on a locally uploaded release archive.
pub const MAX_UPLOAD: u64 = 256 * 1024 * 1024;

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

/// Scan a zip archive without extracting anything to disk. Rejects path
/// traversal, symlinks/non-regular entries and any archive whose uncompressed
/// size exceeds the upload cap (zip bomb guard).
type UploadScan = (Option<Vec<u8>>, Option<Vec<u8>>);

fn scan_zip(archive: &[u8]) -> Result<UploadScan, String> {
    let mut zip =
        zip::ZipArchive::new(Cursor::new(archive)).map_err(|e| format!("zip 格式不合法: {e}"))?;
    let mut manifest = None;
    let mut binary = None;
    let mut total: u64 = 0;
    for i in 0..zip.len() {
        let mut entry = zip
            .by_index(i)
            .map_err(|e| format!("zip 读取第 {} 项失败: {e}", i + 1))?;
        let name = entry.name().to_string();
        let enclosed = entry
            .enclosed_name()
            .ok_or_else(|| format!("zip 包含不安全路径（路径穿越）: {name}"))?;
        if entry.is_dir() {
            continue;
        }
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170000;
            if kind == 0o120000 {
                return Err(format!("zip 包含符号链接，已拒绝: {name}"));
            }
            if kind != 0 && kind != 0o100000 {
                return Err(format!("zip 包含非普通文件，已拒绝: {name}"));
            }
        }
        let size = entry.size();
        if size > MAX_UPLOAD {
            return Err(format!(
                "zip 内文件超过 {} MiB: {name}",
                MAX_UPLOAD / 1024 / 1024
            ));
        }
        total = total
            .checked_add(size)
            .ok_or_else(|| "zip 解压后大小溢出".to_string())?;
        if total > MAX_UPLOAD {
            return Err(format!(
                "zip 解压后总大小超过 {} MiB",
                MAX_UPLOAD / 1024 / 1024
            ));
        }
        let base = enclosed.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let wanted = (base == "manifest.json" && manifest.is_none())
            || (base == "pierce-client" && binary.is_none());
        if !wanted {
            continue;
        }
        let mut buf = Vec::with_capacity(size.min(1 << 20) as usize);
        entry
            .by_ref()
            .take(MAX_UPLOAD + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("zip 读取 {name} 失败: {e}"))?;
        if buf.len() as u64 > MAX_UPLOAD {
            return Err(format!(
                "zip 内文件超过 {} MiB: {name}",
                MAX_UPLOAD / 1024 / 1024
            ));
        }
        if base == "manifest.json" {
            manifest = Some(buf);
        } else {
            binary = Some(buf);
        }
    }
    Ok((manifest, binary))
}

/// Validate a locally uploaded package and extract its client binary.
///
/// Accepts `tar.gz` / `tgz` (plain `tar` also works) and `zip`.
pub fn validate_upload_package(
    archive: &[u8],
    filename: &str,
) -> Result<(PackageManifest, Vec<u8>), UploadError> {
    let name = filename.trim().to_ascii_lowercase();
    let is_zip = name.ends_with(".zip") || archive.starts_with(&[b'P', b'K', 0x03, 0x04]);
    let (manifest_raw, binary_raw) = if is_zip {
        scan_zip(archive).map_err(UploadError::BadPackage)?
    } else {
        let scan = scan_tar_gz(archive, "pierce-client")
            .map_err(|e| UploadError::BadPackage(format!("无法解压更新包: {e}")))?;
        (scan.manifest, scan.binary)
    };
    let format = if is_zip { "zip" } else { "tar.gz" };
    let raw = manifest_raw
        .ok_or_else(|| UploadError::BadPackage(format!("{format} 安装包缺少 manifest.json")))?;
    let manifest: PackageManifest = serde_json::from_slice(&raw).map_err(|_| {
        UploadError::BadPackage(format!("{format} 安装包缺少 manifest.json 或格式无效"))
    })?;
    let kind = manifest.kind.trim();
    if kind != "client" {
        return Err(UploadError::WrongPackageKind(
            "这是 server 包，不能用于更新客户端".to_string(),
        ));
    }
    let binary = binary_raw
        .ok_or_else(|| UploadError::BadPackage(format!("{format} 安装包里没有 pierce-client")))?;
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
    let same = version.trim_start_matches('v') == CLIENT_VERSION.trim_start_matches('v');
    if version.is_empty() || (!same && !is_newer(version, CLIENT_VERSION)) {
        return Err(UploadError::VersionNotNewer(format!(
            "更新包版本 {version:?} 不是合法的 vX.Y.Z 或比当前版本 {CLIENT_VERSION} 旧（同版本可用于重装）"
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
    force: bool,
) -> Result<LocalInstallOutcome, UploadError> {
    let result = install_local_archive_inner(runner, archive, filename, kick, force).await;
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
    force: bool,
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
        if force && super::state::in_container() {
            s.note = Some(super::state::CONTAINER_FORCE_NOTE.to_string());
        }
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

#[cfg(test)]
mod tests {
    use super::super::install::test_support::*;
    use super::super::manifest::{local_target_id, target_id};
    use super::*;
    use std::io::{Cursor, Write};
    use zip::write::SimpleFileOptions;

    fn zip_archive(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, body, mode) in entries {
            let opts = SimpleFileOptions::default().unix_permissions(*mode);
            w.start_file(*name, opts).unwrap();
            w.write_all(body).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    fn mark_symlink(zip: &mut [u8], wanted: &str) {
        let mut p = 0usize;
        while let Some(pos) = zip[p..]
            .windows(4)
            .position(|w| w == b"PK\x01\x02")
            .map(|i| p + i)
        {
            let name_len = u16::from_le_bytes([zip[pos + 28], zip[pos + 29]]) as usize;
            let extra_len = u16::from_le_bytes([zip[pos + 30], zip[pos + 31]]) as usize;
            let comment_len = u16::from_le_bytes([zip[pos + 32], zip[pos + 33]]) as usize;
            let name = String::from_utf8_lossy(&zip[pos + 46..pos + 46 + name_len]).to_string();
            if name == wanted {
                let attrs = (0o120777u32) << 16;
                zip[pos + 38..pos + 42].copy_from_slice(&attrs.to_le_bytes());
            }
            p = pos + 46 + name_len + extra_len + comment_len;
        }
    }

    fn zip_package(kind: &str) -> Vec<u8> {
        let manifest = package_manifest_version(kind, &target_id(), "v9.9.9", &["pierce-client"]);
        zip_archive(&[
            ("pkg/manifest.json", manifest.as_slice(), 0o100644),
            ("pkg/pierce-client", b"#!/bin/sh\necho zip\n", 0o100755),
        ])
    }

    #[test]
    fn local_upload_accepts_a_valid_zip_client_package() {
        let archive = zip_package("client");
        let (manifest, binary) =
            validate_upload_package(&archive, "pierce-client-v9.9.9.zip").expect("valid zip");
        assert_eq!(manifest.kind, "client");
        assert_eq!(binary, b"#!/bin/sh\necho zip\n");
    }

    #[test]
    fn local_upload_rejects_zip_server_kind_and_missing_manifest() {
        let err = validate_upload_package(&zip_package("server"), "x.zip").expect_err("server zip");
        assert_eq!(err.code(), "wrong_package_kind");
        assert!(err.message().contains("server 包"), "{err:?}");

        let archive = zip_archive(&[("pierce-client", b"#!/bin/sh\n", 0o100755)]);
        let err = validate_upload_package(&archive, "x.zip").expect_err("missing manifest");
        assert_eq!(err.code(), "bad_package");
        assert!(err.message().contains("缺少 manifest.json"), "{err:?}");
    }

    #[test]
    fn local_upload_rejects_zip_path_traversal_and_symlink() {
        let manifest =
            package_manifest_version("client", &target_id(), "v9.9.9", &["pierce-client"]);
        let traversal = zip_archive(&[
            ("../manifest.json", manifest.as_slice(), 0o100644),
            ("pierce-client", b"#!/bin/sh\n", 0o100755),
        ]);
        let err = validate_upload_package(&traversal, "x.zip").expect_err("traversal");
        assert_eq!(err.code(), "bad_package");
        assert!(err.message().contains("路径穿越"), "{err:?}");

        let mut link = zip_archive(&[
            ("manifest.json", manifest.as_slice(), 0o100644),
            ("pierce-client", b"../outside", 0o100755),
        ]);
        mark_symlink(&mut link, "pierce-client");
        let err = validate_upload_package(&link, "x.zip").expect_err("symlink");
        assert_eq!(err.code(), "bad_package");
        assert!(err.message().contains("符号链接"), "{err:?}");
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
    fn local_upload_rejects_an_invalid_zip_with_a_clear_hint() {
        let err =
            validate_upload_package(b"PK\x03\x04not-a-zip", "release.zip").expect_err("bad zip");
        assert_eq!(err.code(), "bad_package");
        assert!(err.message().contains("zip 格式不合法"), "{err:?}");
    }

    #[test]
    fn local_upload_allows_same_version_and_rejects_older() {
        let same =
            package_manifest_version("client", &target_id(), CLIENT_VERSION, &["pierce-client"]);
        let archive = tar_package(&[
            ("manifest.json", same.as_slice()),
            ("pierce-client", b"#!/bin/sh\n"),
        ]);
        validate_upload_package(&archive, "x.tar.gz").expect("same version is a reinstall");

        let old = package_manifest_version("client", &target_id(), "v0.0.1", &["pierce-client"]);
        let archive = tar_package(&[
            ("manifest.json", old.as_slice()),
            ("pierce-client", b"#!/bin/sh\n"),
        ]);
        let err = validate_upload_package(&archive, "x.tar.gz").expect_err("older version");
        assert_eq!(err.code(), "version_not_newer");
        assert!(err.message().contains("旧"), "{err:?}");
    }
}
