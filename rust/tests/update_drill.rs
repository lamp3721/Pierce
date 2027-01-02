//! Real self-update drill: fake manifest artifacts in a temp dir, the client's
//! own install path replaced, the replacement process started, and the
//! failure path rolled back to the previous binary.
//!
//! The binaries here are tiny shell scripts (a real one is exercised by
//! `cargo build --release` + the manual drill), so the test only proves the
//! mechanics: verify → extract → atomic replace → spawn → rollback.
#![cfg(unix)]

use std::collections::HashSet;
use std::io::{Cursor, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use zip::write::SimpleFileOptions;

use pierce_core::client_update::{
    apply_archive, replace_binary, restart_self, rollback, sha256_hex, target_id, ManifestArtifact,
    UpdateRunner, UpdateState,
};
use tokio_util::sync::CancellationToken;

const T: Duration = Duration::from_secs(30);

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
    tgz_kind(name, body, "client")
}

fn tgz_kind(name: &str, body: &[u8], kind: &str) -> Vec<u8> {
    let manifest = format!(
        r#"{{"package":"pierce","kind":"{kind}","version":"v9.9.9","target":"{}","files":["pierce-client"]}}"#,
        target_id()
    );
    let mut t = tar_entry("manifest.json", manifest.as_bytes());
    t.extend(tar_entry(name, body));
    t.extend(std::iter::repeat(0u8).take(1024));
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(&t).unwrap();
    enc.finish().unwrap()
}

fn zip_kind(kind: &str, body: &[u8]) -> Vec<u8> {
    let manifest = format!(
        r#"{{"package":"pierce","kind":"{kind}","version":"v9.9.9","target":"{}","files":["pierce-client"]}}"#,
        target_id()
    );
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, entry) in [
        ("pkg/manifest.json", manifest.as_bytes()),
        ("pkg/pierce-client", body),
    ] {
        w.start_file(name, SimpleFileOptions::default().unix_permissions(0o755))
            .unwrap();
        w.write_all(entry).unwrap();
    }
    w.finish().unwrap().into_inner()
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

// ---------------------------------------------------------------------------
// End-to-end: the server pushes a release over CONFIG
// ---------------------------------------------------------------------------

/// Allocate a TCP port never handed out before in this process and currently
/// bindable. The probe is still a TOCTOU window (see `integration.rs`), so the
/// stack start retries the apply with fresh ports when it loses the race.
fn free_port() -> u16 {
    static USED: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let used = USED.get_or_init(|| Mutex::new(HashSet::new()));
    let base = 20_000u32 + (std::process::id() % 400) * 100;
    for _ in 0..200 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed) as u32;
        let cand = (20_000 + (base - 20_000 + n) % 40_000) as u16;
        {
            let mut set = used.lock().unwrap_or_else(|e| e.into_inner());
            if !set.insert(cand) {
                continue;
            }
        }
        if std::net::TcpListener::bind(("127.0.0.1", cand)).is_ok() {
            return cand;
        }
    }
    panic!("free_port: no free port in 200 attempts");
}

struct Stack {
    server: Child,
    control: PathBuf,
    gateway_port: u16,
    tunnel_port: u16,
}

impl Drop for Stack {
    fn drop(&mut self) {
        let _ = self.server.start_kill();
    }
}

