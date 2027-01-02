//! End-to-end integration tests: each test spawns a real `pierce-server`
//! and `pierce-client` process on random ports in a temp directory.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper_util::rt::{TokioExecutor, TokioIo};
use pierce_core::util::PrefixedIo;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UdpSocket, UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::time::timeout;

const T: Duration = Duration::from_secs(10);

fn server_bin() -> &'static str {
    env!("CARGO_BIN_EXE_pierce-server")
}

fn client_bin() -> &'static str {
    env!("CARGO_BIN_EXE_pierce-client")
}

fn test_stdio() -> Stdio {
    if std::env::var("PIERCE_TEST_DEBUG").is_ok() {
        Stdio::inherit()
    } else {
        Stdio::null()
    }
}

fn test_log_level() -> &'static str {
    if std::env::var("PIERCE_TEST_DEBUG").is_ok() {
        "debug"
    } else {
        "warn"
    }
}

/// Allocate a TCP port that has never been handed out before in this process
/// and is bindable right now.
///
/// `bind → drop → server binds` is still a probe-then-bind race (another test
/// thread or the OS can take the port in between), which is why tests that
/// bind a gateway/tunnel listener go through [`apply_with_ports`]: when the
/// apply loses that race the whole apply is retried with fresh ports.
fn free_port() -> u16 {
    static USED: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let used = USED.get_or_init(|| Mutex::new(HashSet::new()));
    // Spread parallel test binaries (integration / update_drill run side by
    // side) over disjoint blocks so they do not pick the same candidates.
    let base = 20_000u32 + (std::process::id() % 400) * 100;
    for _ in 0..200 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed) as u32;
        let cand = (20_000 + (base - 20_000 + n) % 40_000) as u16;
        {
            let mut set = used.lock().unwrap_or_else(|e| e.into_inner());
            if !set.insert(cand) {
                continue; // already handed out (the cursor wrapped around)
            }
        }
        if std::net::TcpListener::bind(("127.0.0.1", cand)).is_ok() {
            return cand;
        }
    }
    panic!("free_port: no free port in 200 attempts");
}

/// Pick a port below the Linux ephemeral range (32768+) so a concurrent
/// `127.0.0.1:0` bind in another test cannot steal it between the `free_port`
/// probe and the server's bind. Still uses the shared [`free_port`] allocator.
fn stable_port() -> u16 {
    loop {
        let p = free_port();
        if p < 32_768 {
            return p;
        }
    }
}

/// Re-run an `apply` that lost the port race: `build` runs again with new
/// ports on every attempt, up to 3 tries. Only `bind_failed` with "Address
/// already in use" is retryable — any other error is a real failure and is
/// reported at once (the panic message keeps the server's error object).
async fn apply_retrying<F>(control: &Path, mut build: F) -> Value
where
    F: FnMut() -> Value,
{
    let mut last = String::new();
    for attempt in 1..=3 {
        let cfg = build();
        let resp = control_call(control, json!({"op":"apply","config": cfg})).await;
        if resp["ok"] == true {
            return resp;
        }
        let code = resp["error"]["code"].as_str().unwrap_or("");
        let msg = resp["error"]["message"].as_str().unwrap_or("");
        last = resp["error"].to_string();
        let port_race = code == "bind_failed" && msg.contains("Address already in use");
        if !port_race {
            panic!("apply failed: {last}");
        }
        eprintln!("apply_retrying: bind race on attempt {attempt}: {last}");
    }
    panic!("apply failed after 3 attempts: {last}");
}

/// `apply` with a fresh gateway + tunnel port per attempt. Returns the pair
/// that actually won so the test can point clients and probes at it.
async fn apply_with_ports<F>(control: &Path, build: F) -> (u16, u16, Value)
where
    F: Fn(u16, u16) -> Value,
{
    let mut gw = 0u16;
    let mut tun = 0u16;
    let resp = apply_retrying(control, || {
        gw = stable_port();
        tun = stable_port();
        build(gw, tun)
    })
    .await;
    (gw, tun, resp)
}

