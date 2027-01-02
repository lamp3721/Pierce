//! Launcher drills for `pierce-client-init` (life-bound supervisor).
//!
//! Uses tiny shell scripts as fake `pierce-client` binaries: the launcher's
//! exit-code contract, health-gated rollback and marker state machine are
//! exercised against real processes, without needing a real client build.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use pierce_core::client_update::{
    marker_path, read_marker, write_marker, UpdateMarker, EXIT_RESTART_FOR_UPDATE, MARKER_PENDING,
    MARKER_ROLLED_BACK,
};

const T: Duration = Duration::from_secs(15);

fn tmp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "pierce-init-drill-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

fn launcher() -> &'static str {
    env!("CARGO_BIN_EXE_pierce-client-init")
}

fn spawn_launcher(dir: &Path, bin: &Path) -> Child {
    let cfg = dir.join("client.toml");
    Command::new(launcher())
        .args([
            "--config",
            &cfg.to_string_lossy(),
            "--webui-listen",
            &format!("127.0.0.1:{}", free_port()),
            "--binary",
            &bin.to_string_lossy(),
            "--log-level",
            "debug",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pierce-client-init")
}

fn wait_exit(child: &mut Child, timeout: Duration) -> Option<i32> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(st)) = child.try_wait() {
            return st.code();
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn count_lines(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

/// Exit code 76 = "restart me now": the launcher restarts immediately (no
/// backoff), and when the restarted child exits 0 the launcher exits 0 too.
#[test]
fn exit_76_restarts_immediately_and_a_clean_exit_takes_the_launcher_down() {
    let dir = tmp_dir("76");
    let runs = dir.join("runs");
    let bin = dir.join("pierce-client");
    script(
        &bin,
        &format!(
            "#!/bin/sh\necho run >> '{}'\nif [ $(wc -l < '{}') -eq 1 ]; then exit {EXIT_RESTART_FOR_UPDATE}; fi\nexit 0\n",
            runs.display(),
            runs.display()
        ),
    );
    let started = Instant::now();
    let mut child = spawn_launcher(&dir, &bin);
    let code = wait_exit(&mut child, T).expect("launcher must exit after child exit 0");
    assert_eq!(code, 0, "child exit 0 -> launcher exits 0");
    assert_eq!(count_lines(&runs), 2, "76 must restart exactly once");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "76 restart must be immediate (no backoff)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Life-bound: any exit code other than 76 makes the launcher exit with the
/// SAME code; the client is not respawned.
#[test]
fn non_76_exit_propagates_the_same_code_without_respawning() {
    let dir = tmp_dir("code");
    let runs = dir.join("runs");
    let bin = dir.join("pierce-client");
    script(
        &bin,
        &format!("#!/bin/sh\necho run >> '{}'\nexit 7\n", runs.display()),
    );
    let mut child = spawn_launcher(&dir, &bin);
    let code = wait_exit(&mut child, T).expect("launcher must exit");
    assert_eq!(code, 7, "launcher must exit with the client's code");
    assert_eq!(count_lines(&runs), 1, "no respawn on a crash");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A pending marker + a new binary that panics (exit 1) must be rolled back:
/// `.bak0` restored over the binary, marker `rolled_back` + error, then the
/// restored old client is started.
#[test]
fn launcher_rolls_back_when_the_updated_binary_panics() {
    let dir = tmp_dir("rollback");
    let bin = dir.join("pierce-client");
    let old_ran = dir.join("old-ran");
    let new_runs = dir.join("new-runs");
    let old_body = format!("#!/bin/sh\necho old > '{}'\nexit 0\n", old_ran.display());
    let bak = dir.join("pierce-client.bak0");
    script(&bak, &old_body);
    script(
        &bin,
        &format!(
            "#!/bin/sh\necho new >> '{}'\necho '/lib/x86_64-linux-gnu/libc.so.6: version GLIBC_2.39 not found' >&2\nexit 1\n",
            new_runs.display()
        ),
    );

    let cfg = dir.join("client.toml");
    let marker = marker_path(&cfg);
    write_marker(
        &marker,
        &UpdateMarker {
            from_version: "v1.0.0".into(),
            to_version: "v9.9.9".into(),
            backup: bak.display().to_string(),
            state: MARKER_PENDING.into(),
            error: String::new(),
            at: 1,
        },
    )
    .unwrap();

    let mut child = spawn_launcher(&dir, &bin);
    let code = wait_exit(&mut child, T).expect("launcher must exit after old client exits 0");
    assert_eq!(code, 0, "restored old client exited 0 -> launcher exits 0");

    assert_eq!(
        count_lines(&new_runs),
        1,
        "new binary ran once then panicked"
    );
    assert!(old_ran.exists(), "the restored old client must have run");
    assert_eq!(
        std::fs::read_to_string(&bin).unwrap(),
        old_body,
        "binary must be restored from .bak0"
    );
    let m = read_marker(&marker).expect("rolled_back marker must remain for the client");
    assert_eq!(m.state, MARKER_ROLLED_BACK);
    assert!(
        m.error.contains("exited with code 1"),
        "rollback reason recorded: {}",
        m.error
    );
    assert!(
        m.error.contains("GLIBC_2.39"),
        "child stderr must be part of the rollback reason: {}",
        m.error
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// SIGTERM is forwarded to the client; the launcher exits with the client's
/// code (here the child traps TERM and exits 0).
#[test]
fn sigterm_is_forwarded_and_the_launcher_exits_with_the_childs_code() {
    let dir = tmp_dir("term");
    let bin = dir.join("pierce-client");
    let got = dir.join("got-term");
    script(
        &bin,
        &format!(
            "#!/bin/sh\ntrap 'echo term > \"{}\"; exit 0' TERM\nwhile true; do sleep 1; done\n",
            got.display()
        ),
    );
    let mut child = spawn_launcher(&dir, &bin);
    // Give the child time to install its trap.
    std::thread::sleep(Duration::from_millis(400));
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    let code = wait_exit(&mut child, T).expect("launcher must exit after SIGTERM");
    assert_eq!(
        code, 0,
        "child trapped TERM and exited 0 -> launcher exits 0"
    );
    assert!(got.exists(), "SIGTERM must reach the client");
    let _ = std::fs::remove_dir_all(&dir);
}
