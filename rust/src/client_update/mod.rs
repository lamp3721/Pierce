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

mod download;
mod install;
mod manifest;
mod state;
mod webui;

pub use download::{download, parse_download_url, sha256_hex, verify_sha256, ParsedUrl};
pub use install::{
    apply_archive, apply_directive, extract_binary, finish_mode, finish_update, finish_update_with,
    is_supervised, replace_binary, restart_self, rollback, rollback_binary, run_directive_worker,
    spawn_replacement, validate_client_package, write_pending_handoff, DirectiveQueue, FinishMode,
    UpdateHandle, UpdateHandoff, EXIT_RESTART_FOR_UPDATE, SUPERVISED_ENV,
};
pub use manifest::{
    is_newer, local_target_id, target_id, ManifestArtifact, ManifestDocker, PackageManifest,
};
pub use state::{
    deploy_mode, in_container, load_status, marker_path, read_marker, record_update_failure,
    record_update_success, remove_marker, resolve_update_marker, save_status, spawn_marker_watcher,
    state_file, write_marker, SharedUpdateStatus, UpdateMarker, UpdateRunner, UpdateState,
    UpdateStatus, CONTAINER_FORCE_NOTE, CONTAINER_UPDATE_NOTE, MARKER_HEALTHY, MARKER_PENDING,
    MARKER_ROLLED_BACK, UPDATE_MARKER_FILE,
};
pub use webui::{
    install_local_archive, validate_upload_package, LocalInstallOutcome, UploadError, MAX_UPLOAD,
};
