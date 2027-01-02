//! `pierce-client-init` — resident launcher for `pierce-client`.
//!
//! Life-bound supervisor, the client-side twin of the server's `pierce-init`:
//! the launcher and the client live and die together. It never retries a
//! crashed client — the process unit goes down as a whole and the external
//! supervisor (systemd `Restart=`, docker `restart:`) decides what to do.
//!
//! Exit-code contract:
//! * child exit **76** = "binary replaced, restart me now" → the launcher
//!   restarts the client immediately (no count, no backoff). This is the only
//!   thing the launcher actively does on its own;
//! * child exit with any other code (0 or crash) → the launcher exits with the
//!   **same code** (no respawn, no backoff);
//! * `SIGTERM` / `SIGINT` → forwarded to the client, up to 10s grace, then
//!   `SIGKILL`; the launcher exits with the client's exit code.
//!
//! Health gate (only on the restart triggered by 76): poll the client's local
//! WebUI `/api/status` (250ms interval, 30s budget). Healthy → marker
//! `healthy` and prune old `.bakN`; unhealthy → restore `pierce-client.bak0`,
//! restart the old client and write marker `rolled_back`.
//!
//! Reaping uses `SIGCHLD` + `wait4(-1, WNOHANG)` and never `Child::wait`, so
//! the exit code always belongs to the pid being supervised; each child runs
//! in its own process group (`setpgid`) so cleanup cannot leave stragglers.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use clap::Parser;

use pierce_core::client_update::{
    marker_path, read_marker, write_marker, UpdateMarker, EXIT_RESTART_FOR_UPDATE, MARKER_HEALTHY,
    MARKER_PENDING, MARKER_ROLLED_BACK, SUPERVISED_ENV,
};

/// How often `/api/status` is probed while a new binary is being verified.
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// How long a new binary has to answer `/api/status` before it is rolled back.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(30);
/// SIGTERM/SIGINT → child, then this long before SIGKILL.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

#[derive(Parser, Debug)]
#[command(
    name = "pierce-client-init",
    version = pierce_core::CLIENT_VERSION,
    about = "Pierce client launcher (life-bound supervisor of pierce-client)"
)]
struct Args {
    /// Client TOML config. Relative paths are resolved against the launcher's
    /// directory (same rule as `pierce-client`), never the working directory.
    #[arg(long, default_value = "client.toml")]
    config: String,
    /// Listen address of the client's local config WebUI (also the health URL).
    #[arg(long, default_value = "127.0.0.1:8081")]
    webui_listen: String,
    /// Client binary to supervise (default: `pierce-client` next to this
    /// launcher, falling back to `PATH`).
    #[arg(long)]
    binary: Option<String>,
    /// Log level: error|warn|info|debug|trace
    #[arg(long, default_value = "info")]
    log_level: String,
}

fn init_logging(level: &str) {
    let filter = std::env::var("PIERCE_LOG")
        .ok()
        .or_else(|| std::env::var("RUST_LOG").ok())
        .unwrap_or_else(|| level.to_string());
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .with_target(false)
        .try_init();
}

// ---------------------------------------------------------------------------
// Signals: one self-pipe, drained by a single thread
// ---------------------------------------------------------------------------

/// Write end of the self-pipe the async-signal handlers poke.
static SIGNAL_PIPE_W: AtomicI32 = AtomicI32::new(-1);

/// Byte sent through the pipe for `SIGCHLD` (any other byte is the signal).
const SIGCHLD_MARK: u8 = 0;

extern "C" fn on_signal(sig: libc::c_int) {
    let fd = SIGNAL_PIPE_W.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    let byte = [if sig == libc::SIGCHLD {
        SIGCHLD_MARK
    } else {
        sig as u8
    }];
    // `write` is async-signal-safe; the write end is non-blocking, so a full
    // pipe can never deadlock the handler.
    unsafe {
        libc::write(fd, byte.as_ptr() as *const libc::c_void, 1);
    }
}

fn install_signal_handlers(write_fd: i32) -> Result<()> {
    SIGNAL_PIPE_W.store(write_fd, Ordering::SeqCst);
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        for sig in [libc::SIGCHLD, libc::SIGTERM, libc::SIGINT] {
            if libc::sigaction(sig, &sa, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("install handler for signal {sig}"));
            }
        }
    }
    Ok(())
}

