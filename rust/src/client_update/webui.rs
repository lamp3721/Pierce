//! Local WebUI upload package handling (`POST /api/update/upload`).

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

#[cfg(test)]
mod tests {
    use super::super::install::test_support::*;
    use super::super::manifest::{local_target_id, target_id};
    use super::*;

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