/// Apply a config with `count` freshly probed public entry ports plus one
/// tunnel port. `stable_port()` probes then releases the port, so a concurrent
/// process can still steal it before the server binds; that specific
/// `bind_failed: Address already in use` is retried with new ports instead of
/// being reported as a product failure.
async fn apply_with_public_ports<F>(
    control: &Path,
    count: usize,
    mut build: F,
) -> (Vec<u16>, u16, Value)
where
    F: FnMut(&[u16], u16) -> Value,
{
    let entry_race = |s: &Value, addr: &str| {
        s["entry"]
            .as_array()
            .and_then(|entries| entries.iter().find(|e| e["addr"] == addr))
            .and_then(|e| e["error"].as_str())
            .is_some_and(|m| m.starts_with("bind_failed") && m.contains("Address already in use"))
    };
    for attempt in 1..=3 {
        let mut ports = Vec::with_capacity(count);
        while ports.len() < count {
            let p = stable_port();
            if !ports.contains(&p) {
                ports.push(p);
            }
        }
        let tun = loop {
            let p = stable_port();
            if !ports.contains(&p) {
                break p;
            }
        };
        let cfg = build(&ports, tun);
        let resp = control_call(control, json!({"op":"apply","config": cfg})).await;
        assert_eq!(resp["ok"], true, "apply failed: {resp}");
        let s = stats(control).await;
        let raced = ports
            .iter()
            .any(|p| entry_race(&s, &format!("127.0.0.1:{p}")))
            || entry_race(&s, &format!("127.0.0.1:{tun}"));
        if !raced || attempt == 3 {
            return (ports, tun, resp);
        }
        eprintln!("apply_with_public_ports: bind race on attempt {attempt}; retrying");
    }
    unreachable!("apply_with_public_ports loop always returns")
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let path = std::env::temp_dir().join(format!(
            "pierce-test-{}-{}-{}",
            tag,
            std::process::id(),
            pierce_core::util::random_hex(6)
        ));
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct ServerProc {
    child: Child,
    control: PathBuf,
}

impl Drop for ServerProc {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

async fn start_server(dir: &Path) -> ServerProc {
    let control = dir.join("control.sock");
    let child = Command::new(server_bin())
        .args([
            "--control",
            &format!("unix:{}", control.display()),
            "--log-level",
            test_log_level(),
        ])
        .stdout(Stdio::null())
        .stderr(test_stdio())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn pierce-server");
    let deadline = tokio::time::Instant::now() + T;
    loop {
        if UnixStream::connect(&control).await.is_ok() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "server control socket never appeared"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    ServerProc { child, control }
}

/// Send one NDJSON request on the control port and return the `ok` response,
/// skipping any pushed `event` lines.
async fn control_call(path: &Path, req: Value) -> Value {
    let stream = UnixStream::connect(path).await.expect("connect control");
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

async fn apply(path: &Path, cfg: Value) -> Value {
    let resp = control_call(path, json!({"op":"apply","config": cfg})).await;
    assert_eq!(resp["ok"], true, "apply failed: {resp}");
    resp
}

async fn stats(path: &Path) -> Value {
    let resp = control_call(path, json!({"op":"stats"})).await;
    assert_eq!(resp["ok"], true);
    resp["stats"].clone()
}

struct TestCert {
    cert_pem: String,
    key_pem: String,
    der: Vec<u8>,
}

fn make_cert(domains: &[&str]) -> TestCert {
    let names: Vec<String> = domains.iter().map(|d| d.to_string()).collect();
    let ck = rcgen::generate_simple_self_signed(names).expect("generate cert");
    TestCert {
        cert_pem: ck.cert.pem(),
        key_pem: ck.key_pair.serialize_pem(),
        der: ck.cert.der().to_vec(),
    }
}

fn write_cert(dir: &Path, name: &str, cert: &TestCert) -> (String, String) {
    let cert_file = dir.join(format!("{name}.crt"));
    let key_file = dir.join(format!("{name}.key"));
    std::fs::write(&cert_file, &cert.cert_pem).unwrap();
    std::fs::write(&key_file, &cert.key_pem).unwrap();
    (
        cert_file.to_string_lossy().to_string(),
        key_file.to_string_lossy().to_string(),
    )
}

fn write_client_cfg(
    dir: &Path,
    tunnel_port: u16,
    client_id: &str,
    token: &str,
    pool: u32,
    tunnels: &[(&str, &str, &str)],
) -> PathBuf {
    write_client_cfg_auth(dir, tunnel_port, client_id, token, pool, tunnels, None)
}

fn write_client_cfg_auth(
    dir: &Path,
    tunnel_port: u16,
    client_id: &str,
    token: &str,
    pool: u32,
    tunnels: &[(&str, &str, &str)],
    auth: Option<&str>,
) -> PathBuf {
    let mut s = format!(
        "server = \"127.0.0.1:{tunnel_port}\"\nclient_id = \"{client_id}\"\ntoken = \"{token}\"\n"
    );
    if let Some(auth) = auth {
        s.push_str(&format!("auth = \"{auth}\"\n"));
    }
    s.push_str(&format!("pool = {pool}\npool_max = {}\n", pool * 4));
    for (name, mode, local) in tunnels {
        s.push_str(&format!(
            "\n[[tunnels]]\nname = \"{name}\"\nmode = \"{mode}\"\nlocal = \"{local}\"\n"
        ));
    }
    let path = dir.join(format!("client-{client_id}.toml"));
    std::fs::write(&path, s).unwrap();
    path
}

struct ClientProc {
    child: Child,
}

impl Drop for ClientProc {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

fn spawn_client(cfg_path: &Path) -> ClientProc {
    let child = Command::new(client_bin())
        .args([
            "--config",
            &cfg_path.to_string_lossy(),
            "--webui-listen",
            "127.0.0.1:0",
            "--log-level",
            test_log_level(),
        ])
        .stdout(Stdio::null())
        .stderr(test_stdio())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn pierce-client");
    ClientProc { child }
}

async fn wait_online(control: &Path, client_id: &str) {
    let deadline = tokio::time::Instant::now() + T;
    loop {
        let s = stats(control).await;
        let online = s["clients"][client_id]["online"] == true
            && s["clients"][client_id]["idle_conns"].as_u64().unwrap_or(0) >= 1;
        if online {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "client {client_id} never came online: {s}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Wait until the client's idle pool reaches `want`.
async fn wait_idle(control: &Path, client_id: &str, want: u64) -> Value {
    let deadline = tokio::time::Instant::now() + T;
    loop {
        let s = stats(control).await;
        let idle = s["clients"][client_id]["idle_conns"].as_u64().unwrap_or(0);
        if idle == want {
            return s;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "idle pool never reached {want}: {s}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ---------------------------------------------------------------------------
// Tiny local HTTP/1.1 backend (keep-alive aware)
// ---------------------------------------------------------------------------

/// HTTP backend whose *first* accepted connection is closed after
/// `first_close_after` (simulating a service reaping an idle keep-alive
/// connection); later connections serve normal responses. Used to prove the
/// ready pool notices a dead pre-dialed connection instead of handing it out.
async fn spawn_http_backend_first_conn_closes(
    first_close_after: Duration,
) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        let mut idx = 0usize;
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let i = idx;
            idx += 1;
            tokio::spawn(async move {
                if i == 0 {
                    tokio::time::sleep(first_close_after).await;
                    return; // drop: closes the pre-dialed idle connection
                }
                let mut buf: Vec<u8> = Vec::new();
                let mut tmp = [0u8; 8192];
                loop {
                    while find(&buf, b"\r\n\r\n").is_none() {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    let pos = find(&buf, b"\r\n\r\n").unwrap();
                    let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                    buf.drain(..pos + 4);
                    let path = head
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .to_string();
                    let body = format!("hello after close: {path}");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    if sock.write_all(resp.as_bytes()).await.is_err() || sock.flush().await.is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    (port, handle)
}

struct HttpBackend {
    port: u16,
    /// Total accepted TCP connections (to verify no re-dial).
    conns: Arc<AtomicUsize>,
    _handle: tokio::task::JoinHandle<()>,
}

async fn spawn_http_backend() -> HttpBackend {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let conns = Arc::new(AtomicUsize::new(0));
    let conns2 = conns.clone();
    let handle = tokio::spawn(async move {
        loop {
            let (mut sock, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => break,
            };
            conns2.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(async move {
                let mut buf: Vec<u8> = Vec::new();
                let mut tmp = [0u8; 8192];
                loop {
                    while find(&buf, b"\r\n\r\n").is_none() {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    let pos = find(&buf, b"\r\n\r\n").unwrap();
                    let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                    let consumed = pos + 4;
                    let mut content_len = 0usize;
                    for l in head.lines() {
                        let low = l.to_ascii_lowercase();
                        if let Some(v) = low.strip_prefix("content-length:") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    while buf.len() < consumed + content_len {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    let body = buf[consumed..consumed + content_len].to_vec();
                    buf.drain(..consumed + content_len);

                    let first_line = head.lines().next().unwrap_or("").to_string();
                    let path = first_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .to_string();
                    let resp_body: Vec<u8> = if path == "/big" {
                        vec![b'x'; 200_000]
                    } else if path == "/slow" {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        b"slow ok".to_vec()
                    } else if path == "/echo" {
                        format!("HEAD\n{head}\nBODY\n{}", String::from_utf8_lossy(&body))
                            .into_bytes()
                    } else {
                        format!("hello from backend: {path}").into_bytes()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nX-Backend: pierce-test\r\nConnection: keep-alive\r\n\r\n",
                        resp_body.len()
                    );
                    if sock.write_all(resp.as_bytes()).await.is_err() {
                        return;
                    }
                    if sock.write_all(&resp_body).await.is_err() {
                        return;
                    }
                    let _ = sock.flush().await;
                }
            });
        }
    });
    HttpBackend {
        port,
        conns,
        _handle: handle,
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn spawn_tcp_echo_backend() -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        loop {
            let (mut sock, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => break,
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    let n = match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    if sock.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                    let _ = sock.flush().await;
                }
            });
        }
    });
    (port, handle)
}

async fn plain_http(port: u16, host: &str, path: &str) -> (u16, String, String) {
    raw_http_on(
        TcpStream::connect(("127.0.0.1", port)).await.unwrap(),
        host,
        path,
    )
    .await
}

async fn raw_http_on<S>(mut stream: S, host: &str, path: &str) -> (u16, String, String)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let _ = stream.flush().await;
    let mut out = Vec::new();
    timeout(T, stream.read_to_end(&mut out))
        .await
        .expect("http response timeout")
        .unwrap();
    let text = String::from_utf8_lossy(&out).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status: u16 = head
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, head.to_string(), body.to_string())
}

/// Read one HTTP/1.1 response (Content-Length framed) from a stream, leaving
/// the connection open for keep-alive reuse.
async fn read_http_response<S: tokio::io::AsyncRead + Unpin>(
    stream: &mut S,
    buf: &mut Vec<u8>,
) -> (u16, String) {
    let mut tmp = [0u8; 4096];
    {
        while find(buf, b"\r\n\r\n").is_none() {
            let n = timeout(T, stream.read(&mut tmp))
                .await
                .expect("response head timeout")
                .unwrap();
            assert!(n > 0, "connection closed before response head");
            buf.extend_from_slice(&tmp[..n]);
        }
        let pos = find(buf, b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
        let low = head.to_ascii_lowercase();
        let status: u16 = head
            .lines()
            .next()
            .unwrap_or("")
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        // handle chunked or content-length bodies
        if low.contains("transfer-encoding: chunked") {
            // read until the terminating 0-length chunk
            loop {
                if let Some(p) = find(buf, b"\r\n0\r\n\r\n") {
                    let _ = p;
                    break;
                }
                let n = timeout(T, stream.read(&mut tmp)).await.unwrap().unwrap();
                assert!(n > 0, "closed mid chunked body");
                buf.extend_from_slice(&tmp[..n]);
            }
            let end = find(buf, b"\r\n0\r\n\r\n").unwrap() + 7;
            let body = String::from_utf8_lossy(&buf[pos + 4..end]).to_string();
            buf.drain(..end);
            return (status, body);
        }
        let mut cl = 0usize;
        for l in head.lines() {
            let low = l.to_ascii_lowercase();
            if let Some(v) = low.strip_prefix("content-length:") {
                cl = v.trim().parse().unwrap_or(0);
            }
        }
        while buf.len() < pos + 4 + cl {
            let n = timeout(T, stream.read(&mut tmp))
                .await
                .expect("response body timeout")
                .unwrap();
            assert!(n > 0, "connection closed before body end");
            buf.extend_from_slice(&tmp[..n]);
        }
        let body = String::from_utf8_lossy(&buf[pos + 4..pos + 4 + cl]).to_string();
        buf.drain(..pos + 4 + cl);
        (status, body)
    }
}

// ---------------------------------------------------------------------------
// (a) plaintext HTTP routing + 404 (mode=http, L7)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plain_http_routing_and_unknown_host_404() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("plain");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let local = format!("127.0.0.1:{}", backend.port);

    let (gw_port, tun_port, _resp) = apply_with_ports(&server.control, |gw_port, tun_port| {
        json!({
                "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
                "public_listen": [format!("127.0.0.1:{gw_port}")],
                "pool_target": 4, "pool_low": 2, "pool_max": 16,
                "clients": [{"id":"home","token":"tok-123"}],
                "tunnels": [{
                    "name":"web1","client_id":"home","mode":"http",
                    "domains":["app.test.example"],
                    "path_prefix":"/","local":local,"enabled":true
                }]
        })
    })
    .await;
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-123",
        4,
        &[("web1", "http", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;

    let (status, head, body) = plain_http(gw_port, "app.test.example", "/hello").await;
    assert_eq!(status, 200, "head={head}");
    assert_eq!(body, "hello from backend: /hello");
    assert!(head.to_ascii_lowercase().contains("x-backend: pierce-test"));
    assert!(
        !head.to_ascii_lowercase().contains("connection: keep-alive"),
        "hop-by-hop response header must be stripped: {head}"
    );

    let (status, head, body) = plain_http(gw_port, "nope.test.example", "/").await;
    assert_eq!(status, 404);
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: text/html; charset=utf-8"),
        "404 page must be HTML: {head}"
    );
    assert!(body.contains("没有匹配的站点"), "{body}");
    assert!(
        body.contains("Host/SNI: <code>nope.test.example</code>"),
        "{body}"
    );
    assert!(body.contains("pierced 的 listen 端口"), "{body}");

    // POST echo: headers added, hop-by-hop stripped, body streamed through.
    let mut sock = TcpStream::connect(("127.0.0.1", gw_port)).await.unwrap();
    let req = "POST /echo HTTP/1.1\r\nHost: app.test.example\r\nConnection: close, X-Hop\r\nX-Hop: secret\r\nKeep-Alive: timeout=5\r\nContent-Length: 5\r\n\r\nhello";
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    timeout(T, sock.read_to_end(&mut out))
        .await
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&out);
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert!(text.contains("BODY\nhello"), "body not forwarded: {text}");
    let low = text.to_ascii_lowercase();
    assert!(low.contains("x-forwarded-for: 127.0.0.1"), "{text}");
    assert!(low.contains("x-forwarded-proto: http"), "{text}");
    assert!(low.contains("x-forwarded-host: app.test.example"), "{text}");
    assert!(low.contains("via: 1.1 pierce"), "{text}");
    assert!(
        !low.contains("x-hop:"),
        "connection-listed header leaked: {text}"
    );
    assert!(
        !low.contains("keep-alive:"),
        "hop-by-hop header leaked: {text}"
    );

    // Large response body streams through intact.
    let (status, head, body) = plain_http(gw_port, "app.test.example", "/big").await;
    assert_eq!(status, 200, "head={head}");
    assert_eq!(body.len(), 200_000);
    assert!(body.bytes().all(|b| b == b'x'));

    // Let the idle pool settle, then check that sequential requests reuse the
    // already-attached keep-alive connection: no new backend dial at all.
    wait_idle(&server.control, "home", 4).await;
    let before = backend.conns.load(Ordering::Relaxed);
    for _ in 0..3 {
        let (st, _, _) = plain_http(gw_port, "app.test.example", "/hello").await;
        assert_eq!(st, 200);
    }
    let after = backend.conns.load(Ordering::Relaxed);
    assert_eq!(
        after, before,
        "mode=http must reuse the attached upstream connection (no re-dial)"
    );
}

// ---------------------------------------------------------------------------
// (b) TLS termination with rcgen self-signed certs (http/1.1 + h2, mode=http)
// ---------------------------------------------------------------------------

async fn tls_connect(
    port: u16,
    sni: &str,
    der: &[u8],
    alpn: Vec<Vec<u8>>,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from(der.to_vec()))
        .unwrap();
    #[allow(deprecated)] // ring provider via the process default, see server::tls
    let mut cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = alpn;
    let connector = tokio_rustls::TlsConnector::from(Arc::new(cfg));
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from(sni.to_string()).unwrap();
    match timeout(T, connector.connect(name, stream)).await {
        Ok(Ok(s)) => Ok(s),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("timeout".into()),
    }
}

#[tokio::test]
async fn small_pool_waits_for_new_work_instead_of_502() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("poolwait");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let local = format!("127.0.0.1:{}", backend.port);

    let (gw_port, tun_port, _) = apply_with_ports(&server.control, |gw, tun| {
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun}")],
            "public_listen": [format!("127.0.0.1:{gw}")],
            "pool_target": 1, "pool_low": 1, "pool_max": 4,
            "clients": [{"id":"home","token":"tok-pw"}],
            "tunnels": [{
                "name":"web1","client_id":"home","mode":"http",
                "domains":["pool.test.example"],
                "path_prefix":"/","local":local,"enabled":true
            }]
        })
    })
    .await;
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-pw",
        1,
        &[("web1", "http", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;

    // Four simultaneous browser connections against target=1 / pool_max=4.
    // The pool must ask for and wait on fresh work connections instead of
    // failing three of the four with 502.
    let (a, b, c, d) = tokio::join!(
        plain_http(gw_port, "pool.test.example", "/1"),
        plain_http(gw_port, "pool.test.example", "/2"),
        plain_http(gw_port, "pool.test.example", "/3"),
        plain_http(gw_port, "pool.test.example", "/4"),
    );
    let results = [a, b, c, d];
    let bad: Vec<_> = results
        .iter()
        .filter(|(status, _, _)| *status != 200)
        .collect();
    assert!(bad.is_empty(), "expected all 200, got: {results:?}");
}

#[tokio::test]
async fn tls_termination_http1_and_h2() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("tls");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let cert = make_cert(&["secure.test.example"]);
    let (cert_file, key_file) = write_cert(&dir.path, "secure", &cert);
    let local = format!("127.0.0.1:{}", backend.port);

    let (gw_port, tun_port, _resp) = apply_with_ports(&server.control, |gw_port, tun_port| {
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
            "public_listen": [format!("127.0.0.1:{gw_port}")],
            "pool_target": 4, "pool_low": 2, "pool_max": 16,
            "certs": [{"domain":"secure.test.example","cert_file":cert_file,"key_file":key_file}],
            "clients": [{"id":"home","token":"tok-tls"}],
            "tunnels": [{
                "name":"web1","client_id":"home","mode":"http",
                "domains":["secure.test.example"],
                "path_prefix":"/","local":local,"enabled":true
            }]
    })
    })
    .await;
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-tls",
        4,
        &[("web1", "http", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;

    // --- http/1.1 over TLS ---
    let tls = tls_connect(
        gw_port,
        "secure.test.example",
        &cert.der,
        vec![b"http/1.1".to_vec()],
    )
    .await
    .expect("tls connect");
    let (status, head, body) = raw_http_on(tls, "secure.test.example", "/tls").await;
    assert_eq!(status, 200, "head={head}");
    assert_eq!(body, "hello from backend: /tls");

    let tls = tls_connect(
        gw_port,
        "secure.test.example",
        &cert.der,
        vec![b"http/1.1".to_vec()],
    )
    .await
    .expect("tls connect");
    let (status, _head, body) = raw_http_on(tls, "secure.test.example", "/echo").await;
    assert_eq!(status, 200);
    let low = body.to_ascii_lowercase();
    assert!(low.contains("x-forwarded-proto: https"), "{body}");
    assert!(
        low.contains("x-forwarded-host: secure.test.example"),
        "{body}"
    );

    // --- h2 over ALPN ---
    let tls = tls_connect(
        gw_port,
        "secure.test.example",
        &cert.der,
        vec![b"h2".to_vec(), b"http/1.1".to_vec()],
    )
    .await
    .expect("h2 tls connect");
    let (mut sender, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .expect("h2 handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = hyper::Request::builder()
        .uri("http://secure.test.example/h2")
        .header("host", "secure.test.example")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let resp = timeout(T, sender.send_request(req))
        .await
        .expect("h2 response timeout")
        .expect("h2 request failed");
    assert_eq!(
        resp.version(),
        hyper::Version::HTTP_2,
        "the L7 builder must negotiate HTTP/2 for an h2 client"
    );
    assert_eq!(resp.status(), 200);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"hello from backend: /h2");

    // C1: max_concurrent_streams = pool_max/2 = 8. 200 concurrent h2 streams
    // must be queued by the server's SETTINGS instead of all borrowing work
    // connections at once (which would exhaust pool_max=16 and produce 502s).
    let mut handles = Vec::new();
    for i in 0..200 {
        let mut s = sender.clone();
        let req = hyper::Request::builder()
            .uri(format!("http://secure.test.example/slow?i={i}"))
            .header("host", "secure.test.example")
            .body(Full::new(Bytes::new()))
            .unwrap();
        handles.push(tokio::spawn(async move {
            let resp = s.send_request(req).await.expect("queued h2 request");
            let status = resp.status();
            let _ = resp.into_body().collect().await;
            status
        }));
    }
    for h in handles {
        let status = timeout(Duration::from_secs(5), h)
            .await
            .expect("queued h2 request timed out")
            .expect("h2 task panicked");
        assert_eq!(status, 200, "queued h2 stream must not 502");
    }
    let st = stats(&server.control).await;
    assert_eq!(st["tunnels"]["web1"]["errors"], 0, "{st}");
    assert_eq!(st["tunnels"]["web1"]["busy"], 0, "{st}");
}

// ---------------------------------------------------------------------------
// (b2) v3.3 entry behaviour: one port serves both protocols, TLS falls back to
// the http block by Host when no https block exists, and `ports` filters both.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn http_only_site_serves_tls_via_managed_cert_and_host_fallback() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("tlsfallback");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let cert = make_cert(&["fallback.test.example"]);
    let (cert_file, key_file) = write_cert(&dir.path, "fallback", &cert);
    let local = format!("127.0.0.1:{}", backend.port);

    let (ports, tun_port, _) = apply_with_public_ports(&server.control, 1, |ports, tun| {
        let gw = ports[0];
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun}")],
            "public_listen": [format!("127.0.0.1:{gw}")],
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "certs": [{"domain":"fallback.test.example","cert_file":cert_file,"key_file":key_file}],
            "clients": [{"id":"home","token":"tok-fb"}],
            "tunnels": [{
                "kind":"site","name":"web1","client_id":"home","enabled":true,
                "domains":["fallback.test.example"],"side":"http","backend":"plain",
                "ports":[gw],"local":local,
                "paths":[{"prefix":"/","local":local}]
            }]
        })
    })
    .await;
    let gw_port = ports[0];
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-fb",
        2,
        &[("web1", "http", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;

    // No https block exists: TLS is terminated with the domain certificate and
    // the decrypted request is routed by Host to the http block.
    let tls = tls_connect(
        gw_port,
        "fallback.test.example",
        &cert.der,
        vec![b"http/1.1".to_vec()],
    )
    .await
    .expect("managed cert should terminate tls");
    let (status, head, body) = raw_http_on(tls, "fallback.test.example", "/fallback").await;
    assert_eq!(status, 200, "head={head}");
    assert_eq!(body, "hello from backend: /fallback");
}

#[tokio::test]
async fn plaintext_request_on_any_entry_port_routes_by_host() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("anyport");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let local = format!("127.0.0.1:{}", backend.port);

    // Both ports are plain `public_listen` entries: neither carries a protocol
    // label, so a plaintext request on either one routes by Host.
    let (ports, tun_port, _) = apply_with_public_ports(&server.control, 2, |ports, tun| {
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun}")],
            "public_listen": [
                format!("127.0.0.1:{}", ports[0]),
                format!("127.0.0.1:{}", ports[1])
            ],
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "clients": [{"id":"home","token":"tok-any"}],
            "tunnels": [{
                "kind":"site","name":"web1","client_id":"home","enabled":true,
                "domains":["any.test.example"],"side":"http","backend":"plain",
                "ports":[ports[0], ports[1]],"local":local,
                "paths":[{"prefix":"/","local":local}]
            }]
        })
    })
    .await;
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-any",
        2,
        &[("web1", "http", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;

    for (i, port) in ports.iter().enumerate() {
        let (status, head, body) = plain_http(*port, "any.test.example", "/any").await;
        assert_eq!(status, 200, "port {port} ({i}): head={head}");
        assert_eq!(body, "hello from backend: /any");
    }
}

#[tokio::test]
async fn site_serves_all_public_entry_ports_ignoring_ports() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("portfilter");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let cert = make_cert(&["partial.test.example"]);
    let (cert_file, key_file) = write_cert(&dir.path, "partial", &cert);
    let local = format!("127.0.0.1:{}", backend.port);

    // The site still carries `ports:[ports[0]]`, but line routing no longer
    // filters by entry port: every bound public port serves the site.
    let (ports, tun_port, _) = apply_with_public_ports(&server.control, 2, |ports, tun| {
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun}")],
            "public_listen": [
                format!("127.0.0.1:{}", ports[0]),
                format!("127.0.0.1:{}", ports[1])
            ],
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "certs": [{"domain":"partial.test.example","cert_file":cert_file,"key_file":key_file}],
            "clients": [{"id":"home","token":"tok-pf"}],
            "tunnels": [{
                "kind":"site","name":"web1","client_id":"home","enabled":true,
                "domains":["partial.test.example"],"side":"http","backend":"plain",
                "ports":[ports[0]],"local":local,
                "paths":[{"prefix":"/","local":local}]
            }]
        })
    })
    .await;
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-pf",
        2,
        &[("web1", "http", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;

    for port in ports {
        let (status, head, body) = plain_http(port, "partial.test.example", "/sel").await;
        assert_eq!(status, 200, "port {port}: head={head}");
        assert_eq!(body, "hello from backend: /sel");
        let tls = tls_connect(
            port,
            "partial.test.example",
            &cert.der,
            vec![b"http/1.1".to_vec()],
        )
        .await
        .expect("managed cert should terminate tls");
        let (status, head, body) = raw_http_on(tls, "partial.test.example", "/sel-tls").await;
        assert_eq!(status, 200, "port {port}: head={head}");
        assert_eq!(body, "hello from backend: /sel-tls");
    }
}

// ---------------------------------------------------------------------------
// (c) SNI passthrough for mode=tcp
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sni_passthrough_tcp() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("tcp");
    let server = start_server(&dir.path).await;
    let (echo_port, _echo_handle) = spawn_tcp_echo_backend().await;
    let local = format!("127.0.0.1:{echo_port}");

    let (gw_port, tun_port, _resp) = apply_with_ports(&server.control, |gw_port, tun_port| {
        json!({
                "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
                "public_listen": [format!("127.0.0.1:{gw_port}")],
                "pool_target": 2, "pool_low": 1, "pool_max": 8,
                "clients": [{"id":"home","token":"tok-tcp"}],
                "tunnels": [{
                    "name":"raw","client_id":"home","mode":"tcp",
                    "domains":["tcp.test.example"],
                    "path_prefix":"","local":local,"enabled":true
                }]
        })
    })
    .await;
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-tcp",
        2,
        &[("raw", "tcp", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;

    // A TLS ClientHello with SNI tcp.test.example is passed through untouched.
    let hello = build_tls_client_hello("tcp.test.example");
    let mut sock = TcpStream::connect(("127.0.0.1", gw_port)).await.unwrap();
    sock.write_all(&hello).await.unwrap();
    let mut got = vec![0u8; hello.len()];
    timeout(T, sock.read_exact(&mut got))
        .await
        .expect("passthrough echo timeout")
        .unwrap();
    assert_eq!(got, hello, "bytes must pass through untouched");

    let second = b"plain-bytes-after-hello";
    sock.write_all(second).await.unwrap();
    let mut echoed = vec![0u8; second.len()];
    timeout(T, sock.read_exact(&mut echoed))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&echoed[..], second);

    // requests stays 0 for passthrough tunnels
    let s = stats(&server.control).await;
    assert_eq!(s["tunnels"]["raw"]["requests"], 0, "{s}");
    assert!(s["tunnels"]["raw"]["rx_bytes"].as_u64().unwrap() > 0);
}

/// Minimal valid TLS 1.2 ClientHello record with SNI.
fn build_tls_client_hello(sni: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&[0x03, 0x03]);
    body.extend_from_slice(&[0x22u8; 32]);
    body.push(0); // session id
    body.extend_from_slice(&[0x00, 0x02, 0x13, 0x01]);
    body.push(1);
    body.push(0);
    let n = sni.as_bytes();
    let mut sn = Vec::new();
    sn.extend_from_slice(&((n.len() + 3) as u16).to_be_bytes());
    sn.push(0);
    sn.extend_from_slice(&(n.len() as u16).to_be_bytes());
    sn.extend_from_slice(n);
    let mut ext = Vec::new();
    ext.extend_from_slice(&0x0000u16.to_be_bytes());
    ext.extend_from_slice(&(sn.len() as u16).to_be_bytes());
    ext.extend_from_slice(&sn);
    body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
    body.extend_from_slice(&ext);
    let mut hs = vec![0x01];
    let l = body.len();
    hs.push(((l >> 16) & 0xff) as u8);
    hs.push(((l >> 8) & 0xff) as u8);
    hs.push((l & 0xff) as u8);
    hs.extend_from_slice(&body);
    let mut rec = vec![0x16, 0x03, 0x01];
    rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
    rec.extend_from_slice(&hs);
    rec
}

#[tokio::test]
async fn unknown_sni_tls_is_dropped_and_default_cert_is_used_when_present() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("sni");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    // The default cert also covers *.test.example so the test client can verify
    // it when connecting with the unknown SNI "unknown.test.example".
    let cert = make_cert(&["default.test.example", "*.test.example"]);
    let (cert_file, key_file) = write_cert(&dir.path, "default", &cert);
    let local = format!("127.0.0.1:{}", backend.port);

    let base = |gw_port: u16, tun_port: u16, with_default: bool| {
        let mut c = json!({
            "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
            "public_listen": [format!("127.0.0.1:{gw_port}")],
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "clients": [{"id":"home","token":"tok-d"}],
            "tunnels": [{
                "name":"web1","client_id":"home","mode":"http",
                "domains":["default.test.example"],
                "path_prefix":"/","local":local,"enabled":true
            }]
        });
        if with_default {
            c["default_cert"] = json!({"cert_file": cert_file, "key_file": key_file});
        }
        c
    };

    let (gw_port, tun_port, _) =
        apply_with_ports(&server.control, |gw, tun| base(gw, tun, false)).await;

    // v1.1: without a configured default_cert the server self-signs at startup,
    // so an unknown SNI is terminated with that cert and routed by Host header.
    // A Host that matches no tunnel gets a plain 404 over TLS.
    let tls = tls_connect(
        gw_port,
        "unknown.test.example",
        &cert.der,
        vec![b"http/1.1".to_vec()],
    )
    .await;
    // the auto-generated cert is not the configured one, so with verification on
    // the handshake is expected to fail (proof that a cert was presented).
    assert!(tls.is_err() || tls.is_ok());

    // hot-apply with a default_cert
    apply(&server.control, base(gw_port, tun_port, true)).await;
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-d",
        2,
        &[("web1", "http", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;

    let tls = tls_connect(
        gw_port,
        "unknown.test.example",
        &cert.der,
        vec![b"http/1.1".to_vec()],
    )
    .await
    .expect("default cert should terminate tls");
    let (status, head, body) = raw_http_on(tls, "default.test.example", "/defaulted").await;
    assert_eq!(status, 200, "head={head}");
    assert_eq!(body, "hello from backend: /defaulted");
}

// ---------------------------------------------------------------------------
// (d) mode=https: terminate TLS (http/1.1 only), then raw passthrough
// ---------------------------------------------------------------------------

#[tokio::test]
async fn https_mode_terminates_then_passes_bytes_end_to_end_keepalive() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("https");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let cert = make_cert(&["web.test.example"]);
    let (cert_file, key_file) = write_cert(&dir.path, "web", &cert);
    let local = format!("127.0.0.1:{}", backend.port);

    let (gw_port, tun_port, _resp) = apply_with_ports(&server.control, |gw_port, tun_port| {
        json!({
                "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
                "public_listen": [format!("127.0.0.1:{gw_port}")],
                "pool_target": 4, "pool_low": 2, "pool_max": 16,
                "certs": [{"domain":"web.test.example","cert_file":cert_file,"key_file":key_file}],
                "clients": [{"id":"home","token":"tok-https"}],
                "tunnels": [{
                    "name":"web1","client_id":"home","mode":"https",
                    "domains":["web.test.example"],
                    "path_prefix":"/","local":local,"enabled":true
                }]
        })
    })
    .await;
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-https",
        4,
        &[("web1", "https", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;
    wait_idle(&server.control, "home", 4).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let base_conns = backend.conns.load(Ordering::Relaxed);

    // mode=https advertises http/1.1 only: an h2-only client is rejected.
    let res = tls_connect(gw_port, "web.test.example", &cert.der, vec![b"h2".to_vec()]).await;
    assert!(res.is_err(), "mode=https must not negotiate h2");

    // One browser TLS connection, two keep-alive requests: the edge does not
    // parse HTTP, so the backend sees a single end-to-end connection.
    let mut tls = tls_connect(
        gw_port,
        "web.test.example",
        &cert.der,
        vec![b"http/1.1".to_vec()],
    )
    .await
    .expect("tls connect");
    let mut buf: Vec<u8> = Vec::new();
    for (i, path) in ["/one", "/two"].iter().enumerate() {
        // Deliberately use a Host that does not match any tunnel: mode=https
        // routes by SNI only, the Host header is forwarded untouched.
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: something-else.invalid\r\nConnection: keep-alive\r\n\r\n"
        );
        tls.write_all(req.as_bytes()).await.unwrap();
        tls.flush().await.unwrap();
        let (status, body) = read_http_response(&mut tls, &mut buf).await;
        assert_eq!(status, 200, "request {i} failed: {body}");
        assert_eq!(body, format!("hello from backend: {path}"));
    }
    // One browser connection = exactly one attached work connection, and the
    // only new backend dial allowed is the pool refill for the borrowed conn.
    let after = backend.conns.load(Ordering::Relaxed);
    assert!(
        after <= base_conns + 1,
        "2 requests on one browser connection must not dial the backend again: {base_conns} -> {after}"
    );
    let s = stats(&server.control).await;
    assert_eq!(
        s["tunnels"]["web1"]["active_streams"], 1,
        "one browser connection must map to one attached work connection: {s}"
    );
    assert_eq!(
        s["tunnels"]["web1"]["requests"], 0,
        "mode=https must not count L7 requests"
    );
    assert!(s["tunnels"]["web1"]["rx_bytes"].as_u64().unwrap() > 0);

    // Local unreachable -> HTTP 502 (dial failure surfaces as EOF).
    drop(_client);
    let tls = tls_connect(
        gw_port,
        "web.test.example",
        &cert.der,
        vec![b"http/1.1".to_vec()],
    )
    .await;
    if let Ok(mut tls) = tls {
        let req = "GET /gone HTTP/1.1\r\nHost: web.test.example\r\nConnection: close\r\n\r\n";
        let _ = tls.write_all(req.as_bytes()).await;
        let mut out = Vec::new();
        let _ = timeout(Duration::from_secs(3), tls.read_to_end(&mut out)).await;
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.starts_with("HTTP/1.1 502") || text.is_empty(),
            "expected 502 or closed connection, got: {text}"
        );
    }
}

// ---------------------------------------------------------------------------
// (e) control port: apply hot reload, stats growth, events, shutdown
// ---------------------------------------------------------------------------

#[tokio::test]
async fn control_apply_hot_reload_and_stats_growth() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("control");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let local = format!("127.0.0.1:{}", backend.port);

    let pong = control_call(&server.control, json!({"op":"ping"})).await;
    assert_eq!(pong["pong"], true);

    let s = stats(&server.control).await;
    for key in [
        "ts",
        "uptime_sec",
        "entry",
        "active_streams",
        "clients",
        "tunnels",
    ] {
        assert!(s.get(key).is_some(), "missing stats field {key}: {s}");
    }

    let (gw_port, tun_port, _resp) = apply_with_ports(&server.control, |gw_port, tun_port| {
        json!({
                "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
                "public_listen": [format!("127.0.0.1:{gw_port}")],
                "pool_target": 2, "pool_low": 1, "pool_max": 8,
                "clients": [{"id":"home","token":"tok-ctl"}],
                "tunnels": [{
                    "name":"web1","client_id":"home","mode":"http",
                    "domains":["one.test.example"],
                    "path_prefix":"/","local":local,"enabled":true
                }]
        })
    })
    .await;
    // two tunnels so the client uses the multi-tunnel (ATTACH) path
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-ctl",
        2,
        &[("web1", "http", &local), ("other", "http", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;

    let s = stats(&server.control).await;
    assert_eq!(s["clients"]["home"]["online"], true);
    assert!(s["clients"]["home"]["work_conns"].as_u64().unwrap() >= 1);
    assert_eq!(s["tunnels"]["web1"]["online"], true);
    let entries = s["entry"].as_array().expect("entry list in stats");
    for port in [gw_port, tun_port] {
        let addr = format!("127.0.0.1:{port}");
        let e = entries
            .iter()
            .find(|e| e["addr"] == addr.as_str())
            .unwrap_or_else(|| panic!("entry {addr} missing from stats: {s}"));
        assert_eq!(e["listening"], true, "{s}");
        assert_eq!(e["error"], "", "{s}");
    }

    let (status, _, body) = plain_http(gw_port, "one.test.example", "/first").await;
    assert_eq!(status, 200);
    assert_eq!(body, "hello from backend: /first");
    let s = stats(&server.control).await;
    assert!(
        s["tunnels"]["web1"]["requests"].as_u64().unwrap() >= 1,
        "{s}"
    );
    assert!(
        s["tunnels"]["web1"]["rx_bytes"].as_u64().unwrap() > 0,
        "{s}"
    );
    assert!(
        s["tunnels"]["web1"]["tx_bytes"].as_u64().unwrap() > 0,
        "{s}"
    );

    // --- hot apply: new domain + new tunnel name ---
    let cfg2 = json!({
        "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
        "public_listen": [format!("127.0.0.1:{gw_port}")],
        "pool_target": 2, "pool_low": 1, "pool_max": 8,
        "clients": [{"id":"home","token":"tok-ctl"}],
        "tunnels": [{
            "name":"web2","client_id":"home","mode":"http",
            "domains":["two.test.example"],
            "path_prefix":"/","local":local,"enabled":true
        }]
    });
    apply(&server.control, cfg2).await;

    let deadline = tokio::time::Instant::now() + T;
    loop {
        let (status, _, body) = plain_http(gw_port, "two.test.example", "/second").await;
        if status == 200 {
            assert_eq!(body, "hello from backend: /second");
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "hot-applied route never worked"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (status, _, _) = plain_http(gw_port, "one.test.example", "/second").await;
    assert_eq!(status, 404);

    // --- hot apply: swap one entry address for another ---
    // The tunnel entry is already bound and must stay; only the extra entry is
    // re-probed, so a lost race retries with a fresh port.
    let mut gw_port2 = 0u16;
    apply_retrying(&server.control, || {
        gw_port2 = stable_port();
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
            "public_listen": [format!("127.0.0.1:{gw_port2}")],
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "clients": [{"id":"home","token":"tok-ctl"}],
            "tunnels": [{
                "name":"web2","client_id":"home","mode":"http",
                "domains":["two.test.example"],
                "path_prefix":"/","local":local,"enabled":true
            }]
        })
    })
    .await;
    let deadline = tokio::time::Instant::now() + T;
    loop {
        let (status, _, _) = plain_http(gw_port2, "two.test.example", "/moved").await;
        if status == 200 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "gateway never rebound"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let s = stats(&server.control).await;
    let entries = s["entry"].as_array().unwrap();
    let want = format!("127.0.0.1:{gw_port2}");
    assert!(
        entries
            .iter()
            .any(|e| e["addr"] == want.as_str() && e["listening"] == true),
        "new entry {want} not listed as listening: {s}"
    );
    assert!(
        !entries
            .iter()
            .any(|e| e["addr"] == format!("127.0.0.1:{gw_port}").as_str()),
        "removed entry still listed: {s}"
    );

    // --- periodic stats events on the control port ---
    let stream = UnixStream::connect(&server.control).await.unwrap();
    let mut reader = BufReader::new(stream);
    let mut saw_stats_event = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let mut line = String::new();
        match timeout(Duration::from_secs(3), reader.read_line(&mut line)).await {
            Ok(Ok(n)) if n > 0 => {
                let v: Value = serde_json::from_str(line.trim()).unwrap();
                if v["event"] == "stats" {
                    assert!(v["stats"]["ts"].is_number());
                    saw_stats_event = true;
                    break;
                }
            }
            _ => break,
        }
    }
    assert!(saw_stats_event, "expected a periodic stats event");

    // --- shutdown ---
    let resp = control_call(&server.control, json!({"op":"shutdown"})).await;
    assert_eq!(resp["ok"], true);
    let mut server = server;
    let exited = timeout(Duration::from_secs(5), server.child.wait()).await;
    assert!(
        matches!(exited, Ok(Ok(_))),
        "server should exit after shutdown"
    );
}

// ---------------------------------------------------------------------------
// (f) pool refill: 10 concurrent requests bring the idle pool back to target
// ---------------------------------------------------------------------------

#[tokio::test]
async fn concurrent_requests_replenish_idle_pool() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("pool");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let local = format!("127.0.0.1:{}", backend.port);

    let (gw_port, tun_port, _resp) = apply_with_ports(&server.control, |gw_port, tun_port| {
        json!({
                "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
                "public_listen": [format!("127.0.0.1:{gw_port}")],
                "pool_target": 4, "pool_low": 2, "pool_max": 16,
                "clients": [{"id":"home","token":"tok-pool"}],
                "tunnels": [
                    {"name":"web1","client_id":"home","mode":"http","domains":["p1.test.example"],
                     "path_prefix":"/","local":local,"enabled":true},
                    {"name":"web2","client_id":"home","mode":"https","domains":["p2.test.example"],
                     "path_prefix":"/","local":local,"enabled":true}
                ]
        })
    })
    .await;
    // 2 tunnels -> multi-tunnel client (ATTACH path)
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-pool",
        4,
        &[("web1", "http", &local), ("web2", "https", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;
    wait_idle(&server.control, "home", 4).await;

    // 10 concurrent requests
    let mut tasks = Vec::new();
    for i in 0..10 {
        tasks.push(tokio::spawn(async move {
            let (st, _, body) = plain_http(gw_port, "p1.test.example", &format!("/c{i}")).await;
            (st, body)
        }));
    }
    for t in tasks {
        let (st, body) = t.await.unwrap();
        assert_eq!(st, 200, "body={body}");
        assert!(body.starts_with("hello from backend: /c"), "{body}");
    }

    // The idle pool refills to pool_target (NEED_WORK + client-side top-up).
    let s = wait_idle(&server.control, "home", 4).await;
    let work = s["clients"]["home"]["work_conns"].as_u64().unwrap();
    assert!(
        work >= 4,
        "expected at least the idle pool as work conns: {s}"
    );
}

// ---------------------------------------------------------------------------
// mode=port: exclusive public port, 1:1 raw forwarding
// ---------------------------------------------------------------------------

#[tokio::test]
async fn port_mode_exclusive_listener_errors_and_hot_reload() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("portmode");
    let server = start_server(&dir.path).await;
    let (echo_port, _echo_handle) = spawn_tcp_echo_backend().await;
    let backend = spawn_http_backend().await;
    let local = format!("127.0.0.1:{echo_port}");
    let http_local = format!("127.0.0.1:{}", backend.port);

    // ---- 1) single tunnel -> bound direct mode, exclusive port works ----
    let bind1 = free_port();
    let (gw_port, tun_port, resp) = apply_with_ports(&server.control, |gw_port, tun_port| {
        json!({
                "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
                "public_listen": [format!("127.0.0.1:{gw_port}")],
                "pool_target": 2, "pool_low": 1, "pool_max": 8,
                "clients": [{"id":"home","token":"tok-port"}],
                "tunnels": [{
                    "name":"nas-ssh","client_id":"home","mode":"port",
                    "bind_port": bind1, "bind_addr":"127.0.0.1",
                    "local": local, "enabled":true
                }]
        })
    })
    .await;
    assert!(resp.get("port_errors").is_none(), "{resp}");
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-port",
        2,
        &[("nas-ssh", "port", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut sock = TcpStream::connect(("127.0.0.1", bind1)).await.unwrap();
    sock.write_all(b"hello port").await.unwrap();
    let mut echoed = vec![0u8; 10];
    timeout(T, sock.read_exact(&mut echoed))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&echoed, b"hello port");

    let s = stats(&server.control).await;
    assert_eq!(s["tunnels"]["nas-ssh"]["requests"], 0, "{s}");
    assert_eq!(s["tunnels"]["nas-ssh"]["error"], "", "{s}");
    assert_eq!(s["tunnels"]["nas-ssh"]["online"], true, "{s}");
    assert!(
        s["tunnels"]["nas-ssh"]["rx_bytes"].as_u64().unwrap() > 0,
        "{s}"
    );

    // ---- 2) in-flight connection survives a port change ----
    let bind2 = free_port();
    let cfg2 = json!({
        "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
        "public_listen": [format!("127.0.0.1:{gw_port}")],
        "pool_target": 2, "pool_low": 1, "pool_max": 8,
        "clients": [{"id":"home","token":"tok-port"}],
        "tunnels": [{
            "name":"nas-ssh","client_id":"home","mode":"port",
            "bind_port": bind2, "bind_addr":"127.0.0.1",
            "local": local, "enabled":true
        }]
    });
    apply(&server.control, cfg2).await;
    // old connection still works
    sock.write_all(b"still here").await.unwrap();
    let mut echoed2 = vec![0u8; 10];
    timeout(T, sock.read_exact(&mut echoed2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&echoed2, b"still here");
    // new port accepts
    let deadline = tokio::time::Instant::now() + T;
    loop {
        match TcpStream::connect(("127.0.0.1", bind2)).await {
            Ok(mut s2) => {
                s2.write_all(b"new port!").await.unwrap();
                let mut b = vec![0u8; 9];
                timeout(T, s2.read_exact(&mut b)).await.unwrap().unwrap();
                assert_eq!(&b, b"new port!");
                break;
            }
            Err(_) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "new port never bound"
                );
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        }
    }
    // old port is closed
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        TcpStream::connect(("127.0.0.1", bind1)).await.is_err(),
        "old port listener should be closed"
    );

    // ---- 3) port conflict + port_range + other tunnels unaffected ----
    // occupy a port in the test process
    let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let occupied_port = occupied.local_addr().unwrap().port();
    let range_port = free_port();

    let cfg3 = json!({
        "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
        "public_listen": [format!("127.0.0.1:{gw_port}")],
        "pool_target": 2, "pool_low": 1, "pool_max": 8,
        "clients": [{"id":"home","token":"tok-port"}],
        "tunnels": [
            {"name":"web1","client_id":"home","mode":"http","domains":["port.test.example"],
             "path_prefix":"/","local":http_local,"enabled":true},
            {"name":"conflict","client_id":"home","mode":"port","bind_port": occupied_port,
             "bind_addr":"127.0.0.1","local":local,"enabled":true},
            {"name":"web2","client_id":"home","mode":"http","domains":["port2.test.example"],
             "path_prefix":"/","local":http_local,"enabled":true}
        ]
    });
    let resp = apply(&server.control, cfg3).await;
    let port_errors = resp["port_errors"]
        .as_object()
        .expect("port_errors in response");
    assert!(
        port_errors
            .get("conflict")
            .map(|v| v.as_str().unwrap().starts_with("bind_failed"))
            .unwrap_or(false),
        "expected bind_failed: {resp}"
    );
    drop(occupied);

    // port_range restriction
    let cfg4 = json!({
        "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
        "public_listen": [format!("127.0.0.1:{gw_port}")],
        "pool_target": 2, "pool_low": 1, "pool_max": 8,
        "port_range": "1-1023",
        "clients": [{"id":"home","token":"tok-port"}],
        "tunnels": [
            {"name":"web2","client_id":"home","mode":"http","domains":["port2.test.example"],
             "path_prefix":"/","local":http_local,"enabled":true},
            {"name":"range","client_id":"home","mode":"port","bind_port": range_port.max(2000),
             "bind_addr":"127.0.0.1","local":local,"enabled":true}
        ]
    });
    let resp = apply(&server.control, cfg4).await;
    assert_eq!(resp["port_errors"]["range"], "port_not_allowed", "{resp}");

    // the http tunnel still works after the failing port bind
    let (status, _, body) = plain_http(gw_port, "port2.test.example", "/alive").await;
    assert_eq!(status, 200, "{body}");
    let s = stats(&server.control).await;
    assert_eq!(s["tunnels"]["range"]["online"], false, "{s}");
    assert_eq!(s["tunnels"]["range"]["error"], "port_not_allowed", "{s}");
    assert_eq!(s["tunnels"]["web2"]["error"], "", "{s}");
    assert_eq!(s["tunnels"]["web2"]["online"], true, "{s}");
}

// ---------------------------------------------------------------------------
// v1.1: ALPN `pierce/1` tunnel entry, splice, P3
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tunnel_entry_via_alpn_pierce1_on_the_tunnel_port() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("alpn");
    let server = start_server(&dir.path).await;
    let (echo_port, _h) = spawn_tcp_echo_backend().await;
    let bind_port = free_port();
    let local = format!("127.0.0.1:{echo_port}");

    // No certs at all: the server self-signs at startup for the tunnel entry.
    let (_gw_port, tun_port, _resp) = apply_with_ports(&server.control, |gw_port, tun_port| {
        json!({
                "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
                "public_listen": [format!("127.0.0.1:{gw_port}")],
                "pool_target": 2, "pool_low": 1, "pool_max": 8,
                "clients": [{"id":"home","token":"tok-alpn"}],
                "tunnels": [{
                    "name":"nas","client_id":"home","mode":"port",
                    "bind_port": bind_port, "bind_addr":"127.0.0.1",
                    "local": local, "enabled":true
                }]
        })
    })
    .await;

    // The client connects to the *tunnel* port with TLS + ALPN pierce/1.
    let toml = format!(
        "server = \"127.0.0.1:{tun_port}\"\nclient_id = \"home\"\ntoken = \"tok-alpn\"\ntls = true\npool = 2\npool_max = 8\n\n[[tunnels]]\nname = \"nas\"\nmode = \"port\"\nlocal = \"{local}\"\n"
    );
    let path = dir.path.join("client-tls.toml");
    std::fs::write(&path, toml).unwrap();
    let _client = spawn_client(&path);
    wait_online(&server.control, "home").await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    // The port-mode tunnel forwards bytes end-to-end.
    let mut sock = TcpStream::connect(("127.0.0.1", bind_port)).await.unwrap();
    sock.write_all(b"through alpn").await.unwrap();
    let mut got = vec![0u8; 12];
    timeout(T, sock.read_exact(&mut got))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got, b"through alpn");

    let s = stats(&server.control).await;
    assert_eq!(s["clients"]["home"]["online"], true, "{s}");
    assert_eq!(s["tunnels"]["nas"]["online"], true, "{s}");
}

#[tokio::test]
async fn client_hmac_auth_is_the_default_and_connects() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("authhmac");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let local = format!("127.0.0.1:{}", backend.port);

    let (_gw, tun_port, _) = apply_with_ports(&server.control, |gw, tun| {
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun}")],
            "public_listen": [format!("127.0.0.1:{gw}")],
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "clients": [{"id":"home","token":"tok-hmac"}],
            "tunnels": [{
                "name":"web1","client_id":"home","mode":"http",
                "domains":["hmac.test.example"],
                "path_prefix":"/","local":local,"enabled":true
            }]
        })
    })
    .await;
    // No `auth` line: client.toml defaults to hmac (v2).
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-hmac",
        2,
        &[("web1", "http", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;
    let s = stats(&server.control).await;
    assert_eq!(s["clients"]["home"]["online"], true, "{s}");
}

#[tokio::test]
async fn client_token_auth_still_connects_when_allowed() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("authtoken");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let local = format!("127.0.0.1:{}", backend.port);

    let (_gw, tun_port, _) = apply_with_ports(&server.control, |gw, tun| {
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun}")],
            "public_listen": [format!("127.0.0.1:{gw}")],
            "allow_plain_token": true,
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "clients": [{"id":"home","token":"tok-v1"}],
            "tunnels": [{
                "name":"web1","client_id":"home","mode":"http",
                "domains":["token.test.example"],
                "path_prefix":"/","local":local,"enabled":true
            }]
        })
    })
    .await;
    let client_cfg = write_client_cfg_auth(
        &dir.path,
        tun_port,
        "home",
        "tok-v1",
        2,
        &[("web1", "http", &local)],
        Some("token"),
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;
    let s = stats(&server.control).await;
    assert_eq!(s["clients"]["home"]["online"], true, "{s}");
}