impl Stack {
    async fn start(dir: &Path) -> Stack {
        let control = dir.join("control.sock");
        let server = Command::new(env!("CARGO_BIN_EXE_pierce-server"))
            .args([
                "--control",
                &format!("unix:{}", control.display()),
                "--log-level",
                "warn",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn pierce-server");
        let deadline = tokio::time::Instant::now() + T;
        while UnixStream::connect(&control).await.is_err() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "server control socket never appeared"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let mut stack = Stack {
            server,
            control,
            gateway_port: 0,
            tunnel_port: 0,
        };
        let mut last = String::new();
        for attempt in 1..=3 {
            let gw = free_port();
            let tun = free_port();
            let resp = stack
                .call(json!({"op":"apply","config": {
                    "tunnel_listen": [format!("127.0.0.1:{tun}")],
                    "public_listen": [format!("127.0.0.1:{gw}")],
                    "heartbeat_sec": 1,
                    "clients": [{"id":"upd","token":"t"}],
                    "tunnels": []
                }}))
                .await;
            if resp["ok"] == true {
                stack.gateway_port = gw;
                stack.tunnel_port = tun;
                return stack;
            }
            let code = resp["error"]["code"].as_str().unwrap_or("");
            let msg = resp["error"]["message"].as_str().unwrap_or("");
            last = resp["error"].to_string();
            if !(code == "bind_failed" && msg.contains("Address already in use")) {
                panic!("apply failed: {last}");
            }
            eprintln!("update_drill: bind race on attempt {attempt}: {last}");
        }
        panic!("apply failed after 3 attempts: {last}");
    }

    async fn call(&self, req: Value) -> Value {
        let stream = UnixStream::connect(&self.control)
            .await
            .expect("connect control");
        let (rd, mut wr) = stream.into_split();
        let mut line = serde_json::to_string(&req).unwrap();
        line.push('\n');
        wr.write_all(line.as_bytes()).await.unwrap();
        let mut reader = BufReader::new(rd);
        loop {
            let mut buf = String::new();
            let n = timeout(Duration::from_secs(5), reader.read_line(&mut buf))
                .await
                .expect("control response timeout")
                .unwrap();
            assert!(n > 0, "control socket closed");
            let v: Value = serde_json::from_str(buf.trim()).unwrap();
            if v.get("ok").is_some() {
                return v;
            }
        }
    }

    async fn apply(&self, cfg: Value) {
        let resp = self.call(json!({"op":"apply","config": cfg})).await;
        assert_eq!(resp["ok"], true, "apply failed: {resp}");
    }

    async fn stats(&self) -> Value {
        let resp = self.call(json!({"op":"stats"})).await;
        assert_eq!(resp["ok"], true);
        resp["stats"].clone()
    }

    async fn wait_online(&self) {
        let deadline = tokio::time::Instant::now() + T;
        loop {
            if self.stats().await["clients"]["upd"]["online"] == true {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "client never came online"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

fn client_toml(dir: &Path, tunnel_port: u16) -> PathBuf {
    let path = dir.join("client.toml");
    let body = format!(
        "server    = \"127.0.0.1:{tunnel_port}\"
client_id = \"upd\"
token     = \"t\"
pool      = 2
pool_max  = 4
"
    );
    std::fs::write(&path, body).unwrap();
    path
}

/// One raw HTTP request on the local WebUI; returns `(status, body)`.
async fn web_call(port: u16, request: &[u8]) -> (u16, Vec<u8>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect webui");
    stream.write_all(request).await.unwrap();
    let mut out = Vec::new();
    timeout(Duration::from_secs(10), stream.read_to_end(&mut out))
        .await
        .expect("webui response timeout")
        .unwrap();
    let pos = out
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(out.len());
    let head = String::from_utf8_lossy(&out[..pos]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    (status, out.get(pos + 4..).unwrap_or(&[]).to_vec())
}

async fn wait_webui(port: u16) {
    let deadline = tokio::time::Instant::now() + T;
    loop {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            // Let the listener enter its accept loop before the first request.
            tokio::time::sleep(Duration::from_millis(30)).await;
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "client webui never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn upload_body(port: u16, filename: &str, body: &[u8]) -> (u16, Value) {
    upload_body_force(port, filename, body, false).await
}

async fn upload_body_force(port: u16, filename: &str, body: &[u8], force: bool) -> (u16, Value) {
    let force_q = if force { "&force=1" } else { "" };
    let head = format!(
        "POST /api/update/upload?name={}{} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        filename,
        force_q,
        body.len()
    );
    let mut req = head.into_bytes();
    req.extend_from_slice(body);
    let (status, raw) = web_call(port, &req).await;
    let value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    (status, value)
}

async fn upload_oversize(port: u16) -> u16 {
    let head = format!(
        "POST /api/update/upload?name=x.tar.gz HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        pierce_core::client_update::MAX_UPLOAD + 1
    );
    let (status, _) = web_call(port, head.as_bytes()).await;
    status
}

/// CA + leaf for the local HTTPS server (the client trusts it through
/// `PIERCE_UPDATE_CA_FILE`, exactly like a private release mirror).
fn tls_material() -> (String, TlsAcceptor) {
    pierce_core::tls::init_crypto_provider();
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut ca_params = rcgen::CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "pierce-drill-ca");
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();

    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let leaf_params = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    let leaf = leaf_params.signed_by(&leaf_key, &ca_cert, &ca_key).unwrap();

    let certs = vec![rustls::pki_types::CertificateDer::from(leaf.der().to_vec())];
    let key = rustls::pki_types::PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap();
    #[allow(deprecated)] // ring provider, like the rest of the crate
    let cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("server tls config");
    (ca_cert.pem(), TlsAcceptor::from(Arc::new(cfg)))
}

/// One-file HTTPS server: any GET is answered with `body`.
async fn serve_archive(acceptor: TlsAcceptor, body: Vec<u8>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            let body = body.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = tls.write_all(resp.as_bytes()).await;
                let _ = tls.write_all(&body).await;
                let _ = tls.flush().await;
            });
        }
    });
    port
}

/// A directive for a release that is *not* newer than the running binary:
/// the client acknowledges it and must not restart.
/// The install-side guard is the hard guarantee: even a directive that points
/// at a valid, sha-matching archive must not touch the binary when the package
/// says it is a server package.
#[tokio::test]
async fn config_directive_rejects_a_server_package_for_the_client() {
    let dir = tmp_dir("serverpkg");
    let exe = dir.join("pierce-client");
    std::fs::copy(env!("CARGO_BIN_EXE_pierce-client"), &exe).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let original = std::fs::read(&exe).unwrap();

    // A well-formed client archive except for the package kind.
    let archive = tgz_kind("pierce-client", b"#!/bin/sh\nexit 0\n", "server");
    let (ca_pem, acceptor) = tls_material();
    let ca_file = dir.join("ca.pem");
    std::fs::write(&ca_file, &ca_pem).unwrap();
    let port = serve_archive(acceptor, archive.clone()).await;

    let stack = Stack::start(&dir).await;
    let cfg = client_toml(&dir, stack.tunnel_port);
    let client = Command::new(&exe)
        .args([
            "--config",
            &cfg.to_string_lossy(),
            "--webui-listen",
            "127.0.0.1:0",
        ])
        .env("PIERCE_UPDATE_CA_FILE", &ca_file)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn client");
    stack.wait_online().await;

    stack
        .apply(json!({
            "tunnel_listen": [format!("127.0.0.1:{}", stack.tunnel_port)],
            "public_listen": [format!("127.0.0.1:{}", stack.gateway_port)],
            "heartbeat_sec": 1,
            "clients": [{
                "id": "upd",
                "token": "t",
                "update": {
                    "version": "v9.9.9",
                    "url": format!("https://127.0.0.1:{port}/pierce-client-v9.9.9.tar.gz"),
                    "sha256": sha256_hex(&archive),
                    "size": archive.len(),
                    "timeout_sec": 60,
                    "force": true
                }
            }],
            "tunnels": []
        }))
        .await;

    // The failure is reported through the existing status/STATS channel.
    let deadline = tokio::time::Instant::now() + T;
    let status: Value = loop {
        let st = std::fs::read_to_string(dir.join("update_state.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok());
        if let Some(st) = &st {
            if st["state"] == "failed" {
                break st.clone();
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "client never reported the rejected update: {st:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let error = status["last_error"].as_str().unwrap_or_default();
    assert!(
        error.contains("server 包") && error.contains("不能更新客户端"),
        "unexpected failure reason: {error}"
    );

    // No binary replacement, no backup, no pending marker.
    assert_eq!(
        std::fs::read(&exe).unwrap(),
        original,
        "the client binary must be untouched"
    );
    assert!(
        !dir.join("pierce-client.bak0").exists(),
        "a rejected package must not rotate a backup"
    );
    assert!(
        !dir.join("client_update.json").exists(),
        "a rejected package must not write the restart marker"
    );
    drop(client);
}

/// Local page upload: the raw-body endpoint installs a valid client package and
/// hands off to the launcher exactly like a server directive.
#[tokio::test]
async fn webui_upload_installs_a_client_package_and_restarts() {
    let dir = tmp_dir("upload");
    let exe = dir.join("pierce-client");
    std::fs::copy(env!("CARGO_BIN_EXE_pierce-client"), &exe).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let original = std::fs::read(&exe).unwrap();
    let webui_port = free_port();
    let cfg = client_toml(&dir, free_port());
    let mut client = Command::new(&exe)
        .args([
            "--config",
            &cfg.to_string_lossy(),
            "--webui-listen",
            &format!("127.0.0.1:{webui_port}"),
        ])
        .env("PIERCE_SUPERVISED", "1")
        .env("PIERCE_DEPLOY", "bare")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn client");
    wait_webui(webui_port).await;

    // Oversized Content-Length is rejected before reading the body.
    assert_eq!(upload_oversize(webui_port).await, 413);

    let body = b"#!/bin/sh\nexit 0\n";
    let archive = tgz("pierce-client", body);
    let expected_sha = sha256_hex(&archive);
    let (status, resp) = upload_body(webui_port, "pierce-client-v9.9.9.tar.gz", &archive).await;
    assert_eq!(status, 202, "{resp}");
    let upload = &resp["upload"];
    assert_eq!(upload["version"], "v9.9.9", "{resp}");
    assert_eq!(upload["target"], target_id(), "{resp}");
    assert_eq!(upload["sha256"], expected_sha, "{resp}");
    assert_eq!(upload["size"], archive.len() as u64, "{resp}");
    assert_eq!(upload["filename"], "pierce-client-v9.9.9.tar.gz");
    assert_eq!(upload["restarting"], true, "{resp}");

    // Supervised install: binary replaced + backup + pending marker, then the
    // process exits 76 so the launcher owns the restart.
    assert_eq!(std::fs::read(&exe).unwrap(), body);
    assert_eq!(
        std::fs::read(dir.join("pierce-client.bak0")).unwrap(),
        original
    );
    let deadline = tokio::time::Instant::now() + T;
    while !dir.join("client_update.json").exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "supervised upload never wrote the restart marker"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Supervised upload exits 76 after flushing the 202.
    while client.try_wait().expect("poll client").is_none() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "client did not exit 76 after the supervised upload"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // The result is durable before restart, and a fresh page/process reads it.
    let recorded: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("update_state.json")).unwrap())
            .expect("update_state.json");
    assert_eq!(recorded["state"], "updated", "{recorded}");
    assert_eq!(recorded["version"], "v9.9.9", "{recorded}");

    let verify_port = free_port();
    let fresh = Command::new(env!("CARGO_BIN_EXE_pierce-client"))
        .args([
            "--config",
            &cfg.to_string_lossy(),
            "--webui-listen",
            &format!("127.0.0.1:{verify_port}"),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn fresh client");
    wait_webui(verify_port).await;
    let req = b"GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    let (status, raw) = web_call(verify_port, req).await;
    assert_eq!(status, 200);
    let value: Value = serde_json::from_slice(&raw).expect("status json");
    assert_eq!(value["update"]["state"], "updated", "{value}");
    assert_eq!(value["update"]["version"], "v9.9.9", "{value}");
    drop(fresh);
    drop(client);
}

#[tokio::test]
async fn container_zip_upload_requires_force_and_reports_status() {
    let dir = tmp_dir("upload-zip");
    let exe = dir.join("pierce-client");
    std::fs::copy(env!("CARGO_BIN_EXE_pierce-client"), &exe).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let webui_port = free_port();
    let cfg = client_toml(&dir, free_port());
    let mut client = Command::new(&exe)
        .args([
            "--config",
            &cfg.to_string_lossy(),
            "--webui-listen",
            &format!("127.0.0.1:{webui_port}"),
        ])
        // This drill exercises the container path; CI runners are not in a
        // container, so force the deployment kind instead of relying on
        // /.dockerenv.
        .env("PIERCE_DEPLOY", "container")
        .env("PIERCE_SUPERVISED", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn client");
    wait_webui(webui_port).await;

    let req = b"GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    let (status, raw) = web_call(webui_port, req).await;
    assert_eq!(status, 200);
    let value: Value = serde_json::from_slice(&raw).expect("status json");
    assert_eq!(value["container"], true, "{value}");
    assert_eq!(value["deploy"], "container", "{value}");
    assert_eq!(value["target"], target_id(), "{value}");

    let body = b"#!/bin/sh\nexit 0\n";
    let archive = zip_kind("client", body);
    let (status, resp) = upload_body(webui_port, "pierce-client-v9.9.9.zip", &archive).await;
    assert_eq!(status, 400, "{resp}");
    assert_eq!(resp["error"]["code"], "container_upload_disabled", "{resp}");
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("容器"),
        "{resp}"
    );

    let server_zip = zip_kind("server", body);
    let (status, resp) =
        upload_body_force(webui_port, "server-v9.9.9.zip", &server_zip, true).await;
    assert_eq!(status, 400, "{resp}");
    assert_eq!(resp["error"]["code"], "wrong_package_kind", "{resp}");

    let (status, resp) =
        upload_body_force(webui_port, "pierce-client-v9.9.9.zip", &archive, true).await;
    assert_eq!(status, 202, "{resp}");
    assert_eq!(resp["upload"]["force"], true, "{resp}");
    assert!(
        resp["upload"]["note"]
            .as_str()
            .unwrap_or("")
            .contains("临时"),
        "{resp}"
    );
    assert_eq!(std::fs::read(&exe).unwrap(), body);

    let deadline = tokio::time::Instant::now() + T;
    while !dir.join("client_update.json").exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "zip upload never wrote the restart marker"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    while client.try_wait().expect("poll client").is_none() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "client did not exit 76 after the zip upload"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let recorded: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("update_state.json")).unwrap())
            .expect("update_state.json");
    assert_eq!(recorded["state"], "updated", "{recorded}");
    assert!(
        recorded["note"].as_str().unwrap_or("").contains("临时"),
        "container note missing: {recorded}"
    );
    drop(client);
}

#[tokio::test]
async fn config_directive_is_acknowledged_over_stats_without_restarting() {
    let dir = tmp_dir("push-equal");
    let stack = Stack::start(&dir).await;
    let cfg = client_toml(&dir, stack.tunnel_port);
    let mut client = Command::new(env!("CARGO_BIN_EXE_pierce-client"))
        .args([
            "--config",
            &cfg.to_string_lossy(),
            "--webui-listen",
            "127.0.0.1:0",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn client");
    stack.wait_online().await;

    let same = format!("v{}", pierce_core::CLIENT_VERSION);
    stack
        .apply(json!({
            "tunnel_listen": [format!("127.0.0.1:{}", stack.tunnel_port)],
            "public_listen": [format!("127.0.0.1:{}", stack.gateway_port)],
            "heartbeat_sec": 1,
            "clients": [{
                "id": "upd",
                "token": "t",
                "update": {
                    "version": same,
                    "url": "https://127.0.0.1:1/never-fetched.tar.gz",
                    "sha256": "00".repeat(32),
                    "size": 0,
                    "timeout_sec": 30,
                    "force": true
                }
            }],
            "tunnels": []
        }))
        .await;

    let deadline = tokio::time::Instant::now() + T;
    loop {
        let st = stack.stats().await;
        let report = &st["clients"]["upd"]["update"];
        if report["state"] == "updated" {
            // The client names the release it really runs.
            assert_eq!(report["target_version"], pierce_core::CLIENT_VERSION);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no update report in stats: {st}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Not restarted: the same process is still there and nothing was replaced.
    assert!(
        client.try_wait().unwrap().is_none(),
        "a non-newer directive must not restart the client"
    );
    assert!(
        !dir.join("update_state.json").exists() || {
            let s = std::fs::read_to_string(dir.join("update_state.json")).unwrap();
            !s.contains("updating")
        }
    );
    let _ = client.start_kill();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A real push: directive → download → sha256 → replace → restart, on a
/// client binary copied into the test dir (the build output stays intact).
#[tokio::test]
async fn config_directive_replaces_the_binary_and_restarts_the_process() {
    let dir = tmp_dir("push");
    let exe = dir.join("pierce-client");
    let marker = dir.join("restarted-marker");
    std::fs::copy(env!("CARGO_BIN_EXE_pierce-client"), &exe).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let original = std::fs::read(&exe).unwrap();

    // The "release": a shell script that proves it ran and stays alive long
    // enough to pass the 5 s grace period.
    let body = format!(
        "#!/bin/sh\necho restarted > '{}'\nexec sleep 8\n",
        marker.display()
    );
    let archive = tgz("pierce-client", body.as_bytes());
    let (ca_pem, acceptor) = tls_material();
    let ca_file = dir.join("ca.pem");
    std::fs::write(&ca_file, &ca_pem).unwrap();
    let port = serve_archive(acceptor, archive.clone()).await;

    let stack = Stack::start(&dir).await;
    let cfg = client_toml(&dir, stack.tunnel_port);
    let mut client = Command::new(&exe)
        .args([
            "--config",
            &cfg.to_string_lossy(),
            "--webui-listen",
            "127.0.0.1:0",
        ])
        .env("PIERCE_UPDATE_CA_FILE", &ca_file)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn client");
    stack.wait_online().await;

    stack
        .apply(json!({
            "tunnel_listen": [format!("127.0.0.1:{}", stack.tunnel_port)],
            "public_listen": [format!("127.0.0.1:{}", stack.gateway_port)],
            "heartbeat_sec": 1,
            "clients": [{
                "id": "upd",
                "token": "t",
                "update": {
                    "version": "v9.9.9",
                    "url": format!("https://127.0.0.1:{port}/pierce-client-v9.9.9.tar.gz"),
                    "sha256": sha256_hex(&archive),
                    "size": archive.len(),
                    "timeout_sec": 60,
                    "force": true
                }
            }],
            "tunnels": []
        }))
        .await;

    // The replacement process ran.
    let deadline = tokio::time::Instant::now() + T;
    while !marker.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the replacement process never started"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Installed and backed up.
    assert_eq!(std::fs::read(&exe).unwrap(), body.as_bytes());
    let bak = dir.join("pierce-client.bak0");
    assert!(bak.exists(), "the previous binary must be kept");
    assert_eq!(std::fs::read(&bak).unwrap(), original);

    // `updated` is only recorded once the replacement survived the grace
    // period, so wait for the state to leave `updating`.
    let deadline = tokio::time::Instant::now() + T;
    let status: Value = loop {
        let st: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("update_state.json")).unwrap())
                .expect("status file");
        if st["state"] != "updating" {
            break st;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the update never settled: {st}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(status["state"], "updated", "{status}");
    assert_eq!(status["latest_version"], "v9.9.9");

    // The old process handed over and exited.
    let deadline = tokio::time::Instant::now() + T;
    loop {
        if client.try_wait().unwrap().is_some() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the replaced client process never exited"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = std::fs::remove_dir_all(&dir);
}