#[derive(Debug)]
enum Event {
    /// A child exited (`wait4` reaped it).
    Exit { pid: i32, code: i32 },
    /// SIGTERM / SIGINT.
    Signal(i32),
    /// Health verdict for the child of generation `gen`.
    Health { gen: u64, ok: bool },
}

fn exit_code(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

fn drain_children(tx: &Sender<Event>) -> bool {
    loop {
        let mut status: libc::c_int = 0;
        let pid = unsafe {
            libc::wait4(
                -1,
                &mut status as *mut libc::c_int,
                libc::WNOHANG,
                std::ptr::null_mut(),
            )
        };
        if pid == 0 {
            return true;
        }
        if pid < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return true;
        }
        if tx
            .send(Event::Exit {
                pid,
                code: exit_code(status),
            })
            .is_err()
        {
            return false;
        }
    }
}

fn event_thread(read_fd: i32, tx: Sender<Event>) {
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(read_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n == 0 {
            return;
        }
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        for &byte in &buf[..n as usize] {
            if byte == SIGCHLD_MARK {
                if !drain_children(&tx) {
                    return;
                }
            } else if tx.send(Event::Signal(byte as i32)).is_err() {
                return;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Health probe (blocking: the launcher needs no runtime)
// ---------------------------------------------------------------------------

/// `GET /api/status` on the client's local WebUI, `true` on a 2xx answer.
fn probe_status(addr: &str) -> bool {
    use std::io::Write;

    let Ok(mut addrs) = addr.to_socket_addrs() else {
        return false;
    };
    let Some(sa) = addrs.next() else {
        return false;
    };
    let Ok(mut sock) = TcpStream::connect_timeout(&sa, Duration::from_secs(1)) else {
        return false;
    };
    let _ = sock.set_read_timeout(Some(Duration::from_secs(1)));
    let _ = sock.set_write_timeout(Some(Duration::from_secs(1)));
    let req = format!("GET /api/status HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    if sock.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut head = [0u8; 32];
    let Ok(n) = sock.read(&mut head) else {
        return false;
    };
    let line = String::from_utf8_lossy(&head[..n]);
    line.starts_with("HTTP/1.1 2") || line.starts_with("HTTP/1.0 2")
}

/// Derive the health address from the WebUI listen string.
fn health_addr(webui_listen: &str) -> String {
    let listen = webui_listen.trim();
    let (host, port) = match listen.rsplit_once(':') {
        Some((h, p)) => (h, p),
        None => ("", listen),
    };
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    let host = match host {
        "" | "0.0.0.0" | "::" => "127.0.0.1",
        other => other,
    };
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn poll_health(addr: String, gen: u64, cancel: Arc<AtomicBool>, tx: Sender<Event>) {
    let deadline = Instant::now() + HEALTH_TIMEOUT;
    loop {
        if !cancel.load(Ordering::Relaxed) && probe_status(&addr) {
            let _ = tx.send(Event::Health { gen, ok: true });
            return;
        }
        if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
            let _ = tx.send(Event::Health { gen, ok: false });
            return;
        }
        std::thread::sleep(HEALTH_POLL_INTERVAL);
    }
}

// ---------------------------------------------------------------------------
// Launcher
// ---------------------------------------------------------------------------

enum Outcome {
    /// The child asked for a restart (exit 76), or was rolled back.
    Restart,
    /// The whole unit is going down: the launcher exits with this code.
    Exit(i32),
}

struct Launcher {
    config_path: PathBuf,
    bin_path: PathBuf,
    marker_path: PathBuf,
    webui_listen: String,
    health_addr: String,
    keep_backups: usize,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    gen: u64,
    child_pid: i32,
    health_cancel: Option<Arc<AtomicBool>>,
    /// Last non-empty stderr lines from the current child (tee'd to the log).
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
}

fn main() {
    let code = match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("pierce-client-init: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

fn run() -> Result<i32> {
    let args = Args::parse();
    init_logging(&args.log_level);

    let config_path = pierce_core::client_webui::resolve_config_path(&args.config);
    let bin_path = resolve_binary(args.binary.as_deref())?;
    let health = health_addr(&args.webui_listen);
    let keep_backups = pierce_core::client::load_client_config(&config_path.to_string_lossy())
        .map(|c| c.update_keep_backups.min(10))
        .unwrap_or(1);

    let (tx, rx) = channel();
    let (read_fd, write_fd) = make_pipe()?;
    install_signal_handlers(write_fd)?;
    {
        let tx = tx.clone();
        std::thread::spawn(move || event_thread(read_fd, tx));
    }

    tracing::info!(
        binary = %bin_path.display(),
        config = %config_path.display(),
        health = %health,
        "pierce-client-init starting"
    );

    let mut l = Launcher {
        marker_path: marker_path(&config_path),
        config_path,
        bin_path,
        webui_listen: args.webui_listen.clone(),
        health_addr: health,
        keep_backups,
        tx,
        rx,
        gen: 0,
        child_pid: 0,
        health_cancel: None,
        stderr_tail: Arc::new(Mutex::new(VecDeque::new())),
    };

    loop {
        let (marker, is_update) = l.load_pending_marker();
        let pid = match l.start_child() {
            Ok(pid) => pid,
            Err(e) => {
                tracing::error!(binary = %l.bin_path.display(), error = %format!("{e:#}"),
                    "start pierce-client failed");
                if let (true, Some(m)) = (is_update, marker.as_ref()) {
                    if let Err(rb) = l.rollback(m, &format!("start failed: {e:#}")) {
                        tracing::error!(error = %format!("{rb:#}"), "rollback failed");
                        return Ok(1);
                    }
                    continue;
                }
                return Ok(1);
            }
        };
        l.child_pid = pid;
        if is_update {
            tracing::info!(
                pid,
                from = %marker.as_ref().map(|m| m.from_version.clone()).unwrap_or_default(),
                to = %marker.as_ref().map(|m| m.to_version.clone()).unwrap_or_default(),
                "verifying updated pierce-client"
            );
        } else {
            tracing::info!(pid, "pierce-client started");
        }
        match l.supervise(pid, is_update, marker) {
            Outcome::Restart => {}
            Outcome::Exit(code) => return Ok(code),
        }
    }
}

fn make_pipe() -> Result<(i32, i32)> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error()).context("create signal pipe");
    }
    // Non-blocking write end: an async-signal handler must never block.
    unsafe {
        let flags = libc::fcntl(fds[1], libc::F_GETFL);
        libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    Ok((fds[0], fds[1]))
}

/// `pierce-client` next to the launcher, then `PATH`.
fn resolve_binary(flag: Option<&str>) -> Result<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(&p).ok().or(Some(p)))
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    match flag.map(str::trim).filter(|s| !s.is_empty()) {
        Some(v) => {
            let p = PathBuf::from(v);
            let candidate = if p.is_absolute() { p } else { exe_dir.join(p) };
            if candidate.is_file() {
                return Ok(candidate);
            }
            which(v).ok_or_else(|| anyhow!("{v} not found"))
        }
        None => {
            let candidate = exe_dir.join("pierce-client");
            if candidate.is_file() {
                return Ok(candidate);
            }
            which("pierce-client").ok_or_else(|| {
                anyhow!(
                    "pierce-client not found next to the launcher ({}) or in PATH",
                    candidate.display()
                )
            })
        }
    }
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

fn tee_child_stderr<R: Read + Send + 'static>(stderr: R, tail: Arc<Mutex<VecDeque<String>>>) {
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

impl Launcher {
    fn load_pending_marker(&self) -> (Option<UpdateMarker>, bool) {
        match read_marker(&self.marker_path) {
            Some(m) if m.state == MARKER_PENDING => (Some(m), true),
            Some(m) if m.state == MARKER_HEALTHY || m.state == MARKER_ROLLED_BACK => {
                // Terminal marker left by a crashed launcher: the client applies
                // it on start, the launcher just ignores it.
                tracing::debug!(state = %m.state, "ignoring terminal update marker");
                (None, false)
            }
            _ => (None, false),
        }
    }

    fn start_child(&self) -> Result<i32> {
        let mut cmd = Command::new(&self.bin_path);
        cmd.arg("--config")
            .arg(&self.config_path)
            .arg("--webui-listen")
            .arg(&self.webui_listen)
            .env(SUPERVISED_ENV, "1")
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::piped());
        // Own process group: a crash/rollback cleanup must not leave anything
        // behind, and systemd can signal the whole group.
        unsafe {
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
        {
            let mut tail = self.stderr_tail.lock().unwrap_or_else(|e| e.into_inner());
            tail.clear();
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawn {}", self.bin_path.display()))?;
        if let Some(stderr) = child.stderr.take() {
            let tail = self.stderr_tail.clone();
            std::thread::spawn(move || tee_child_stderr(stderr, tail));
        }
        Ok(child.id() as i32)
    }

    /// Last non-empty stderr line from the child (loader errors, panic text).
    fn stderr_detail(&self) -> Option<String> {
        // The pipe reaches EOF when the child exits; give the tee thread a
        // short beat to publish the final line.
        std::thread::sleep(Duration::from_millis(30));
        self.stderr_tail
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .back()
            .cloned()
    }

    fn supervise(
        &mut self,
        pid: i32,
        mut is_update: bool,
        mut marker: Option<UpdateMarker>,
    ) -> Outcome {
        self.gen += 1;
        let gen = self.gen;
        if is_update {
            let cancel = Arc::new(AtomicBool::new(false));
            self.health_cancel = Some(cancel.clone());
            let tx = self.tx.clone();
            let addr = self.health_addr.clone();
            std::thread::spawn(move || poll_health(addr, gen, cancel, tx));
        }

        loop {
            let ev = match self.rx.recv() {
                Ok(ev) => ev,
                Err(_) => return Outcome::Exit(1),
            };
            match ev {
                Event::Signal(sig) => {
                    let code = self.shutdown(pid, sig);
                    self.child_pid = 0;
                    return Outcome::Exit(code);
                }
                Event::Exit { pid: exited, code } => {
                    if exited != pid {
                        continue;
                    }
                    self.child_pid = 0;
                    self.cancel_health();
                    // Anything the child left in its group (a stray helper) is
                    // cleaned up before the unit goes down.
                    self.kill_group(pid);
                    if code == EXIT_RESTART_FOR_UPDATE {
                        tracing::info!(
                            exit_code = code,
                            "pierce-client exited for update; restarting immediately"
                        );
                        return Outcome::Restart;
                    }
                    if let (true, Some(m)) = (is_update, marker.as_ref()) {
                        let suffix = self
                            .stderr_detail()
                            .map(|d| format!(": {d}"))
                            .unwrap_or_default();
                        let reason = format!(
                            "new pierce-client exited with code {code} before becoming healthy{suffix}"
                        );
                        tracing::warn!(
                            exit_code = code,
                            "updated pierce-client crashed; rolling back"
                        );
                        if let Err(e) = self.rollback(m, &reason) {
                            tracing::error!(error = %format!("{e:#}"), "rollback failed");
                            return Outcome::Exit(1);
                        }
                        return Outcome::Restart;
                    }
                    // Life-bound: any other exit takes the whole unit down with
                    // the same code; systemd / docker decides about a restart.
                    tracing::info!(
                        exit_code = code,
                        "pierce-client exited; launcher exiting with the same code"
                    );
                    return Outcome::Exit(code);
                }
                Event::Health { gen: g, ok } => {
                    if g != gen || !is_update || marker.is_none() {
                        continue;
                    }
                    if ok {
                        let Some(m) = marker.take() else {
                            continue;
                        };
                        tracing::info!(from = %m.from_version, to = %m.to_version,
                            "updated pierce-client is healthy");
                        if let Err(e) = self.finalize_healthy(&m) {
                            tracing::warn!(error = %format!("{e:#}"), "finalize healthy marker failed");
                        }
                        self.cancel_health();
                        is_update = false;
                        continue;
                    }
                    tracing::warn!("updated pierce-client failed its health check; rolling back");
                    self.stop_child(pid);
                    self.child_pid = 0;
                    let detail = self.stderr_detail();
                    let reason = match detail {
                        Some(d) => format!("health check failed: {d}"),
                        None => "health check failed".to_string(),
                    };
                    let Some(m) = marker.take() else {
                        continue;
                    };
                    if let Err(e) = self.rollback(&m, &reason) {
                        tracing::error!(error = %format!("{e:#}"), "rollback failed");
                        return Outcome::Exit(1);
                    }
                    return Outcome::Restart;
                }
            }
        }
    }

    fn cancel_health(&mut self) {
        if let Some(c) = self.health_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
    }

    fn finalize_healthy(&self, marker: &UpdateMarker) -> Result<()> {
        let mut m = marker.clone();
        m.state = MARKER_HEALTHY.to_string();
        m.error.clear();
        write_marker(&self.marker_path, &m)?;
        prune_backups(&self.bin_path, self.keep_backups);
        Ok(())
    }

    fn rollback(&mut self, marker: &UpdateMarker, reason: &str) -> Result<()> {
        if self.child_pid > 0 {
            let pid = self.child_pid;
            self.stop_child(pid);
            self.child_pid = 0;
        }
        if marker.backup.trim().is_empty() {
            bail!("update marker has no backup path");
        }
        let backup = PathBuf::from(marker.backup.trim());
        restore_binary(&backup, &self.bin_path)?;
        let mut m = marker.clone();
        m.state = MARKER_ROLLED_BACK.to_string();
        m.error = reason.to_string();
        write_marker(&self.marker_path, &m)?;
        tracing::warn!(backup = %backup.display(), reason, "rolled back pierce-client");
        Ok(())
    }

    fn kill_group(&self, pid: i32) {
        if pid <= 0 {
            return;
        }
        unsafe {
            if libc::kill(-pid, libc::SIGKILL) != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::ESRCH) {
                    tracing::warn!(pid, error = %err, "kill process group failed");
                }
            }
        }
    }

    fn stop_child(&self, pid: i32) {
        if pid <= 0 {
            return;
        }
        self.kill_group(pid);
        if !self.wait_exit(pid, Duration::from_secs(5)) {
            tracing::warn!(pid, "pierce-client did not exit after SIGKILL");
        }
    }

    /// Forward the signal, wait up to [`SHUTDOWN_GRACE`], then SIGKILL; returns
    /// the child's exit code (the launcher exits with it).
    fn shutdown(&mut self, pid: i32, sig: i32) -> i32 {
        self.cancel_health();
        if pid > 0 {
            unsafe {
                libc::kill(pid, sig);
            }
            if let Some(code) = self.wait_exit_code(pid, SHUTDOWN_GRACE) {
                self.kill_group(pid);
                tracing::info!(signal = sig, exit_code = code, "pierce-client-init stopped");
                return code;
            }
            tracing::warn!(pid, "pierce-client did not stop in time; sending SIGKILL");
            self.kill_group(pid);
            let code = self
                .wait_exit_code(pid, Duration::from_secs(2))
                .unwrap_or(128 + 9);
            tracing::info!(signal = sig, exit_code = code, "pierce-client-init stopped");
            return code;
        }
        tracing::info!(signal = sig, "pierce-client-init stopped");
        0
    }

    fn wait_exit(&self, pid: i32, timeout: Duration) -> bool {
        self.wait_exit_code(pid, timeout).is_some()
    }

    fn wait_exit_code(&self, pid: i32, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            match self.rx.recv_timeout(left) {
                Ok(Event::Exit { pid: p, code }) if p == pid => return Some(code),
                Ok(_) => {}
                Err(_) => return None,
            }
        }
    }
}

/// Copy `backup` over `target` atomically with mode 0755.
fn restore_binary(backup: &Path, target: &Path) -> Result<()> {
    let data =
        std::fs::read(backup).with_context(|| format!("read backup {}", backup.display()))?;
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(".pierce-restore-{}", std::process::id()));
    {
        use std::io::Write;
        let mut f =
            std::fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(&data)?;
        f.sync_all().context("fsync restored binary")?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(&tmp, target).with_context(|| format!("restore {}", target.display()))?;
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Keep the newest `keep` backups, drop the rest (`pierce-client.bak1+`).
fn prune_backups(exe: &Path, keep: usize) {
    let Some(dir) = exe.parent() else {
        return;
    };
    let name = exe
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let prefix = format!("{name}.bak");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(s) = file_name.to_str() else {
            continue;
        };
        let Some(idx) = s.strip_prefix(&prefix).and_then(|r| r.parse::<u32>().ok()) else {
            continue;
        };
        if idx as usize >= keep {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_addr_maps_wildcards_to_loopback() {
        assert_eq!(health_addr("0.0.0.0:8081"), "127.0.0.1:8081");
        assert_eq!(health_addr(":8081"), "127.0.0.1:8081");
        assert_eq!(health_addr("[::]:8081"), "127.0.0.1:8081");
        assert_eq!(health_addr("127.0.0.1:9000"), "127.0.0.1:9000");
    }

    #[test]
    fn restore_and_prune_backups() {
        let dir = std::env::temp_dir().join(format!(
            "pierce-init-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("pierce-client");
        std::fs::write(&exe, b"new").unwrap();
        let bak = dir.join("pierce-client.bak0");
        std::fs::write(&bak, b"old").unwrap();
        std::fs::write(dir.join("pierce-client.bak1"), b"older").unwrap();
        restore_binary(&bak, &exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
        prune_backups(&exe, 1);
        assert!(bak.exists());
        assert!(!dir.join("pierce-client.bak1").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