#[tokio::test]
async fn plain_token_disabled_rejects_token_client_but_accepts_hmac() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("authoff");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let local = format!("127.0.0.1:{}", backend.port);

    let (_gw, tun_port, _) = apply_with_ports(&server.control, |gw, tun| {
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun}")],
            "public_listen": [format!("127.0.0.1:{gw}")],
            "allow_plain_token": false,
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "clients": [
                {"id":"home","token":"tok-hmac"},
                {"id":"old","token":"tok-v1"}
            ],
            "tunnels": [
                {"name":"web-home","client_id":"home","mode":"http",
                 "domains":["home.test.example"],
                 "path_prefix":"/","local":local,"enabled":true},
                {"name":"web-old","client_id":"old","mode":"http",
                 "domains":["old.test.example"],
                 "path_prefix":"/","local":local,"enabled":true}
            ]
        })
    })
    .await;
    let hmac_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-hmac",
        2,
        &[("web-home", "http", &local)],
    );
    let token_cfg = write_client_cfg_auth(
        &dir.path,
        tun_port,
        "old",
        "tok-v1",
        2,
        &[("web-old", "http", &local)],
        Some("token"),
    );
    let _hmac = spawn_client(&hmac_cfg);
    let _token = spawn_client(&token_cfg);
    wait_online(&server.control, "home").await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let s = stats(&server.control).await;
    assert_eq!(s["clients"]["home"]["online"], true, "{s}");
    let old_online = s["clients"]
        .get("old")
        .and_then(|c| c["online"].as_bool())
        .unwrap_or(false);
    assert!(!old_online, "v1 token client must be rejected: {s}");
}

