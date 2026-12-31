//! Real self-update drill: fake manifest artifacts in a temp dir, the client's
//! own install path replaced, the replacement process started, and the
//! failure path rolled back to the previous binary.
//!
//! The binaries here are tiny shell scripts (a real one is exercised by
//! `cargo build --release` + the manual drill), so the test only proves the
//! mechanics: verify → extract → atomic replace → spawn → rollback.
#![cfg(unix)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use pierce_core::client_update::{
    apply_archive, replace_binary, restart_self, rollback, sha256_hex, ManifestArtifact,
    UpdateRunner, UpdateState,
};
use tokio_util::sync::CancellationToken;

fn tmp_dir(tag: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let mut p = std::env::temp_dir();
    p.push(format!(
        "pierce-drill-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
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

fn tgz(name: &str, body: &[u8]) -> Vec<u8> {
    let mut t = tar_entry(name, body);
    t.extend(std::iter::repeat(0u8).take(1024));
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(&t).unwrap();
    enc.finish().unwrap()
}

fn artifact(archive: &[u8]) -> ManifestArtifact {
    ManifestArtifact {
        name: "pierce-client-v9-linux-x86_64.tar.gz".into(),
        sha256: sha256_hex(archive),
        size: archive.len() as u64,
    }
}

fn runner(exe: &Path, dir: &Path) -> UpdateRunner {
    UpdateRunner::new(
        Arc::new(RwLock::new(
            pierce_core::client_update::UpdateStatus::default(),
        )),
        dir.join("client.toml"),
        exe.to_path_buf(),
        Vec::new(),
        CancellationToken::new(),
    )
}

/// Success path: archive verified, old binary kept as `.bak0`, replacement
/// spawned and alive after the grace period, status says `updated`.
#[tokio::test]
async fn drill_replaces_the_binary_and_the_new_process_runs() {
    let dir = tmp_dir("ok");
    let exe = dir.join("pierce-client");
    let marker = dir.join("started.txt");
    script(&exe, "#!/bin/sh\necho old\n");

    let new_body = format!("#!/bin/sh\necho new > {}\nexec sleep 7\n", marker.display());
    let archive = tgz("pierce-client", new_body.as_bytes());
    let art = artifact(&archive);
    apply_archive(&exe, &archive, &art, 1).expect("apply archive");

    let installed = std::fs::read_to_string(&exe).unwrap();
    assert!(installed.contains("echo new"), "binary must be replaced");
    let bak = dir.join("pierce-client.bak0");
    assert!(bak.exists(), "previous binary must be kept as .bak0");
    assert!(std::fs::read_to_string(&bak).unwrap().contains("echo old"));
    assert_eq!(
        std::fs::metadata(&exe).unwrap().permissions().mode() & 0o111,
        0o111,
        "replacement must stay executable"
    );

    let r = runner(&exe, &dir);
    let alive = restart_self(&r).await.expect("restart");
    assert!(
        alive,
        "the replacement process must survive the grace period"
    );
    assert!(
        marker.exists(),
        "the replacement really started (marker written)"
    );
    {
        let st = r.status.read().unwrap();
        assert_eq!(st.state, UpdateState::Updated);
    }
    // Let the replacement exit on its own so the test leaves nothing behind.
    tokio::time::sleep(Duration::from_secs(3)).await;
}

/// Failure path: the replacement dies immediately, the previous binary is
/// restored and the status records `rolled_back`.
#[tokio::test]
async fn drill_rolls_back_when_the_new_binary_dies() {
    let dir = tmp_dir("bad");
    let exe = dir.join("pierce-client");
    script(&exe, "#!/bin/sh\necho good\n");

    // A "corrupt" release: exits 1 right away.
    let archive = tgz("pierce-client", b"#!/bin/sh\nexit 1\n");
    let art = artifact(&archive);
    apply_archive(&exe, &archive, &art, 1).expect("apply archive");
    assert!(std::fs::read_to_string(&exe).unwrap().contains("exit 1"));

    let r = runner(&exe, &dir);
    let alive = restart_self(&r).await.expect("restart attempt");
    assert!(!alive, "a binary that exits must be reported as failed");

    rollback(&r).expect("rollback");
    assert!(
        std::fs::read_to_string(&exe).unwrap().contains("echo good"),
        "rollback must restore the previous binary"
    );
    assert!(!dir.join("pierce-client.bak0").exists(), "backup consumed");
    {
        let st = r.status.read().unwrap();
        assert_eq!(st.state, UpdateState::RolledBack);
    }
}

/// A tampered archive never reaches the install path.
#[tokio::test]
async fn drill_rejects_a_bad_sha256_without_touching_the_binary() {
    let dir = tmp_dir("sha");
    let exe = dir.join("pierce-client");
    script(&exe, "#!/bin/sh\necho good\n");
    let before = std::fs::read(&exe).unwrap();

    let archive = tgz("pierce-client", b"#!/bin/sh\necho evil\n");
    let mut art = artifact(&archive);
    art.sha256 = "00".repeat(32);
    let err = apply_archive(&exe, &archive, &art, 1).expect_err("sha mismatch must fail");
    assert!(err.to_string().contains("sha256 mismatch"), "{err}");
    assert_eq!(std::fs::read(&exe).unwrap(), before);
    assert!(!dir.join("pierce-client.bak0").exists());
}

/// Replacing twice keeps exactly `keep` backups, newest last.
#[test]
fn replace_binary_rotates_backups() {
    let dir = tmp_dir("bak");
    let exe = dir.join("pierce-client");
    script(&exe, "v1");
    replace_binary(&exe, b"v2", 2).unwrap();
    replace_binary(&exe, b"v3", 2).unwrap();
    replace_binary(&exe, b"v4", 2).unwrap();
    assert_eq!(std::fs::read(&exe).unwrap(), b"v4");
    assert_eq!(
        std::fs::read(dir.join("pierce-client.bak0")).unwrap(),
        b"v3"
    );
    assert_eq!(
        std::fs::read(dir.join("pierce-client.bak1")).unwrap(),
        b"v2"
    );
    assert!(!dir.join("pierce-client.bak2").exists(), "only 2 kept");
}