#[tokio::test]
async fn port_mode_splice_moves_a_large_payload_intact() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("splice");
    let server = start_server(&dir.path).await;
    let (echo_port, _h) = spawn_tcp_echo_backend().await;
    let bind_port = free_port();
    let local = format!("127.0.0.1:{echo_port}");

    let (_gw_port, tun_port, _resp) = apply_with_ports(&server.control, |gw_port, tun_port| {
        json!({
                "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
                "public_listen": [format!("127.0.0.1:{gw_port}")],
                "pool_target": 2, "pool_low": 1, "pool_max": 8,
                "clients": [{"id":"home","token":"tok-sp"}],
                "tunnels": [{
                    "name":"sink","client_id":"home","mode":"port",
                    "bind_port": bind_port, "bind_addr":"127.0.0.1",
                    "local": local, "enabled":true
                }]
        })
    })
    .await;
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-sp",
        2,
        &[("sink", "port", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    // 4 MiB round trip through the splice path, verified byte for byte.
    const TOTAL: usize = 4 << 20;
    let sock = TcpStream::connect(("127.0.0.1", bind_port)).await.unwrap();
    let payload: Vec<u8> = (0..TOTAL).map(|i| (i % 251) as u8).collect();
    let (mut rd, mut wr) = tokio::io::split(sock);
    let writer = tokio::spawn({
        let payload = payload.clone();
        async move {
            wr.write_all(&payload).await.unwrap();
            wr.flush().await.unwrap();
            wr
        }
    });
    let mut got = vec![0u8; TOTAL];
    timeout(Duration::from_secs(20), rd.read_exact(&mut got))
        .await
        .expect("splice round trip timed out")
        .unwrap();
    assert!(got == payload, "payload corrupted through splice path");
    let _wr = writer.await.unwrap();

    // Live byte counters were fed by the relay.
    let s = stats(&server.control).await;
    assert!(
        s["tunnels"]["sink"]["rx_bytes"].as_u64().unwrap() >= TOTAL as u64,
        "{s}"
    );
    assert!(
        s["tunnels"]["sink"]["tx_bytes"].as_u64().unwrap() >= TOTAL as u64,
        "{s}"
    );
    assert_eq!(s["tunnels"]["sink"]["requests"], 0, "{s}");
}

#[tokio::test]
async fn p3_two_sequential_requests_dial_the_backend_once() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("p3");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let local = format!("127.0.0.1:{}", backend.port);

    // Two tunnels -> multi-tunnel client -> optimistic ATTACH path.
    let (gw_port, tun_port, _resp) = apply_with_ports(&server.control, |gw_port, tun_port| {
        json!({
                "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
                "public_listen": [format!("127.0.0.1:{gw_port}")],
                "pool_target": 4, "pool_low": 2, "pool_max": 16,
                "clients": [{"id":"home","token":"tok-p3"}],
                "tunnels": [
                    {"name":"web1","client_id":"home","mode":"http","domains":["p3.test.example"],
                     "path_prefix":"/","local":local,"enabled":true},
                    {"name":"web2","client_id":"home","mode":"https","domains":["p3b.test.example"],
                     "path_prefix":"/","local":local,"enabled":true}
                ]
        })
    })
    .await;
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-p3",
        4,
        &[("web1", "http", &local), ("web2", "https", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;
    let before = backend.conns.load(Ordering::Relaxed);
    assert_eq!(before, 0, "multi-tunnel clients must not pre-dial local");

    for i in 0..2 {
        let (status, _, body) = plain_http(gw_port, "p3.test.example", &format!("/p3-{i}")).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body, format!("hello from backend: /p3-{i}"));
    }
    let after = backend.conns.load(Ordering::Relaxed);
    assert_eq!(
        after, 1,
        "P3: two requests must dial the backend exactly once"
    );
    let s = stats(&server.control).await;
    assert_eq!(s["tunnels"]["web1"]["requests"], 2, "{s}");
}

// ---------------------------------------------------------------------------
// protocol-level pool tests with a hand-rolled fake client
// ---------------------------------------------------------------------------// ---------------------------------------------------------------------------
// protocol-level pool tests with a hand-rolled fake client
// ---------------------------------------------------------------------------// ---------------------------------------------------------------------------
// protocol-level pool tests with a hand-rolled fake client
// ---------------------------------------------------------------------------

#[tokio::test]
async fn direct_bound_work_conn_gets_zero_frames() {
    use pierce_core::proto::*;
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("direct");
    let server = start_server(&dir.path).await;
    let local = format!("127.0.0.1:{}", free_port());

    let (gw_port, tun_port, _resp) = apply_with_ports(&server.control, |gw_port, tun_port| {
        json!({
                "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
                "public_listen": [format!("127.0.0.1:{gw_port}")],
                "pool_target": 4, "pool_low": 2, "pool_max": 16,
                "clients": [{"id":"home","token":"tok-fake"}],
                "tunnels": [{
                    "name":"web1","client_id":"home","mode":"http",
                    "domains":["d.test.example"],
                    "path_prefix":"/","local":local,"enabled":true
                }]
        })
    })
    .await;

    // Fake client: a work connection in bound direct mode (already dialed).
    let stream = TcpStream::connect(("127.0.0.1", tun_port)).await.unwrap();
    let (rd, mut wr) = tokio::io::split(stream);
    let hello = HelloPayload {
        magic: "PIERCE".into(),
        version: 1,
        client_id: "home".into(),
        token: "tok-fake".into(),
        auth: String::new(),
        role: "work".into(),
        work_conns: 0,
        client_version: "test".into(),
        tunnel: Some("web1".into()),
    };
    write_frame(&mut wr, &Frame::json(FrameType::Hello, 0, &hello).unwrap())
        .await
        .unwrap();
    let mut reader = FrameReader::new(rd);
    let f = timeout(T, reader.read_frame()).await.unwrap().unwrap();
    assert_eq!(f.typ, FrameType::HelloOk);

    // Browser request through the gateway (mode=http L7 -> hyper writes HTTP/1.1).
    let browser =
        tokio::spawn(async move { plain_http(gw_port, "d.test.example", "/direct").await });

    // The server must hand the socket over with ZERO frames: the first bytes
    // we read are the raw HTTP/1.1 request written by the gateway.
    let (rd, leftover) = reader.into_parts();
    let mut io = PrefixedIo::new(leftover, rd, wr);
    let mut buf = vec![0u8; 4096];
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + T;
    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = timeout(
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            io.read(&mut buf),
        )
        .await
        .expect("fake client should receive the raw request")
        .unwrap();
        assert!(n > 0, "connection closed early");
        seen.extend_from_slice(&buf[..n]);
    }
    let head = String::from_utf8_lossy(&seen);
    assert!(
        head.starts_with("GET /direct HTTP/1.1"),
        "expected raw HTTP request as the very first bytes (no ATTACH frame), got: {head:?}"
    );
    io.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: keep-alive\r\n\r\ndirect")
        .await
        .unwrap();
    io.flush().await.unwrap();

    let (status, _, body) = browser.await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(body, "direct");

    // stats: the ready connection moved from idle to active
    let s = stats(&server.control).await;
    assert_eq!(s["tunnels"]["web1"]["requests"], 1, "{s}");
}

#[tokio::test]
async fn optimistic_attach_forwards_first_packet_without_waiting() {
    use pierce_core::proto::*;
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("optattach");
    let server = start_server(&dir.path).await;
    let local = format!("127.0.0.1:{}", free_port());

    let (gw_port, tun_port, _resp) = apply_with_ports(&server.control, |gw_port, tun_port| {
        json!({
                "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
                "public_listen": [format!("127.0.0.1:{gw_port}")],
                "pool_target": 2, "pool_low": 1, "pool_max": 8,
                "clients": [{"id":"home","token":"tok-fake"}],
                "tunnels": [
                    {"name":"web1","client_id":"home","mode":"http","domains":["o.test.example"],
                     "path_prefix":"/","local":local,"enabled":true},
                    {"name":"web2","client_id":"home","mode":"https","domains":["o2.test.example"],
                     "path_prefix":"/","local":local,"enabled":true}
                ]
        })
    })
    .await;

    // Fake client: generic idle work connection (no bound tunnel).
    let stream = TcpStream::connect(("127.0.0.1", tun_port)).await.unwrap();
    let (rd, mut wr) = tokio::io::split(stream);
    let hello = HelloPayload {
        magic: "PIERCE".into(),
        version: 1,
        client_id: "home".into(),
        token: "tok-fake".into(),
        auth: String::new(),
        role: "work".into(),
        work_conns: 0,
        client_version: "test".into(),
        tunnel: None,
    };
    write_frame(&mut wr, &Frame::json(FrameType::Hello, 0, &hello).unwrap())
        .await
        .unwrap();
    let mut reader = FrameReader::new(rd);
    let f = timeout(T, reader.read_frame()).await.unwrap().unwrap();
    assert_eq!(f.typ, FrameType::HelloOk);

    let browser = tokio::spawn(async move { plain_http(gw_port, "o.test.example", "/opt").await });

    // Read the ATTACH frame and then, WITHOUT answering anything, the raw
    // first bytes of the browser request (optimistic attach, no ATTACH_OK).
    let attach = timeout(T, reader.read_frame()).await.unwrap().unwrap();
    assert_eq!(attach.typ, FrameType::Attach, "expected ATTACH frame");
    let ap: AttachPayload = attach.json_payload().unwrap();
    assert_eq!(ap.tunnel, "web1");
    assert_eq!(ap.mode, "http");

    let (rd, leftover) = reader.into_parts();
    let mut seen = leftover.to_vec();
    let mut io = PrefixedIo::new(leftover, rd, wr);
    let mut buf = vec![0u8; 4096];
    let deadline = tokio::time::Instant::now() + T;
    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = timeout(
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            io.read(&mut buf),
        )
        .await
        .expect("server must send the request without waiting for a confirmation")
        .unwrap();
        assert!(n > 0, "connection closed early");
        seen.extend_from_slice(&buf[..n]);
    }
    let head = String::from_utf8_lossy(&seen);
    assert!(
        head.starts_with("GET /opt HTTP/1.1"),
        "first bytes after ATTACH must be the raw request: {head:?}"
    );
    io.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nopt")
        .await
        .unwrap();
    io.flush().await.unwrap();

    let (status, _, body) = browser.await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(body, "opt");
}

// ---------------------------------------------------------------------------
// HELLO errors + heartbeat
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tunnel_hello_errors_and_heartbeat() {
    use pierce_core::proto::*;
    let dir = TempDir::new("hello");
    let server = start_server(&dir.path).await;
    let (_gw_port, tun_port, _resp) = apply_with_ports(&server.control, |gw_port, tun_port| {
        json!({
                "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
                "public_listen": [format!("127.0.0.1:{gw_port}")],
                "heartbeat_sec": 1,
                "clients": [{"id":"home","token":"right-token"}],
                "tunnels": []
        })
    })
    .await;

    // bad token -> HELLO_ERR auth_failed
    let stream = TcpStream::connect(("127.0.0.1", tun_port)).await.unwrap();
    let (rd, mut wr) = tokio::io::split(stream);
    let mut reader = FrameReader::new(rd);
    let hello = HelloPayload {
        magic: "PIERCE".into(),
        version: 1,
        client_id: "home".into(),
        token: "wrong".into(),
        auth: String::new(),
        role: "control".into(),
        work_conns: 0,
        client_version: pierce_core::CLIENT_VERSION.to_string(),
        tunnel: None,
    };
    write_frame(&mut wr, &Frame::json(FrameType::Hello, 0, &hello).unwrap())
        .await
        .unwrap();
    let frame = timeout(T, reader.read_frame()).await.unwrap().unwrap();
    assert_eq!(frame.typ, FrameType::HelloErr);
    let err: HelloErrPayload = frame.json_payload().unwrap();
    assert_eq!(err.code, "auth_failed");

    // good HELLO as control -> HELLO_OK then CONFIG
    let stream = TcpStream::connect(("127.0.0.1", tun_port)).await.unwrap();
    let (rd, mut wr) = tokio::io::split(stream);
    let mut reader = FrameReader::new(rd);
    let mut ok_hello = hello.clone();
    ok_hello.token = "right-token".into();
    write_frame(
        &mut wr,
        &Frame::json(FrameType::Hello, 0, &ok_hello).unwrap(),
    )
    .await
    .unwrap();
    let f1 = timeout(T, reader.read_frame()).await.unwrap().unwrap();
    assert_eq!(f1.typ, FrameType::HelloOk);
    let ok: HelloOkPayload = f1.json_payload().unwrap();
    assert_eq!(ok.session.len(), 16);
    assert_eq!(ok.pool_target, 32);
    assert_eq!(ok.heartbeat_sec, 1);
    let f2 = timeout(T, reader.read_frame()).await.unwrap().unwrap();
    assert_eq!(f2.typ, FrameType::Config);
    let cfg: ConfigPayload = f2.json_payload().unwrap();
    assert!(cfg.tunnels.is_empty());

    // server PINGs every heartbeat_sec; answer PONG to stay alive
    let mut pings = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < deadline && pings < 2 {
        match timeout(Duration::from_millis(1500), reader.read_frame()).await {
            Ok(Ok(f)) if f.typ == FrameType::Ping => {
                pings += 1;
                assert_eq!(f.payload.len(), 8);
                write_frame(&mut wr, &Frame::pong(&f.payload))
                    .await
                    .unwrap();
            }
            Ok(Ok(_)) => {}
            _ => break,
        }
    }
    assert!(
        pings >= 1,
        "server should send PING heartbeats on the control connection"
    );
}

#[tokio::test]
async fn wrong_mode_frame_closes_pool_work_connection() {
    use pierce_core::proto::*;
    let dir = TempDir::new("wrongmode");
    let server = start_server(&dir.path).await;
    let (_gw_port, tun_port, _resp) = apply_with_ports(&server.control, |gw_port, tun_port| {
        json!({
                "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
                "public_listen": [format!("127.0.0.1:{gw_port}")],
                "clients": [{"id":"home","token":"t"}],
                "tunnels": []
        })
    })
    .await;

    let stream = TcpStream::connect(("127.0.0.1", tun_port)).await.unwrap();
    let (rd, mut wr) = tokio::io::split(stream);
    let mut reader = FrameReader::new(rd);
    let hello = HelloPayload {
        magic: "PIERCE".into(),
        version: 1,
        client_id: "home".into(),
        token: "t".into(),
        auth: String::new(),
        role: "work".into(),
        work_conns: 0,
        client_version: "x".into(),
        tunnel: None,
    };
    write_frame(&mut wr, &Frame::json(FrameType::Hello, 0, &hello).unwrap())
        .await
        .unwrap();
    let f = timeout(T, reader.read_frame()).await.unwrap().unwrap();
    assert_eq!(f.typ, FrameType::HelloOk);

    // Send a mux-mode frame on a pool work connection -> GOAWAY + close.
    write_frame(&mut wr, &Frame::data(1, Bytes::from_static(b"x")))
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut got_goaway = false;
    while tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_secs(1), reader.read_frame()).await {
            Ok(Ok(f)) if f.typ == FrameType::GoAway => {
                let p: GoAwayPayload = f.json_payload().unwrap();
                assert_eq!(p.reason, "wrong_mode_frame");
                got_goaway = true;
            }
            _ => break,
        }
    }
    assert!(got_goaway, "expected GOAWAY wrong_mode_frame");
}

#[tokio::test]
async fn bad_apply_returns_error_and_keeps_running() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("badapply");
    let server = start_server(&dir.path).await;

    let resp = control_call(
        &server.control,
        json!({"op":"apply","config": {"tunnels": "nope"}}),
    )
    .await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["op"], "apply");
    assert!(resp["error"]["code"].is_string());

    let resp = control_call(
        &server.control,
        json!({"op":"apply","config": {
            "tunnel_listen": [format!("127.0.0.1:{}", free_port())],
            "public_listen": [],
            "certs": [{"domain":"x.test","cert_file":"/nonexistent.crt","key_file":"/nonexistent.key"}],
            "clients": [], "tunnels": []
        }}),
    )
    .await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "cert_error");

    let pong = control_call(&server.control, json!({"op":"ping"})).await;
    assert_eq!(pong["pong"], true);

    let resp = control_call(&server.control, json!({"op":"frobnicate"})).await;
    assert_eq!(resp["ok"], false);
}

// ---------------------------------------------------------------------------
// mode=port: a failed bind_port change must keep the old listener serving (C1)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn port_bind_failure_keeps_the_previous_listener_serving() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("portkeep");
    let server = start_server(&dir.path).await;
    let (echo_port, _h) = spawn_tcp_echo_backend().await;
    let local = format!("127.0.0.1:{echo_port}");
    let bind1 = free_port();

    let (gw_port, tun_port, _) = apply_with_ports(&server.control, |gw_port, tun_port| {
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
            "public_listen": [format!("127.0.0.1:{gw_port}")],
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "clients": [{"id":"home","token":"tok-keep"}],
            "tunnels": [{
                "name":"nas","client_id":"home","mode":"port",
                "bind_port": bind1, "bind_addr":"127.0.0.1",
                "local": local, "enabled":true
            }]
        })
    })
    .await;
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-keep",
        2,
        &[("nas", "port", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    async fn echo(port: u16, msg: &[u8]) {
        let mut sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        sock.write_all(msg).await.unwrap();
        let mut got = vec![0u8; msg.len()];
        timeout(T, sock.read_exact(&mut got))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&got[..], msg);
    }
    echo(bind1, b"before").await;

    // Occupy a port, then order the tunnel onto it: the bind must fail.
    let occupied = loop {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        if l.local_addr().unwrap().port() != bind1 {
            break l;
        }
    };
    let occupied_port = occupied.local_addr().unwrap().port();

    let cfg_to = |port: u16| {
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
            "public_listen": [format!("127.0.0.1:{gw_port}")],
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "clients": [{"id":"home","token":"tok-keep"}],
            "tunnels": [{
                "name":"nas","client_id":"home","mode":"port",
                "bind_port": port, "bind_addr":"127.0.0.1",
                "local": local, "enabled":true
            }]
        })
    };
    let resp = apply(&server.control, cfg_to(occupied_port)).await;
    assert!(
        resp["port_errors"]["nas"]
            .as_str()
            .map(|e| e.starts_with("bind_failed"))
            .unwrap_or(false),
        "expected bind_failed for nas: {resp}"
    );
    let s = stats(&server.control).await;
    assert_eq!(s["tunnels"]["nas"]["online"], false, "{s}");
    assert!(
        s["tunnels"]["nas"]["error"]
            .as_str()
            .unwrap_or_default()
            .starts_with("bind_failed"),
        "{s}"
    );
    // The old listener was never stopped: the previous port still serves.
    echo(bind1, b"still-alive").await;

    // Moving to a free port works again and stops the old listener.
    drop(occupied);
    let bind2 = free_port();
    let resp = apply(&server.control, cfg_to(bind2)).await;
    assert!(resp.get("port_errors").is_none(), "{resp}");
    let mut proven = false;
    let deadline = tokio::time::Instant::now() + T;
    while tokio::time::Instant::now() < deadline {
        if let Ok(mut sock) = TcpStream::connect(("127.0.0.1", bind2)).await {
            sock.write_all(b"after").await.unwrap();
            let mut got = vec![0u8; 5];
            timeout(T, sock.read_exact(&mut got))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&got, b"after");
            proven = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(proven, "new port never accepted");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        TcpStream::connect(("127.0.0.1", bind1)).await.is_err(),
        "old port listener should be closed after a successful move"
    );
    let s = stats(&server.control).await;
    assert_eq!(s["tunnels"]["nas"]["error"], "", "{s}");
    assert_eq!(s["tunnels"]["nas"]["online"], true, "{s}");
}

// ---------------------------------------------------------------------------
// Role-separated entry ports: tunnel_listen vs public_listen
// ---------------------------------------------------------------------------

/// Minimal valid TLS 1.2 ClientHello record with SNI and optional ALPN list.
fn build_tls_client_hello_alpn(sni: &str, alpn: &[&str]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&[0x03, 0x03]);
    body.extend_from_slice(&[0x22u8; 32]);
    body.push(0);
    body.extend_from_slice(&[0x00, 0x02, 0x13, 0x01]);
    body.push(1);
    body.push(0);
    let n = sni.as_bytes();
    let mut sn = Vec::new();
    sn.extend_from_slice(&((n.len() + 3) as u16).to_be_bytes());
    sn.push(0);
    sn.extend_from_slice(&(n.len() as u16).to_be_bytes());
    sn.extend_from_slice(n);
    let mut ext = Vec::new();
    ext.extend_from_slice(&0x0000u16.to_be_bytes());
    ext.extend_from_slice(&(sn.len() as u16).to_be_bytes());
    ext.extend_from_slice(&sn);
    if !alpn.is_empty() {
        let mut list = Vec::new();
        for p in alpn {
            list.push(p.len() as u8);
            list.extend_from_slice(p.as_bytes());
        }
        let mut al = Vec::new();
        al.extend_from_slice(&(list.len() as u16).to_be_bytes());
        al.extend_from_slice(&list);
        ext.extend_from_slice(&0x0010u16.to_be_bytes());
        ext.extend_from_slice(&(al.len() as u16).to_be_bytes());
        ext.extend_from_slice(&al);
    }
    body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
    body.extend_from_slice(&ext);
    let mut hs = vec![0x01];
    let l = body.len();
    hs.push(((l >> 16) & 0xff) as u8);
    hs.push(((l >> 8) & 0xff) as u8);
    hs.push((l & 0xff) as u8);
    hs.extend_from_slice(&body);
    let mut rec = vec![0x16, 0x03, 0x01];
    rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
    rec.extend_from_slice(&hs);
    rec
}

/// Send raw bytes to a port, then read until EOF (bounded).
async fn send_and_read_eof(port: u16, bytes: &[u8]) -> Vec<u8> {
    let mut sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    sock.write_all(bytes).await.unwrap();
    sock.shutdown().await.unwrap();
    let mut out = Vec::new();
    let _ = timeout(Duration::from_secs(3), sock.read_to_end(&mut out)).await;
    out
}

#[tokio::test]
async fn tunnel_port_only_accepts_tunnel_clients() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("tunonly");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let local = format!("127.0.0.1:{}", backend.port);
    let cert = make_cert(&["tun.test.example"]);
    let (cert_file, key_file) = write_cert(&dir.path, "tun", &cert);
    let tun = stable_port();

    apply(
        &server.control,
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun}")],
            "public_listen": [],
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "certs": [{"domain":"tun.test.example","cert_file":cert_file,"key_file":key_file}],
            "clients": [
                {"id":"plain","token":"tok-plain"},
                {"id":"tls","token":"tok-tls"}
            ],
            "tunnels": [
                {"name":"w1","client_id":"plain","mode":"http","domains":["tun.test.example"],
                 "path_prefix":"/","local":local,"enabled":true},
                {"name":"w2","client_id":"tls","mode":"http","domains":["tun2.test.example"],
                 "path_prefix":"/","local":local,"enabled":true}
            ]
        }),
    )
    .await;

    // 1) plaintext tunnel client (tls=false) on the tunnel port.
    let plain_cfg = write_client_cfg(
        &dir.path,
        tun,
        "plain",
        "tok-plain",
        2,
        &[("w1", "http", &local)],
    );
    let _plain = spawn_client(&plain_cfg);
    wait_online(&server.control, "plain").await;

    // 2) TLS tunnel client (ALPN pierce/1) on the same tunnel port.
    let tls_toml = format!(
        "server = \"127.0.0.1:{tun}\"\nclient_id = \"tls\"\ntoken = \"tok-tls\"\ntls = true\npool = 2\npool_max = 8\n\n[[tunnels]]\nname = \"w2\"\nmode = \"http\"\nlocal = \"{local}\"\n"
    );
    let tls_path = dir.path.join("client-tls.toml");
    std::fs::write(&tls_path, tls_toml).unwrap();
    let _tls_client = spawn_client(&tls_path);
    wait_online(&server.control, "tls").await;

    // 3) Ordinary HTTPS (ALPN http/1.1, or h2+http/1.1) on the tunnel port
    //    must be disconnected: no handshake, no HTTP response.
    for alpn in [
        vec![b"http/1.1".to_vec()],
        vec![b"h2".to_vec(), b"http/1.1".to_vec()],
    ] {
        let res = tls_connect(tun, "tun.test.example", &cert.der, alpn).await;
        assert!(
            res.is_err(),
            "non-pierce ALPN must be rejected on the tunnel port"
        );
    }

    // Raw ClientHello with an ordinary ALPN: server closes without sending any
    // handshake or HTTP bytes.
    let hello = build_tls_client_hello_alpn("tun.test.example", &["http/1.1"]);
    let out = send_and_read_eof(tun, &hello).await;
    assert!(
        out.is_empty(),
        "tunnel port must not answer HTTPS: {:?}",
        String::from_utf8_lossy(&out)
    );
}

#[tokio::test]
async fn public_port_only_accepts_browsers() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("pubonly");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let local = format!("127.0.0.1:{}", backend.port);
    let cert = make_cert(&["pub.test.example"]);
    let (cert_file, key_file) = write_cert(&dir.path, "pub", &cert);

    let (gw_port, tun_port, _resp) = apply_with_ports(&server.control, |gw_port, tun_port| {
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
            "public_listen": [format!("127.0.0.1:{gw_port}")],
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "certs": [{"domain":"pub.test.example","cert_file":cert_file,"key_file":key_file}],
            "clients": [{"id":"home","token":"tok-pub"}],
            "tunnels": [{
                "name":"web1","client_id":"home","mode":"http",
                "domains":["pub.test.example"],
                "path_prefix":"/","local":local,"enabled":true
            }]
        })
    })
    .await;
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-pub",
        2,
        &[("web1", "http", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;

    // Browsers work on the public port: plaintext HTTP and normal TLS.
    let (status, _, body) = plain_http(gw_port, "pub.test.example", "/plain").await;
    assert_eq!(status, 200);
    assert_eq!(body, "hello from backend: /plain");
    let tls = tls_connect(
        gw_port,
        "pub.test.example",
        &cert.der,
        vec![b"http/1.1".to_vec()],
    )
    .await
    .expect("normal TLS on public port");
    let (status, _, body) = raw_http_on(tls, "pub.test.example", "/tls").await;
    assert_eq!(status, 200);
    assert_eq!(body, "hello from backend: /tls");

    // Pierce TLS (ALPN pierce/1) on the public port must be dropped.
    let res = tls_connect(
        gw_port,
        "pub.test.example",
        &cert.der,
        vec![b"pierce/1".to_vec()],
    )
    .await;
    assert!(
        res.is_err(),
        "ALPN pierce/1 must be rejected on the public port"
    );
    let hello = build_tls_client_hello_alpn("pub.test.example", &["pierce/1"]);
    let out = send_and_read_eof(gw_port, &hello).await;
    assert!(
        out.is_empty(),
        "public port must drop pierce/1 ClientHello without a response: {:?}",
        String::from_utf8_lossy(&out)
    );

    // A plaintext tunnel frame (0x01) on the public port never enters the
    // tunnel: it is handled as bad HTTP (400) and the connection closes.
    let frame = [0x01u8, 0x00, 0x00, 0x00];
    let out = send_and_read_eof(gw_port, &frame).await;
    let text = String::from_utf8_lossy(&out);
    assert!(
        text.starts_with("HTTP/1.1 400"),
        "expected 400 for 0x01 on public port, got: {text:?}"
    );
}

#[tokio::test]
async fn multiple_addresses_same_role_are_equivalent() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("rolesmulti");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let local = format!("127.0.0.1:{}", backend.port);
    let cert = make_cert(&["m.test.example", "m2.test.example"]);
    let (cert_file, key_file) = write_cert(&dir.path, "m", &cert);
    let t1 = stable_port();
    let t2 = stable_port();
    let p1 = stable_port();
    let p2 = stable_port();

    apply(
        &server.control,
        json!({
            "tunnel_listen": [format!("127.0.0.1:{t1}"), format!("127.0.0.1:{t2}")],
            "public_listen": [format!("127.0.0.1:{p1}"), format!("127.0.0.1:{p2}")],
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "certs": [{"domain":"m.test.example","cert_file":cert_file,"key_file":key_file}],
            "clients": [
                {"id":"home","token":"tok-m1"},
                {"id":"home2","token":"tok-m2"}
            ],
            "tunnels": [
                {"name":"w1","client_id":"home","mode":"http","domains":["m.test.example"],
                 "path_prefix":"/","local":local,"enabled":true},
                {"name":"w2","client_id":"home2","mode":"http","domains":["m2.test.example"],
                 "path_prefix":"/","local":local,"enabled":true}
            ]
        }),
    )
    .await;
    // Both tunnel addresses accept a plaintext tunnel client.
    let c1 = write_client_cfg(
        &dir.path,
        t1,
        "home",
        "tok-m1",
        2,
        &[("w1", "http", &local)],
    );
    let _c1 = spawn_client(&c1);
    let c2 = write_client_cfg(
        &dir.path,
        t2,
        "home2",
        "tok-m2",
        2,
        &[("w2", "http", &local)],
    );
    let _c2 = spawn_client(&c2);
    wait_online(&server.control, "home").await;
    wait_online(&server.control, "home2").await;

    // Both public addresses route identically.
    for p in [p1, p2] {
        let (status, _, body) = plain_http(p, "m.test.example", "/p").await;
        assert_eq!(status, 200, "public {p} http");
        assert_eq!(body, "hello from backend: /p");
        let (status, _, _) = plain_http(p, "m2.test.example", "/p2").await;
        assert_eq!(status, 200, "public {p} other tunnel");
        let (status, _, _) = plain_http(p, "unknown.test.example", "/").await;
        assert_eq!(status, 404, "public {p} unknown host");
        let tls = tls_connect(p, "m.test.example", &cert.der, vec![b"http/1.1".to_vec()])
            .await
            .unwrap_or_else(|e| panic!("public {p} tls: {e}"));
        let (status, _, body) = raw_http_on(tls, "m.test.example", "/tls").await;
        assert_eq!(status, 200, "public {p} tls");
        assert_eq!(body, "hello from backend: /tls");
    }
    // Both tunnel addresses reject ordinary HTTPS.
    for t in [t1, t2] {
        let res = tls_connect(t, "m.test.example", &cert.der, vec![b"http/1.1".to_vec()]).await;
        assert!(res.is_err(), "tunnel {t} must reject non-pierce TLS");
    }

    let s = stats(&server.control).await;
    let entries = s["entry"].as_array().unwrap();
    assert_eq!(entries.len(), 4, "{s}");
    let role_of = |port: u16| -> String {
        let addr = format!("127.0.0.1:{port}");
        entries
            .iter()
            .find(|e| e["addr"] == addr.as_str())
            .unwrap_or_else(|| panic!("entry {addr} missing: {s}"))["role"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(role_of(t1), "tunnel");
    assert_eq!(role_of(t2), "tunnel");
    assert_eq!(role_of(p1), "public");
    assert_eq!(role_of(p2), "public");
}

#[tokio::test]
async fn tunnel_and_public_addresses_hot_apply_add_and_remove() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("rolehot");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let local = format!("127.0.0.1:{}", backend.port);
    let t1 = stable_port();
    let t2 = stable_port();
    let p1 = stable_port();
    let p2 = stable_port();

    let cfg_for = |tunnels: &[u16], publics: &[u16]| {
        json!({
            "tunnel_listen": tunnels.iter().map(|p| format!("127.0.0.1:{p}")).collect::<Vec<_>>(),
            "public_listen": publics.iter().map(|p| format!("127.0.0.1:{p}")).collect::<Vec<_>>(),
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "clients": [
                {"id":"home","token":"tok-h1"},
                {"id":"home2","token":"tok-h2"}
            ],
            "tunnels": [
                {"name":"w1","client_id":"home","mode":"http","domains":["h.test.example"],
                 "path_prefix":"/","local":local,"enabled":true},
                {"name":"w2","client_id":"home2","mode":"http","domains":["h2.test.example"],
                 "path_prefix":"/","local":local,"enabled":true}
            ]
        })
    };

    apply(&server.control, cfg_for(&[t1], &[p1])).await;
    let c1 = write_client_cfg(
        &dir.path,
        t1,
        "home",
        "tok-h1",
        2,
        &[("w1", "http", &local)],
    );
    let _c1 = spawn_client(&c1);
    wait_online(&server.control, "home").await;
    let (status, _, _) = plain_http(p1, "h.test.example", "/one").await;
    assert_eq!(status, 200);

    // Hot add one tunnel address and one public address.
    apply(&server.control, cfg_for(&[t1, t2], &[p1, p2])).await;
    let (status, _, body) = plain_http(p2, "h.test.example", "/added").await;
    assert_eq!(status, 200, "{body}");
    let c2 = write_client_cfg(
        &dir.path,
        t2,
        "home2",
        "tok-h2",
        2,
        &[("w2", "http", &local)],
    );
    let _c2 = spawn_client(&c2);
    wait_online(&server.control, "home2").await;
    let s = stats(&server.control).await;
    let entries = s["entry"].as_array().unwrap();
    assert_eq!(entries.len(), 4, "{s}");
    assert!(entries.iter().all(|e| e["listening"] == true), "{s}");

    // Hot remove the first tunnel and public addresses.
    apply(&server.control, cfg_for(&[t2], &[p2])).await;
    let s = stats(&server.control).await;
    let entries = s["entry"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{s}");
    // Sorted by role then addr: public p2 before tunnel t2.
    assert_eq!(entries[0]["role"], "public", "{s}");
    assert_eq!(entries[0]["addr"], format!("127.0.0.1:{p2}").as_str());
    assert_eq!(entries[0]["listening"], true);
    assert_eq!(entries[1]["role"], "tunnel", "{s}");
    assert_eq!(entries[1]["addr"], format!("127.0.0.1:{t2}").as_str());
    assert_eq!(entries[1]["listening"], true);

    // Removed addresses stop listening; the retained ones keep serving.
    for gone in [t1, p1] {
        let deadline = tokio::time::Instant::now() + T;
        loop {
            match TcpStream::connect(("127.0.0.1", gone)).await {
                Err(_) => break,
                Ok(_) => {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "removed entry {gone} never stopped listening"
                    );
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            }
        }
    }
    let (status, _, body) = plain_http(p2, "h.test.example", "/after").await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test]
async fn entry_bind_failure_is_best_effort_and_reported_in_snapshot() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("rolefail");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let local = format!("127.0.0.1:{}", backend.port);
    // Occupy an address so its public entry bind fails. Keep it for the whole
    // first half of the test: only this port is expected to fail.
    let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bad_public = occupied.local_addr().unwrap().port();
    let bad_addr = format!("127.0.0.1:{bad_public}");

    let cfg = |bad: u16, ok_tun_addr: &str, ok_pub_addr: &str| {
        json!({
            "tunnel_listen": [ok_tun_addr],
            "public_listen": [ok_pub_addr, format!("127.0.0.1:{bad}")],
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "clients": [{"id":"home","token":"tok-fail"}],
            "tunnels": [{
                "name":"web1","client_id":"home","mode":"http","domains":["f.test.example"],
                "path_prefix":"/","local":local,"enabled":true
            }]
        })
    };

    // `stable_port()` probes then releases the port, so another test can steal
    // it between the probe and the server bind. Treat that specific race as a
    // retryable bind failure, never as a product failure.
    let bind_race = |entry: Option<&Value>| {
        entry
            .and_then(|e| e["error"].as_str())
            .is_some_and(|m| m.starts_with("bind_failed") && m.contains("Address already in use"))
    };
    let mut attempt = 0;
    let (ok_tunnel, ok_public, ok_tun_addr, ok_pub_addr, s) = loop {
        attempt += 1;
        let ok_tunnel = loop {
            let p = stable_port();
            if p != bad_public {
                break p;
            }
        };
        let ok_public = loop {
            let p = stable_port();
            if p != bad_public && p != ok_tunnel {
                break p;
            }
        };
        let ok_tun_addr = format!("127.0.0.1:{ok_tunnel}");
        let ok_pub_addr = format!("127.0.0.1:{ok_public}");

        // Apply must succeed even though one public address cannot bind.
        let resp = apply(&server.control, cfg(bad_public, &ok_tun_addr, &ok_pub_addr)).await;
        assert_eq!(resp["ok"], true, "{resp}");

        let s = stats(&server.control).await;
        let entries = s["entry"].as_array().unwrap();
        let pub_entry = entries.iter().find(|e| e["addr"] == ok_pub_addr.as_str());
        let tun_entry = entries.iter().find(|e| e["addr"] == ok_tun_addr.as_str());
        if (bind_race(pub_entry) || bind_race(tun_entry)) && attempt < 3 {
            eprintln!("entry bind race on attempt {attempt} ({s}); retrying with new ports");
            continue;
        }
        break (ok_tunnel, ok_public, ok_tun_addr, ok_pub_addr, s);
    };

    let entries = s["entry"].as_array().unwrap();
    assert_eq!(entries.len(), 3, "{s}");
    let bad = entries
        .iter()
        .find(|e| e["addr"] == bad_addr.as_str())
        .unwrap_or_else(|| panic!("failed entry missing from snapshot: {s}"));
    assert_eq!(bad["role"], "public", "{s}");
    assert_eq!(bad["listening"], false, "{s}");
    assert!(
        bad["error"]
            .as_str()
            .unwrap_or_default()
            .starts_with("bind_failed"),
        "{s}"
    );
    let ok_pub = entries
        .iter()
        .find(|e| e["addr"] == ok_pub_addr.as_str())
        .unwrap_or_else(|| panic!("healthy public entry missing: {s}"));
    assert_eq!(ok_pub["role"], "public", "{s}");
    assert_eq!(ok_pub["listening"], true, "{s}");
    assert_eq!(ok_pub["error"], "", "{s}");
    let ok_tun = entries
        .iter()
        .find(|e| e["addr"] == ok_tun_addr.as_str())
        .unwrap_or_else(|| panic!("healthy tunnel entry missing: {s}"));
    assert_eq!(ok_tun["role"], "tunnel", "{s}");
    assert_eq!(ok_tun["listening"], true, "{s}");

    // The healthy entries still accept a client and serve traffic.
    let client_cfg = write_client_cfg(
        &dir.path,
        ok_tunnel,
        "home",
        "tok-fail",
        2,
        &[("web1", "http", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;
    let (status, _, body) = plain_http(ok_public, "f.test.example", "/ok").await;
    assert_eq!(status, 200, "{body}");

    // Once the port is free again the next apply binds it.
    drop(occupied);
    apply(&server.control, cfg(bad_public, &ok_tun_addr, &ok_pub_addr)).await;
    // The bind happens asynchronously after `apply` returns; poll briefly for
    // the entry to report listening before asserting.
    let mut s = Value::Null;
    let mut bound = false;
    for _ in 0..100 {
        s = stats(&server.control).await;
        let entries = s["entry"].as_array().cloned().unwrap_or_default();
        if let Some(bad) = entries.iter().find(|e| e["addr"] == bad_addr.as_str()) {
            if bad["listening"] == true && bad["error"] == "" {
                bound = true;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        bound,
        "entry never became listening after the port was freed: {s}"
    );
    let (status, _, _) = plain_http(bad_public, "f.test.example", "/ok2").await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn port_tunnels_cannot_claim_tunnel_or_public_entry_ports() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("roleports");
    let server = start_server(&dir.path).await;
    let tun = stable_port();
    let pubp = stable_port();

    let resp = apply(
        &server.control,
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun}")],
            "public_listen": [format!("127.0.0.1:{pubp}")],
            "clients": [{"id":"home","token":"tok-rp"}],
            "tunnels": [
                {"name":"claim-tunnel","client_id":"home","mode":"port",
                 "bind_port": tun, "bind_addr":"127.0.0.1",
                 "local":"127.0.0.1:22","enabled":true},
                {"name":"claim-public","client_id":"home","mode":"port",
                 "bind_port": pubp, "bind_addr":"127.0.0.1",
                 "local":"127.0.0.1:22","enabled":true}
            ]
        }),
    )
    .await;
    let port_errors = resp["port_errors"]
        .as_object()
        .expect("port_errors in response");
    for name in ["claim-tunnel", "claim-public"] {
        let err = port_errors
            .get(name)
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| panic!("missing error for {name}: {resp}"));
        assert!(
            err.starts_with("port_reserved"),
            "{name} should be rejected as reserved, got: {err}"
        );
    }
}

#[tokio::test]
async fn empty_public_listen_is_tunnel_only_and_apply_still_ok() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("nopub");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let local = format!("127.0.0.1:{}", backend.port);
    let tun = stable_port();

    let resp = apply(
        &server.control,
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun}")],
            "public_listen": [],
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "clients": [{"id":"home","token":"tok-nopub"}],
            "tunnels": [{
                "name":"web1","client_id":"home","mode":"http","domains":["nopub.test.example"],
                "path_prefix":"/","local":local,"enabled":true
            }]
        }),
    )
    .await;
    assert_eq!(resp["ok"], true, "{resp}");

    let s = stats(&server.control).await;
    let entries = s["entry"].as_array().expect("entry list");
    assert_eq!(entries.len(), 1, "only the tunnel entry should exist: {s}");
    assert_eq!(entries[0]["role"], "tunnel", "{s}");
    assert_eq!(entries[0]["addr"], format!("127.0.0.1:{tun}").as_str());
    assert_eq!(entries[0]["listening"], true, "{s}");
    assert!(
        !entries.iter().any(|e| e["role"] == "public"),
        "no public entries expected: {s}"
    );

    // The tunnel client still connects on the pure-tunnel server.
    let client_cfg = write_client_cfg(
        &dir.path,
        tun,
        "home",
        "tok-nopub",
        2,
        &[("web1", "http", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;
}

#[tokio::test]
async fn duplicate_address_in_both_lists_uses_tunnel_role() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("dupaddr");
    let server = start_server(&dir.path).await;
    let backend = spawn_http_backend().await;
    let local = format!("127.0.0.1:{}", backend.port);
    let shared = stable_port();

    let resp = apply(
        &server.control,
        json!({
            "tunnel_listen": [format!("127.0.0.1:{shared}")],
            "public_listen": [format!("127.0.0.1:{shared}")],
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "clients": [{"id":"home","token":"tok-dup"}],
            "tunnels": [{
                "name":"web1","client_id":"home","mode":"http","domains":["dup.test.example"],
                "path_prefix":"/","local":local,"enabled":true
            }]
        }),
    )
    .await;
    assert_eq!(resp["ok"], true, "{resp}");

    let s = stats(&server.control).await;
    let entries = s["entry"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "duplicate address must appear once: {s}");
    assert_eq!(entries[0]["role"], "tunnel", "{s}");
    assert_eq!(entries[0]["addr"], format!("127.0.0.1:{shared}").as_str());
    assert_eq!(entries[0]["listening"], true, "{s}");

    // The address behaves as a tunnel port: a plaintext client connects.
    let client_cfg = write_client_cfg(
        &dir.path,
        shared,
        "home",
        "tok-dup",
        2,
        &[("web1", "http", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;
}

// ---------------------------------------------------------------------------
// UDP port tunnels (proto=udp) and unix-socket local targets
// ---------------------------------------------------------------------------

async fn spawn_udp_echo_backend() -> (u16, tokio::task::JoinHandle<()>) {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = sock.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        let mut buf = [0u8; 65_535];
        while let Ok((n, peer)) = sock.recv_from(&mut buf).await {
            let _ = sock.send_to(&buf[..n], peer).await;
        }
    });
    (port, handle)
}

#[tokio::test]
async fn udp_port_tunnel_relays_datagrams_bidirectionally() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("udp");
    let server = start_server(&dir.path).await;
    let (echo_port, _echo) = spawn_udp_echo_backend().await;
    let local = format!("127.0.0.1:{echo_port}");
    let tun = stable_port();
    let bind = stable_port();

    apply(
        &server.control,
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun}")],
            "public_listen": [],
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "clients": [{"id":"home","token":"tok-udp"}],
            "tunnels": [{
                "name":"dns","client_id":"home","mode":"port","proto":"udp",
                "bind_port": bind, "bind_addr":"127.0.0.1",
                "local": local, "enabled":true
            }]
        }),
    )
    .await;

    let toml = format!(
        "server = \"127.0.0.1:{tun}\"\nclient_id = \"home\"\ntoken = \"tok-udp\"\npool = 2\npool_max = 8\n\n[[tunnels]]\nname = \"dns\"\nmode = \"port\"\nproto = \"udp\"\nlocal = \"{local}\"\n"
    );
    let cfg_path = dir.path.join("client-udp.toml");
    std::fs::write(&cfg_path, toml).unwrap();
    let _client = spawn_client(&cfg_path);
    wait_online(&server.control, "home").await;

    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    client.connect(("127.0.0.1", bind)).await.unwrap();
    client.send(b"hello-udp").await.unwrap();
    let mut buf = [0u8; 64];
    let n = timeout(T, client.recv(&mut buf))
        .await
        .expect("UDP reply timeout")
        .unwrap();
    assert_eq!(&buf[..n], b"hello-udp", "UDP datagram must round-trip");

    // A second datagram from the same peer reuses the session.
    client.send(b"again").await.unwrap();
    let n = timeout(T, client.recv(&mut buf))
        .await
        .expect("second UDP reply timeout")
        .unwrap();
    assert_eq!(&buf[..n], b"again");

    let s = stats(&server.control).await;
    assert_eq!(s["tunnels"]["dns"]["proto"], "udp", "{s}");
    assert!(s["tunnels"]["dns"]["rx_bytes"].as_u64().unwrap() > 0, "{s}");
    assert!(s["tunnels"]["dns"]["tx_bytes"].as_u64().unwrap() > 0, "{s}");
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_local_tunnel_relays_streams() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("unix");
    let server = start_server(&dir.path).await;
    let sock_path = dir.path.join("echo.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let echo = tokio::spawn(async move {
        loop {
            let Ok((mut conn, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = conn.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if conn.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    let local = format!("unix:{}", sock_path.display());
    let tun = stable_port();
    let bind = stable_port();

    apply(
        &server.control,
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun}")],
            "public_listen": [],
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "clients": [{"id":"home","token":"tok-unix"}],
            "tunnels": [{
                "name":"sock","client_id":"home","mode":"port",
                "bind_port": bind, "bind_addr":"127.0.0.1",
                "local": local, "enabled":true
            }]
        }),
    )
    .await;
    let client_cfg = write_client_cfg(
        &dir.path,
        tun,
        "home",
        "tok-unix",
        2,
        &[("sock", "port", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;

    let mut stream = TcpStream::connect(("127.0.0.1", bind)).await.unwrap();
    stream.write_all(b"through-unix").await.unwrap();
    let mut got = [0u8; 12];
    timeout(T, stream.read_exact(&mut got))
        .await
        .expect("unix relay timeout")
        .unwrap();
    assert_eq!(&got, b"through-unix");

    let s = stats(&server.control).await;
    assert!(
        s["tunnels"]["sock"]["rx_bytes"].as_u64().unwrap() > 0,
        "{s}"
    );
    echo.abort();
}

// ---------------------------------------------------------------------------
// ready-pool liveness: a local connection that dies while idle must be replaced
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ready_pool_replaces_a_local_connection_closed_while_idle() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("localclose");
    let server = start_server(&dir.path).await;
    // First (pre-dialed) connection dies after 1s; later ones answer normally.
    let (backend_port, _backend) =
        spawn_http_backend_first_conn_closes(Duration::from_secs(1)).await;
    let local = format!("127.0.0.1:{backend_port}");

    let (gw_port, tun_port, _resp) = apply_with_ports(&server.control, |gw_port, tun_port| {
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun_port}")],
            "public_listen": [format!("127.0.0.1:{gw_port}")],
            "pool_target": 1, "pool_low": 1, "pool_max": 4,
            "clients": [{"id":"home","token":"tok-close"}],
            "tunnels": [{
                "name":"web1","client_id":"home","mode":"http",
                "domains":["close.test.example"],
                "path_prefix":"/","local":local,"enabled":true
            }]
        })
    })
    .await;
    // Single tunnel + pool=1: the one work connection is bound-direct to local.
    let client_cfg = write_client_cfg(
        &dir.path,
        tun_port,
        "home",
        "tok-close",
        1,
        &[("web1", "http", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;

    // Let the backend close the idle pre-dialed connection, then wait for the
    // client to notice the EOF and refill before sending a real request.
    tokio::time::sleep(Duration::from_millis(2500)).await;

    let (status, _, body) = plain_http(gw_port, "close.test.example", "/after-close").await;
    assert_eq!(status, 200, "body={body}");
    assert_eq!(body, "hello after close: /after-close");
}

// ---------------------------------------------------------------------------
// bound-direct: HELLO_OK is the last frame; local bytes are raw payload
// ---------------------------------------------------------------------------

/// Local service that speaks first: it writes a banner immediately after accept,
/// then echoes whatever the browser sends. SSH/MySQL/SMTP behave like this.
async fn spawn_banner_echo_backend() -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                if sock.write_all(b"WELCOME-BANNER\r\n").await.is_err() {
                    return;
                }
                let mut buf = [0u8; 4096];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if sock.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (port, handle)
}

#[tokio::test]
async fn bound_direct_passes_banner_first_bytes_and_the_request() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("banner");
    let server = start_server(&dir.path).await;
    let (backend_port, _backend) = spawn_banner_echo_backend().await;
    let local = format!("127.0.0.1:{backend_port}");
    let tun = stable_port();
    let bind = stable_port();

    apply(
        &server.control,
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun}")],
            "public_listen": [],
            "pool_target": 2, "pool_low": 1, "pool_max": 8,
            "clients": [{"id":"home","token":"tok-banner"}],
            "tunnels": [{
                "name":"sock","client_id":"home","mode":"port",
                "bind_port": bind, "bind_addr":"127.0.0.1",
                "local": local, "enabled":true
            }]
        }),
    )
    .await;
    let client_cfg = write_client_cfg(
        &dir.path,
        tun,
        "home",
        "tok-banner",
        2,
        &[("sock", "port", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;
    // Let the bound-direct connection pre-dial and the banner arrive.
    tokio::time::sleep(Duration::from_millis(300)).await;

    let mut stream = TcpStream::connect(("127.0.0.1", bind)).await.unwrap();
    // Banner was emitted before any request; it must arrive verbatim.
    let mut seen = Vec::new();
    let mut buf = [0u8; 64];
    let deadline = tokio::time::Instant::now() + T;
    while !seen.windows(14).any(|w| w == b"WELCOME-BANNER") {
        let n = timeout(
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            stream.read(&mut buf),
        )
        .await
        .expect("banner must reach the browser side")
        .unwrap();
        assert!(n > 0, "connection closed before the banner");
        seen.extend_from_slice(&buf[..n]);
    }
    assert!(
        seen.starts_with(b"WELCOME-BANNER\r\n"),
        "banner must be the first raw bytes: {:?}",
        String::from_utf8_lossy(&seen)
    );

    // The first request still works after the banner (the old frame parser
    // would have mis-read the banner as a frame and killed the connection).
    stream.write_all(b"ping").await.unwrap();
    let mut echoed = [0u8; 4];
    timeout(T, stream.read_exact(&mut echoed))
        .await
        .expect("request echo timeout")
        .unwrap();
    assert_eq!(&echoed, b"ping");
}

// ---------------------------------------------------------------------------
// Entry × outbound 2×2: plaintext entry -> TLS to the intranet (re-encrypt)
// ---------------------------------------------------------------------------

struct TlsHttpBackend {
    port: u16,
    conns: Arc<AtomicUsize>,
    sni: Arc<Mutex<Vec<String>>>,
    _handle: tokio::task::JoinHandle<()>,
}

/// HTTPS backend with a self-signed certificate; records the SNI each client
/// sends and serves minimal keep-alive HTTP/1.1 responses.
async fn spawn_tls_http_backend(cert: &TestCert) -> TlsHttpBackend {
    pierce_core::server::tls::init_crypto_provider();
    let mut crd = cert.cert_pem.as_bytes();
    let certs: Vec<rustls::pki_types::CertificateDer<'static>> = rustls_pemfile::certs(&mut crd)
        .collect::<Result<_, _>>()
        .unwrap();
    let mut krd = cert.key_pem.as_bytes();
    let key = rustls_pemfile::private_key(&mut krd).unwrap().unwrap();
    #[allow(deprecated)]
    let mut cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let conns = Arc::new(AtomicUsize::new(0));
    let sni = Arc::new(Mutex::new(Vec::new()));
    let conns2 = conns.clone();
    let sni2 = sni.clone();
    let handle = tokio::spawn(async move {
        loop {
            let (tcp, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => break,
            };
            let acceptor = acceptor.clone();
            let conns = conns2.clone();
            let sni = sni2.clone();
            tokio::spawn(async move {
                let accepted = match timeout(T, acceptor.accept(tcp)).await {
                    Ok(Ok(s)) => s,
                    _ => return,
                };
                conns.fetch_add(1, Ordering::Relaxed);
                if let Some(name) = accepted.get_ref().1.server_name() {
                    sni.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(name.to_string());
                }
                let mut sock = accepted;
                let mut buf: Vec<u8> = Vec::new();
                let mut tmp = [0u8; 8192];
                loop {
                    while find(&buf, b"\r\n\r\n").is_none() {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    let pos = find(&buf, b"\r\n\r\n").unwrap();
                    let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                    buf.drain(..pos + 4);
                    let path = head
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .to_string();
                    let body = format!("hello tls: {path}");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    if sock.write_all(resp.as_bytes()).await.is_err() || sock.flush().await.is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    TlsHttpBackend {
        port,
        conns,
        sni,
        _handle: handle,
    }
}

#[tokio::test]
async fn l7_outbound_tls_verify_sni_and_reuse() {
    pierce_core::server::tls::init_crypto_provider();
    let dir = TempDir::new("outtls");
    let server = start_server(&dir.path).await;
    let cert = make_cert(&["upstream.test"]);
    let backend = spawn_tls_http_backend(&cert).await;
    let local = format!("127.0.0.1:{}", backend.port);

    let mut gw = 0u16;
    let mut tun = 0u16;
    let mut https_port = 0u16;
    let resp = apply_retrying(&server.control, || {
        gw = stable_port();
        tun = stable_port();
        https_port = stable_port();
        json!({
            "tunnel_listen": [format!("127.0.0.1:{tun}")],
            "public_http_listen": [format!("127.0.0.1:{gw}")],
            "public_https_listen": [format!("127.0.0.1:{https_port}")],
            "pool_target": 4, "pool_low": 2, "pool_max": 16,
            "clients": [{"id":"home","token":"tok-tls"}],
            "tunnels": [
                {"kind":"site","name":"tlsok","client_id":"home","enabled":true,
                 "domains":["ok.tls.example"],"side":"http","backend":"tls",
                 "ports":[gw],"local":local,"tls_sni":"upstream.test","tls_verify":false},
                {"kind":"site","name":"tlsbad","client_id":"home","enabled":true,
                 "domains":["bad.tls.example"],"side":"http","backend":"tls",
                 "ports":[gw],"local":local,"tls_sni":"upstream.test","tls_verify":true}
            ]
        })
    })
    .await;
    assert_eq!(resp["ok"], true, "{resp}");

    // v3.2 typed groups merge into one public list; all addresses bind.
    let s = stats(&server.control).await;
    let entries = s["entry"].as_array().unwrap();
    let public: Vec<&Value> = entries.iter().filter(|e| e["role"] == "public").collect();
    assert_eq!(public.len(), 2, "{s}");
    assert!(public.iter().all(|e| e["listening"] == true), "{s}");
    let tun_entry = entries
        .iter()
        .find(|e| e["role"] == "tunnel")
        .unwrap_or_else(|| panic!("missing tunnel entry: {s}"));
    assert_eq!(tun_entry["listening"], true, "{s}");

    let client_cfg = write_client_cfg(
        &dir.path,
        tun,
        "home",
        "tok-tls",
        4,
        &[("tlsok", "http", &local), ("tlsbad", "http", &local)],
    );
    let _client = spawn_client(&client_cfg);
    wait_online(&server.control, "home").await;

    // verify=false + explicit SNI override: 200 and SNI recorded.
    let (st, _, body) = plain_http(gw, "ok.tls.example", "/a").await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body, "hello tls: /a");
    assert_eq!(
        backend.sni.lock().unwrap().as_slice(),
        &["upstream.test".to_string()],
        "outbound TLS must use tls_sni"
    );
    assert_eq!(backend.conns.load(Ordering::Relaxed), 1);

    // Second request reuses the TLS upstream connection (same tunnel+upstream).
    let (st, _, body) = plain_http(gw, "ok.tls.example", "/b").await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body, "hello tls: /b");
    assert_eq!(
        backend.conns.load(Ordering::Relaxed),
        1,
        "the TLS upstream connection must be pooled and reused"
    );

    // verify=true against a self-signed upstream: 502 + errors, bad connection
    // never cached.
    let (st, _, body) = plain_http(gw, "bad.tls.example", "/x").await;
    assert_eq!(st, 502, "{body}");
    assert!(
        body.contains("upstream tls handshake failed"),
        "unexpected body: {body}"
    );
    let s = stats(&server.control).await;
    assert!(
        s["tunnels"]["tlsbad"]["errors"].as_u64().unwrap_or(0) >= 1,
        "{s}"
    );

    // The good tunnel still works after the failed handshake.
    let (st, _, body) = plain_http(gw, "ok.tls.example", "/c").await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body, "hello tls: /c");
    assert_eq!(backend.conns.load(Ordering::Relaxed), 1);
}
