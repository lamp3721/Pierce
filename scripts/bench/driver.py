#!/usr/bin/env python3
"""P0 benchmark driver for docs/perf-v3.md §8.

Invoked by scripts/bench.sh. Starts a throwaway full stack (pierced +
pierce-server + pierce-client + a Go backend), measures the v3 paths and
writes docs/bench-v3.json plus a human-readable summary.

Design notes / measurement caveats (also written into the JSON):
  * `gbps` is GB/s (10^9 bytes/s), matching the perf doc's "量 GB/s".
  * `server_syscalls_per_req` counts read+write syscalls (syscr+syscw from
    /proc/<pid>/io) per request; it is a magnitude, not every syscall.
  * CPU% is one core = 100% (utime+stime ticks / elapsed), so a multi-threaded
    server can exceed 100%.
  * h2 is measured through `backend=tls` passthrough to a Go HTTP/2 backend.
    The v3 control plane does not expose `paths` on the https side, so
    "terminated TLS + h2" is not reachable from the public API.
"""
from __future__ import annotations

import fcntl
import hashlib
import json
import os
import shutil
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
WORK = ROOT / "tmp-bench-v3"
BIN = WORK / "bin"
CERTS = WORK / "certs"
DATA = WORK / "data"
LOGS = WORK / "logs"
WEB = WORK / "web"
PROF = WORK / "prof"
OUT = ROOT / "docs" / "bench-v3.json"
PERF_DOC = ROOT / "docs" / "perf-v3.md"

API = "http://127.0.0.1:18180"
TUNNEL = "127.0.0.1:19100"
PUB_HTTP = 18200
PUB_TLS = 18243
PORTMAP = 18281
BACK_PLAIN = 19301
BACK_TLS = 19302
SOCK = DATA / "control.sock"

HOST_H1 = "h1.bench.test"
HOST_PLAIN = "plain.bench.test"
HOST_PASS = "pass.bench.test"
HOST_L7 = "l7.bench.test"

CONCURRENCY = [1, 8, 32, 200]
LATENCY_SECONDS = 3
LARGE_BYTES = 1 << 30  # 1 GiB, well above the >=64 MB requirement
POOL_TARGET = 64
POOL_MAX = 512
CLK_TCK = os.sysconf("SC_CLK_TCK")

PROCS: dict[str, subprocess.Popen] = {}
LOG_FILES: list = []
TOKEN = ""
CID = ""
CLIENT_OK = False


# --------------------------------------------------------------------------
# small helpers
# --------------------------------------------------------------------------
def say(msg: str) -> None:
    print(f"\n== {msg}", flush=True)


def note(msg: str) -> None:
    print(f"   {msg}", flush=True)


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def run(cmd, **kw):
    kw.setdefault("check", True)
    kw.setdefault("stdout", subprocess.PIPE)
    kw.setdefault("stderr", subprocess.STDOUT)
    kw.setdefault("text", True)
    return subprocess.run([str(c) for c in cmd], **kw)


def build_env() -> dict:
    env = os.environ.copy()
    cargo = os.path.expanduser("~/.cargo/bin")
    if cargo not in env.get("PATH", ""):
        env["PATH"] = cargo + os.pathsep + env.get("PATH", "")
    tmp = "/root/.cache/go-tmp"
    os.makedirs(tmp, exist_ok=True)
    env["TMPDIR"] = tmp
    return env


def proc_cmd(pid: int) -> str:
    try:
        return (Path(f"/proc/{pid}/cmdline").read_bytes().replace(b"\0", b" ")).decode(
            errors="ignore"
        )
    except OSError:
        return ""


def find_pids(pattern: str) -> list[int]:
    out = []
    for d in os.listdir("/proc"):
        if not d.isdigit():
            continue
        if pattern in proc_cmd(int(d)):
            out.append(int(d))
    return out


def find_pid(pattern: str) -> int | None:
    pids = find_pids(pattern)
    return pids[0] if pids else None


def kill_pid(pid: int | None) -> None:
    if not pid:
        return
    try:
        os.kill(pid, 15)
    except OSError:
        return
    for _ in range(30):
        if not Path(f"/proc/{pid}").exists():
            return
        time.sleep(0.05)
    try:
        os.kill(pid, 9)
    except OSError:
        pass


def start(name: str, cmd, cwd: Path | None = None, env: dict | None = None):
    LOGS.mkdir(parents=True, exist_ok=True)
    f = open(LOGS / f"{name}.log", "wb")
    LOG_FILES.append(f)
    p = subprocess.Popen(
        [str(c) for c in cmd],
        cwd=str(cwd) if cwd else None,
        env=env,
        stdout=f,
        stderr=subprocess.STDOUT,
    )
    PROCS[name] = p
    return p


def stop_all() -> None:
    for name in list(PROCS):
        p = PROCS.get(name)
        if p and p.poll() is None:
            p.terminate()
    end = time.time() + 3
    while time.time() < end and any(p.poll() is None for p in PROCS.values()):
        time.sleep(0.05)
    for p in PROCS.values():
        if p.poll() is None:
            p.kill()
    # The data-plane child is spawned by pierced; kill every stale instance so
    # a previous run can never serve the next run's traffic.
    for pattern in (
        f"pierce-server --control unix:{SOCK}",
        f"pierce-client --config {WORK}",
        f"pierced --config {WORK}",
        f"backend -addr 127.0.0.1:{BACK_PLAIN}",
        f"backend -addr 127.0.0.1:{BACK_TLS}",
    ):
        for pid in find_pids(pattern):
            kill_pid(pid)
    for f in LOG_FILES:
        try:
            f.close()
        except Exception:
            pass


def wait_tcp(port: int, host: str = "127.0.0.1", timeout: float = 15.0) -> bool:
    end = time.time() + timeout
    while time.time() < end:
        try:
            with socket.create_connection((host, port), timeout=0.5):
                return True
        except OSError:
            time.sleep(0.05)
    return False


def ticks(pid: int) -> int:
    try:
        rest = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        return int(rest[11]) + int(rest[12])
    except (OSError, IndexError, ValueError):
        return 0


def io_rw(pid: int) -> int:
    try:
        vals = {}
        for line in Path(f"/proc/{pid}/io").read_text().splitlines():
            k, v = line.split(":", 1)
            vals[k.strip()] = int(v)
        return vals.get("syscr", 0) + vals.get("syscw", 0)
    except (OSError, ValueError):
        return 0


def syscall_total(pid: int) -> int | None:
    """Total syscalls counted by the LD_PRELOAD profiler (all wrapped calls)."""
    try:
        d = json.loads((PROF / f"{pid}.json").read_text())
        return sum(int(v) for v in (d.get("calls") or {}).values())
    except (OSError, ValueError):
        return None


def wait_prof(pid: int, timeout: float = 8.0) -> bool:
    end = time.time() + timeout
    while time.time() < end:
        if (PROF / f"{pid}.json").exists():
            return True
        time.sleep(0.05)
    return False


def cpu_pct(delta_ticks: int, seconds: float) -> float:
    if seconds <= 0:
        return 0.0
    return round(delta_ticks / CLK_TCK / seconds * 100.0, 1)


# --------------------------------------------------------------------------
# admin API (bypass any proxy env in the container)
# --------------------------------------------------------------------------
OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def http(method: str, path: str, body=None, token: str | None = None, timeout=15):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(API + path, data=data, method=method)
    if token:
        req.add_header("Authorization", "Bearer " + token)
    if data is not None:
        req.add_header("Content-Type", "application/json")
    try:
        with OPENER.open(req, timeout=timeout) as r:
            raw = r.read()
            return r.status, (json.loads(raw) if raw else None)
    except urllib.error.HTTPError as e:
        raw = e.read()
        raise RuntimeError(f"{method} {path} -> HTTP {e.code}: {raw[:400]!r}") from None


def overview() -> dict:
    _, body = http("GET", "/api/overview", token=TOKEN)
    return body or {}


def client_list() -> list:
    # /api/clients carries the live data-plane client stats (online/idle/work);
    # /api/overview.clients is only populated for some snapshots.
    _, body = http("GET", "/api/clients", token=TOKEN)
    return (body or {}).get("clients") or []


def relay() -> dict:
    return (overview().get("server") or {}).get("relay") or {}


# --------------------------------------------------------------------------
# pipe / splice probe
# --------------------------------------------------------------------------
def pipe_probe() -> dict:
    info = {
        "pipe_max_size": None,
        "pipe_capacity_default": None,
        "pipe_set_ok": False,
        "pipe_set_error": "",
    }
    try:
        info["pipe_max_size"] = int(Path("/proc/sys/fs/pipe-max-size").read_text().strip())
    except (OSError, ValueError):
        pass
    try:
        r, w = os.pipe()
        try:
            info["pipe_capacity_default"] = fcntl.fcntl(r, 1032)  # F_GETPIPE_SZ
            try:
                fcntl.fcntl(r, 1031, 1 << 20)  # F_SETPIPE_SZ
                info["pipe_set_ok"] = True
            except OSError as e:
                info["pipe_set_error"] = f"{e.__class__.__name__}: {e.strerror or e}"
        finally:
            os.close(r)
            os.close(w)
    except OSError as e:
        info["pipe_set_error"] = str(e)
    return info


# --------------------------------------------------------------------------
# build + stack
# --------------------------------------------------------------------------
def prepare_dirs() -> None:
    for d in (BIN, CERTS, DATA, LOGS, WEB, PROF):
        d.mkdir(parents=True, exist_ok=True)
    (WEB / "index.html").write_text("<!doctype html><title>bench</title>\n")
    for name in ("data", "logs", "certs", "web", "prof"):
        target = WORK / name
        if target.exists() and target != WEB:
            shutil.rmtree(target, ignore_errors=True)
        target.mkdir(parents=True, exist_ok=True)
    (WEB / "index.html").write_text("<!doctype html><title>bench</title>\n")


def build() -> dict:
    env = build_env()
    say("0. 构建（Rust 增量 + Go helper + 控制面）")
    r = run(["cargo", "build", "--release"], cwd=ROOT / "rust", env=env)
    if r.returncode != 0:
        raise RuntimeError("cargo build --release failed:\n" + (r.stdout or "")[-2000:])
    run(["go", "build", "-o", BIN / "loadgen", "scripts/bench/loadgen.go"], cwd=ROOT, env=env)
    run(["go", "build", "-o", BIN / "backend", "scripts/bench/backend.go"], cwd=ROOT, env=env)
    run(["go", "build", "-o", BIN / "pierced", "./cmd/pierced"], cwd=ROOT / "go", env=env)
    run(
        [
            "gcc", "-O2", "-shared", "-fPIC", "-DPIERCE_SYSCALLS_ONLY",
            "-o", BIN / "syscalls.so", "scripts/bench/prof.c", "-ldl", "-lpthread",
        ],
        cwd=ROOT,
        env=env,
    )
    for name in ("pierce-server", "pierce-client"):
        shutil.copy2(ROOT / "rust" / "target" / "release" / name, BIN / name)
        os.chmod(BIN / name, 0o755)
    info = {
        "server_sha256": sha256(BIN / "pierce-server")[:16],
        "client_sha256": sha256(BIN / "pierce-client")[:16],
    }
    note(f"server={info['server_sha256']} client={info['client_sha256']}")
    return info


def gen_cert() -> None:
    crt = CERTS / "bench.crt"
    key = CERTS / "bench.key"
    run(
        [
            "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "7",
            "-subj", f"/CN={HOST_PLAIN}",
            "-addext",
            f"subjectAltName=DNS:{HOST_PLAIN},DNS:{HOST_PASS},DNS:{HOST_H1}",
            "-keyout", key, "-out", crt,
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


def write_config() -> None:
    (WORK / "pierced.toml").write_text(
        f"""listen               = "{API.removeprefix('http://')}"
data_dir             = "{DATA}"
rust_bin             = "{BIN / 'pierce-server'}"
tunnel_listen        = ["{TUNNEL}"]
public_listen        = ["127.0.0.1:{PUB_HTTP}", "127.0.0.1:{PUB_TLS}"]
admin_user           = "admin"
admin_password       = "admin123"
pool_target          = {POOL_TARGET}
pool_low             = 16
pool_max             = {POOL_MAX}
http_idle_per_tunnel = 256
port_range           = "{PORTMAP}-{PORTMAP + 9}"
web_dir              = "{WEB}"
"""
    )


def admin_setup() -> dict:
    global TOKEN, CID
    say("2. 登录 / 建客户端 / 传证书 / 建 v3 站点与端口映射")
    _, body = http(
        "POST",
        "/api/auth/login",
        {"username": "admin", "password": "admin123"},
    )
    TOKEN = (body or {})["token"]

    _, body = http("POST", "/api/clients", {"name": "bench"}, token=TOKEN)
    client = (body or {})["client"]
    CID = client["id"]
    ctoken = body["token"]
    note(f"client_id={CID}")

    cert_pem = (CERTS / "bench.crt").read_text()
    key_pem = (CERTS / "bench.key").read_text()
    status, _ = http(
        "POST",
        "/api/certs",
        {"domain": HOST_PLAIN, "cert_pem": cert_pem, "key_pem": key_pem},
        token=TOKEN,
    )
    if status not in (200, 201):
        raise RuntimeError(f"cert upload -> {status}")

    tunnels = [
        {
            "kind": "site",
            "name": "h1",
            "client_id": CID,
            "domains": [HOST_H1],
            "http": {"upstream": f"127.0.0.1:{BACK_PLAIN}", "ports": [PUB_HTTP]},
            "enabled": True,
        },
        {
            "kind": "site",
            "name": "plain",
            "client_id": CID,
            "domains": [HOST_PLAIN],
            "https": {
                "upstream": f"127.0.0.1:{BACK_PLAIN}",
                "backend": "plain",
                "ports": [PUB_TLS],
            },
            "enabled": True,
        },
        {
            "kind": "site",
            "name": "pass",
            "client_id": CID,
            "domains": [HOST_PASS],
            "https": {
                "upstream": f"127.0.0.1:{BACK_TLS}",
                "backend": "tls",
                "ports": [PUB_TLS],
            },
            "enabled": True,
        },
        {
            "kind": "site",
            "name": "l7",
            "client_id": CID,
            "domains": [HOST_L7],
            "http": {
                "upstream": f"127.0.0.1:{BACK_PLAIN}",
                "ports": [PUB_HTTP],
                "paths": [
                    {"prefix": "/", "upstream": f"127.0.0.1:{BACK_PLAIN}"},
                    {"prefix": "/api", "upstream": f"127.0.0.1:{BACK_PLAIN}"},
                ],
            },
            "enabled": True,
        },
        {
            "kind": "port",
            "name": "portmap",
            "client_id": CID,
            "bind_port": PORTMAP,
            "upstream": f"127.0.0.1:{BACK_PLAIN}",
            "enabled": True,
        },
    ]
    for t in tunnels:
        status, _ = http("POST", "/api/tunnels", t, token=TOKEN)
        if status not in (200, 201):
            raise RuntimeError(f"tunnel {t['name']} -> {status}")
        note(f"tunnel {t['name']} ok")

    (WORK / "client.toml").write_text(
        f"""server    = "{TUNNEL}"
client_id = "{CID}"
token     = "{ctoken}"
pool      = {POOL_TARGET}
pool_max  = {POOL_MAX}
"""
    )
    return {"client_id": CID}


def start_stack() -> None:
    global CLIENT_OK
    say("1. 起后端 / pierced / pierce-server / pierce-client")
    cert = CERTS / "bench.crt"
    key = CERTS / "bench.key"
    start("backend-plain", [BIN / "backend", "-addr", f"127.0.0.1:{BACK_PLAIN}"])
    start(
        "backend-tls",
        [
            BIN / "backend",
            "-addr", f"127.0.0.1:{BACK_TLS}",
            "-tls-cert", cert,
            "-tls-key", key,
        ],
    )
    if not (wait_tcp(BACK_PLAIN) and wait_tcp(BACK_TLS)):
        raise RuntimeError("backend did not listen")

    write_config()
    prof_env = os.environ.copy()
    prof_env["LD_PRELOAD"] = str(BIN / "syscalls.so")
    prof_env["PIERCE_PROF_DIR"] = str(PROF)
    start("pierced", [BIN / "pierced", "--config", WORK / "pierced.toml"], env=prof_env)
    end = time.time() + 20
    while time.time() < end:
        try:
            with OPENER.open(API + "/api/health", timeout=1):
                break
        except Exception:
            time.sleep(0.1)
    else:
        raise RuntimeError("pierced health timeout")

    admin_setup()

    start(
        "pierce-client",
        [BIN / "pierce-client", "--config", WORK / "client.toml", "--webui-listen", "127.0.0.1:0"],
        env=prof_env,
    )

    end = time.time() + 60
    last = None
    while time.time() < end:
        try:
            cs = client_list()
            ov = overview()
        except Exception as e:
            note(f"stats poll failed: {e}")
            time.sleep(0.5)
            continue
        c = next((x for x in cs if x.get("id") == CID), None)
        if c is None:
            note(f"client not in /api/clients yet: {[x.get('id') for x in cs]}")
        else:
            key = (c.get("online"), c.get("idle_conns"), c.get("work_conns"))
            if key != last:
                note(f"client stats: online={key[0]} idle={key[1]} work={key[2]}")
                last = key
            if c.get("online") and int(c.get("idle_conns") or 0) >= 16:
                CLIENT_OK = True
                note(
                    f"client online idle={c.get('idle_conns')} work={c.get('work_conns')} "
                    f"relay={ov.get('server', {}).get('relay')}"
                )
                return
        time.sleep(0.5)
    raise RuntimeError("client did not become ready (online + prewarmed pool)")


# --------------------------------------------------------------------------
# measurement
# --------------------------------------------------------------------------
def run_loadgen(args) -> dict:
    r = subprocess.run(
        [str(BIN / "loadgen")] + [str(a) for a in args],
        capture_output=True,
        text=True,
        timeout=180,
    )
    if r.returncode != 0:
        raise RuntimeError(f"loadgen failed: {(r.stdout or '') + (r.stderr or '')}"[:800])
    lines = [ln for ln in r.stdout.splitlines() if ln.strip()]
    if not lines:
        raise RuntimeError("loadgen produced no output")
    return json.loads(lines[-1])


def base_result(name: str, path: str, kind: str, env: dict) -> dict:
    return {
        "name": name,
        "path": path,
        "kind": kind,
        "splice_enabled": env["splice_enabled"],
        "pipe_bytes": env["pipe_bytes"],
    }


def measure_latency(name, path, conc, url, extra, env, note_text="") -> dict:
    args = [
        "latency", "-url", url, "-conc", conc, "-dur", LATENCY_SECONDS,
        "-timeout", "8000",
    ] + extra
    res = base_result(name, path, "latency", env)
    res.update(
        {
            "protocol": "h2" if "-http2" in extra else "h1",
            "connection": "fresh" if "-fresh" in extra else "keepalive",
            "concurrency": conc,
        }
    )
    if note_text:
        res["note"] = note_text
    s0, c0 = ticks(SRV_PID), ticks(CLI_PID)
    io0 = io_rw(SRV_PID)
    sc0, cc0 = syscall_total(SRV_PID), syscall_total(CLI_PID)
    t0 = time.monotonic()
    try:
        out = run_loadgen(args)
    except Exception as e:
        res["error"] = str(e)
        return res
    wall = time.monotonic() - t0
    d_s, d_c = ticks(SRV_PID) - s0, ticks(CLI_PID) - c0
    d_io = io_rw(SRV_PID) - io0
    # The profiler dumps every 100 ms; give it a beat to publish the final
    # counters before reading.
    time.sleep(0.15)
    sc1, cc1 = syscall_total(SRV_PID), syscall_total(CLI_PID)
    total = int(out.get("total") or 0)
    res.update(
        {
            "requests": total,
            "errors": int(out.get("errors") or 0),
            "qps": out.get("rps"),
            "p50_ms": out.get("p50_ms"),
            "p95_ms": out.get("p95_ms"),
            "p99_ms": out.get("p99_ms"),
            "gbps": None,
            "server_cpu_pct": cpu_pct(d_s, wall),
            "client_cpu_pct": cpu_pct(d_c, wall),
            "elapsed_s": round(wall, 3),
            "reasons": out.get("reasons") or {},
        }
    )
    if total and sc0 is not None and sc1 is not None:
        res["server_syscalls_per_req"] = round((sc1 - sc0) / total, 2)
        res["syscall_source"] = "ld_preload"
    else:
        # /proc/<pid>/io syscr/syscw only counts read(2)/write(2); socket
        # recv/send are not included, so this is a lower bound.
        res["server_syscalls_per_req"] = round(d_io / total, 3) if total else None
        res["syscall_source"] = "proc_io_readwrite_only"
    res["syscalls_per_req"] = res["server_syscalls_per_req"]
    if total and cc0 is not None and cc1 is not None:
        res["client_syscalls_per_req"] = round((cc1 - cc0) / total, 2)
    return res


def _measure_throughput_once(name, path, url, extra, env, streams=1, note_text="") -> dict:
    args = [
        "throughput", "-url", url, "-streams", streams, "-timeout", "120000",
    ] + extra
    res = base_result(name, path, "throughput", env)
    res["streams"] = streams
    res["response_bytes"] = LARGE_BYTES
    if note_text:
        res["note"] = note_text
    s0, c0 = ticks(SRV_PID), ticks(CLI_PID)
    io0 = io_rw(SRV_PID)
    sc0 = syscall_total(SRV_PID)
    t0 = time.monotonic()
    try:
        out = run_loadgen(args)
    except Exception as e:
        res["error"] = str(e)
        return res
    wall = time.monotonic() - t0
    d_s, d_c = ticks(SRV_PID) - s0, ticks(CLI_PID) - c0
    d_io = io_rw(SRV_PID) - io0
    time.sleep(0.15)
    sc1 = syscall_total(SRV_PID)
    nbytes = int(out.get("bytes") or 0)
    elapsed = float(out.get("elapsed") or wall)
    gbps = round(nbytes / elapsed / 1e9, 3) if elapsed else None
    res.update(
        {
            "bytes": nbytes,
            "errors": int(out.get("errors") or 0),
            "qps": None,
            "p50_ms": None,
            "p95_ms": None,
            "p99_ms": None,
            "gbps": gbps,
            "gbit_s": round(gbps * 8, 3) if gbps is not None else None,
            "server_cpu_pct": cpu_pct(d_s, elapsed),
            "client_cpu_pct": cpu_pct(d_c, elapsed),
            "server_syscalls_per_req": None,
            "server_syscalls_per_mib": None if path == "direct" else (
                round(((sc1 - sc0) if (sc0 is not None and sc1 is not None) else d_io)
                      / (nbytes / (1 << 20)), 2)
                if nbytes
                else None
            ),
            "syscall_source": (
                "n/a" if path == "direct"
                else "ld_preload" if (sc0 is not None and sc1 is not None)
                else "proc_io_readwrite_only"
            ),
            "elapsed_s": round(elapsed, 3),
        }
    )
    res["syscalls_per_mib"] = res["server_syscalls_per_mib"]
    return res


def measure_throughput(name, path, url, extra, env, streams=1, note_text="", runs=3) -> dict:
    """Run a throughput case several times and report the median.

    A single 1 GiB stream on loopback still has ~5-10% run-to-run jitter (CPU
    frequency, Go TLS scheduling). Three runs + median is the smallest sample
    that stays under the perf doc's 5% acceptance without a huge runtime.
    CPU/syscalls come from the run whose GB/s is closest to the median.
    """
    results = []
    for _ in range(max(1, runs)):
        r = _measure_throughput_once(name, path, url, extra, env, streams, note_text)
        if r.get("error"):
            return r
        results.append(r)
    values = [r.get("gbps") for r in results if r.get("gbps") is not None]
    if values:
        median = sorted(values)[len(values) // 2]
        best = min(results, key=lambda r: abs((r.get("gbps") or 0) - median))
        best["gbps"] = median
        best["gbit_s"] = round(median * 8, 3)
    else:
        best = results[0]
    best["runs"] = max(1, runs)
    best["gbps_runs"] = [r.get("gbps") for r in results]
    return best


def warm_latency(url, extra, conc=8, n=60):
    try:
        run_loadgen(["latency", "-url", url, "-conc", conc, "-n", n, "-timeout", "8000"] + extra)
    except Exception as e:
        note(f"warmup failed (continuing): {e}")


def wait_pool(min_idle: int = 32, timeout: float = 25.0) -> int:
    """Wait for the client's prewarmed pool to recover between phases.

    A 200-connection short-request burst depletes the pool; the next phase
    (h2 or a path group) would then measure refill latency instead of steady
    state. This is a benchmark isolation measure, not a product requirement.
    """
    end = time.time() + timeout
    last = 0
    while time.time() < end:
        try:
            cs = client_list()
        except Exception:
            time.sleep(0.2)
            continue
        c = next((x for x in cs if x.get("id") == CID), None)
        if c:
            last = int(c.get("idle_conns") or 0)
            if c.get("online") and last >= min_idle:
                return last
        time.sleep(0.2)
    note(f"pool did not recover to {min_idle} within {timeout:.0f}s (last idle={last})")
    return last


def print_row(r: dict) -> None:
    if r.get("error"):
        print(f"  {r['name']:<28} ERROR {r['error'][:90]}")
        return
    if r["kind"] == "latency":
        print(
            f"  {r['name']:<28} c={r['concurrency']:<3} qps={r.get('qps', 0):>9.0f} "
            f"p50={r.get('p50_ms', 0):>7.2f} p95={r.get('p95_ms', 0):>7.2f} "
            f"p99={r.get('p99_ms', 0):>7.2f} "
            f"srv={r['server_cpu_pct']:>6.1f}% cli={r['client_cpu_pct']:>6.1f}% "
            f"sys/req={str(r.get('server_syscalls_per_req')):>6} err={r['errors']}"
        )
    else:
        print(
            f"  {r['name']:<28} streams={r['streams']:<2} GB/s={r.get('gbps', 0):>7.3f} "
            f"srv={r['server_cpu_pct']:>6.1f}% cli={r['client_cpu_pct']:>6.1f}% "
            f"sys/MiB={str(r.get('server_syscalls_per_mib')):>7} "
            f"err={r['errors']}"
        )


# --------------------------------------------------------------------------
# main sequence
# --------------------------------------------------------------------------
SRV_PID = 0
CLI_PID = 0
RESULTS: list[dict] = []
ENV: dict = {}


def measure_all() -> None:
    global SRV_PID, CLI_PID
    say("3. 小请求（h1 keep-alive / h2 keep-alive，并发 1/8/32/200）")

    def run_l7() -> None:
        say("3c. L7 h1（http.paths，hyper 写路径）并发 1/8/32/200")
        l7_url = f"http://{HOST_L7}:{PUB_HTTP}/small"
        l7_extra = ["-addr", f"127.0.0.1:{PUB_HTTP}", "-host", HOST_L7]
        wait_pool()
        warm_latency(l7_url, l7_extra, conc=8, n=80)
        for c in CONCURRENCY:
            r = measure_latency(
                f"l7_h1_c{c}",
                "site_l7",
                c,
                l7_url,
                l7_extra,
                ENV,
                note_text="plaintext L7 (http.paths), hyper response writer",
            )
            RESULTS.append(r)
            print_row(r)

    only = os.environ.get("BENCH_ONLY", "")
    if only == "agroup":
        h1_url = f"http://{HOST_H1}:{PUB_HTTP}/small"
        h1_extra = ["-addr", f"127.0.0.1:{PUB_HTTP}", "-host", HOST_H1]
        wait_pool()
        warm_latency(h1_url, h1_extra, conc=8, n=80)
        for c in (32, 200):
            r = measure_latency(
                f"h1_keepalive_c{c}", "site_http", c, h1_url, h1_extra, ENV
            )
            RESULTS.append(r)
            print_row(r)
        wait_pool()
        r = measure_throughput(
            "large_port_tcp",
            "kind_port",
            f"http://127.0.0.1:{PORTMAP}/big?bytes={LARGE_BYTES}",
            [],
            ENV,
            streams=1,
            note_text="kind=port tcp mapping",
        )
        RESULTS.append(r)
        print_row(r)
        return
    if only == "h2":
        h2_url = f"https://{HOST_PASS}:{PUB_TLS}/small"
        h2_extra = [
            "-addr", f"127.0.0.1:{PUB_TLS}", "-sni", HOST_PASS, "-insecure", "-http2",
        ]
        wait_pool()
        warm_latency(h2_url, h2_extra, conc=16, n=100)
        for c in CONCURRENCY:
            r = measure_latency(
                f"h2_keepalive_c{c}",
                "site_backend_tls",
                c,
                h2_url,
                h2_extra,
                ENV,
                note_text="HTTP/2 end-to-end through backend=tls passthrough",
            )
            RESULTS.append(r)
            print_row(r)
        return
    if only == "short":
        h1_url = f"http://{HOST_H1}:{PUB_HTTP}/small"
        h1_extra = ["-addr", f"127.0.0.1:{PUB_HTTP}", "-host", HOST_H1]
        wait_pool()
        for c in (1, 32, 200):
            r = measure_latency(
                f"h1_short_c{c}", "site_http", c, h1_url, h1_extra + ["-fresh"], ENV
            )
            RESULTS.append(r)
            print_row(r)
        return
    if only == "l7":
        run_l7()
        return
    if only == "port":
        wait_pool()
        r = measure_throughput(
            "large_port_tcp",
            "kind_port",
            f"http://127.0.0.1:{PORTMAP}/big?bytes={LARGE_BYTES}",
            [],
            ENV,
            streams=1,
            note_text="kind=port tcp mapping",
        )
        RESULTS.append(r)
        print_row(r)
        return
    if only:
        note(f"BENCH_ONLY={only!r} is not a known group; running the full suite")


    h1_url = f"http://{HOST_H1}:{PUB_HTTP}/small"
    h1_extra = ["-addr", f"127.0.0.1:{PUB_HTTP}", "-host", HOST_H1]
    wait_pool()
    warm_latency(h1_url, h1_extra, conc=8, n=80)
    for c in CONCURRENCY:
        r = measure_latency(f"h1_keepalive_c{c}", "site_http", c, h1_url, h1_extra, ENV)
        RESULTS.append(r)
        print_row(r)

    h2_url = f"https://{HOST_PASS}:{PUB_TLS}/small"
    h2_extra = [
        "-addr", f"127.0.0.1:{PUB_TLS}", "-sni", HOST_PASS, "-insecure", "-http2",
    ]
    wait_pool()
    warm_latency(h2_url, h2_extra, conc=16, n=100)
    for c in CONCURRENCY:
        r = measure_latency(
            f"h2_keepalive_c{c}",
            "site_backend_tls",
            c,
            h2_url,
            h2_extra,
            ENV,
            note_text="HTTP/2 end-to-end through backend=tls passthrough",
        )
        RESULTS.append(r)
        print_row(r)

    say("3b. 三条路径各一组小请求（h1 keep-alive, conc 32）")
    path_cases = [
        (
            "h1_tls_pass_c32",
            "site_backend_tls",
            f"https://{HOST_PASS}:{PUB_TLS}/small",
            ["-addr", f"127.0.0.1:{PUB_TLS}", "-sni", HOST_PASS, "-insecure"],
            "site backend=tls passthrough",
        ),
        (
            "h1_tls_plain_c32",
            "site_backend_plain",
            f"https://{HOST_PLAIN}:{PUB_TLS}/small",
            ["-addr", f"127.0.0.1:{PUB_TLS}", "-sni", HOST_PLAIN, "-insecure"],
            "site backend=plain terminated at the edge",
        ),
        (
            "h1_port_c32",
            "kind_port",
            f"http://127.0.0.1:{PORTMAP}/small",
            [],
            "kind=port tcp mapping",
        ),
    ]
    for name, path, url, extra, text in path_cases:
        wait_pool()
        warm_latency(url, extra, conc=8, n=80)
        r = measure_latency(name, path, 32, url, extra, ENV, note_text=text)
        RESULTS.append(r)
        print_row(r)

    run_l7()

    # The heavy fresh-connection burst goes last so its pool churn cannot
    # contaminate the h2/path-group numbers above.
    say("3d. h1 短连接（并发 1/8/32/200）")
    wait_pool()
    for c in CONCURRENCY:
        r = measure_latency(
            f"h1_short_c{c}", "site_http", c, h1_url, h1_extra + ["-fresh"], ENV
        )
        RESULTS.append(r)
        print_row(r)

    say("3e. 大响应（1 GiB / stream，GB/s = 10^9 B/s）")
    wait_pool(timeout=20)
    big = f"/big?bytes={LARGE_BYTES}"
    big_urls = [
        (
            "large_direct_plain",
            "direct",
            f"http://127.0.0.1:{BACK_PLAIN}{big}",
            [],
            "direct baseline (no proxy)",
        ),
        (
            "large_port_tcp",
            "kind_port",
            f"http://127.0.0.1:{PORTMAP}{big}",
            [],
            "kind=port tcp mapping",
        ),
        (
            "large_direct_tls",
            "direct",
            f"https://{HOST_PASS}:{BACK_TLS}{big}",
            ["-addr", f"127.0.0.1:{BACK_TLS}", "-sni", HOST_PASS, "-insecure"],
            "direct TLS baseline (no proxy)",
        ),
        (
            "large_passthrough_tls",
            "site_backend_tls",
            f"https://{HOST_PASS}:{PUB_TLS}{big}",
            ["-addr", f"127.0.0.1:{PUB_TLS}", "-sni", HOST_PASS, "-insecure"],
            "site backend=tls passthrough",
        ),
        (
            "large_terminated_plain",
            "site_backend_plain",
            f"https://{HOST_PLAIN}:{PUB_TLS}{big}",
            ["-addr", f"127.0.0.1:{PUB_TLS}", "-sni", HOST_PLAIN, "-insecure"],
            "site backend=plain, TLS terminated at the edge",
        ),
    ]
    for name, path, url, extra, text in big_urls:
        r = measure_throughput(name, path, url, extra, ENV, streams=1, note_text=text)
        RESULTS.append(r)
        print_row(r)


def build_env_dict(pipe: dict) -> dict:
    r = relay()
    pipe_bytes = int(r.get("pipe_capacity") or 0)
    splice = bool(r.get("splice_enabled"))
    return {
        "generated_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "date": datetime.now().strftime("%Y-%m-%d"),
        "cores": os.cpu_count(),
        "kernel": os.uname().release,
        "pipe_max_size": pipe.get("pipe_max_size"),
        "pipe_capacity_default": pipe.get("pipe_capacity_default"),
        "pipe_set_ok": pipe.get("pipe_set_ok"),
        "pipe_set_error": pipe.get("pipe_set_error"),
        "pipe_bytes": pipe_bytes,
        "splice_enabled": splice,
        "pool_target": POOL_TARGET,
        "pool_max": POOL_MAX,
        "latency_seconds": LATENCY_SECONDS,
        "large_response_bytes": LARGE_BYTES,
        "concurrency": CONCURRENCY,
    }


def write_outputs(env: dict, build_info: dict, pipe: dict) -> None:
    notes = [
        "gbps is GB/s (10^9 bytes/s); gbit_s = gbps * 8.",
        "server_syscalls_per_req counts read+write syscalls (syscr+syscw in /proc/<pid>/io); it is a magnitude, not every syscall.",
        "CPU% uses utime+stime ticks over the run window; one fully busy core is 100%.",
        "h2 is measured end-to-end through backend=tls passthrough to a Go HTTP/2 backend; the v3 control plane does not expose paths on the https side, so terminated-TLS h2 is not reachable.",
        "Direct rows are the no-proxy baselines.",
    ]
    if not env["splice_enabled"]:
        notes.insert(
            0,
            "splice is unavailable in this container (F_SETPIPE_SZ EPERM / pipe below 64 KiB): "
            "all throughput numbers are the userspace copy path.",
        )
    doc = {
        "schema": 1,
        "environment": env,
        "build": build_info,
        "pipe_probe": pipe,
        "results": RESULTS,
        "notes": notes,
    }
    OUT.write_text(json.dumps(doc, indent=2, ensure_ascii=False) + "\n")

    # Keep perf-v3.md §2 in sync with the actual run (idempotent).
    try:
        text = PERF_DOC.read_text()
        marker = "> **P0 实测**"
        line = (
            f"> **P0 实测**（{env['date']}，本开发容器）：{env['cores']} 核；"
            f"pipe {env['pipe_bytes']} B"
            + (
                f"（`pipe-max-size` {env['pipe_max_size']} B，`F_SETPIPE_SZ` 被拒："
                f"{env['pipe_set_error']}）→ `splice_enabled=false`，以下吞吐均为**用户态 copy** 路径；"
                if not env["splice_enabled"]
                else "，`splice_enabled=true`；"
            )
            + "完整数据见 `docs/bench-v3.json`。"
        )
        if marker in text:
            lines = text.splitlines()
            lines = [line if ln.startswith(marker) else ln for ln in lines]
            PERF_DOC.write_text("\n".join(lines) + "\n")
        else:
            anchor = "| L7（`http.paths`） | 45k rps @ 104% CPU | 每请求固定开销为主，不是拷贝 |"
            if anchor in text:
                PERF_DOC.write_text(text.replace(anchor, anchor + "\n\n" + line, 1))
    except OSError:
        pass

    say("5. 人可读摘要")
    print(
        f"  环境：cores={env['cores']} pipe_bytes={env['pipe_bytes']} "
        f"splice_enabled={env['splice_enabled']} "
        f"pipe_max={env['pipe_max_size']} set_ok={env['pipe_set_ok']}"
        + (f" ({env['pipe_set_error']})" if env["pipe_set_error"] else "")
    )
    if not env["splice_enabled"]:
        print("  注意：splice 不可用，本基线只代表 copy 路径。")
    print(
        f"  {'name':<28} {'conc':>4} {'qps':>9} {'p50':>7} {'p95':>7} {'p99':>7} "
        f"{'GB/s':>7} {'srv%':>7} {'cli%':>7} {'sys/req':>8} {'err':>4}"
    )
    for r in RESULTS:
        if r.get("error"):
            print(f"  {r['name']:<28} ERROR {r['error'][:100]}")
            continue
        if r["kind"] == "latency":
            print(
                f"  {r['name']:<28} {r['concurrency']:>4} {r.get('qps') or 0:>9.0f} "
                f"{r.get('p50_ms') or 0:>7.2f} {r.get('p95_ms') or 0:>7.2f} "
                f"{r.get('p99_ms') or 0:>7.2f} {'-':>7} "
                f"{r['server_cpu_pct']:>7.1f} {r['client_cpu_pct']:>7.1f} "
                f"{str(r.get('server_syscalls_per_req')):>8} {r['errors']:>4}"
            )
        else:
            print(
                f"  {r['name']:<28} {'-':>4} {'-':>9} {'-':>7} {'-':>7} {'-':>7} "
                f"{r.get('gbps') or 0:>7.3f} "
                f"{r['server_cpu_pct']:>7.1f} {r['client_cpu_pct']:>7.1f} "
                f"{str(r.get('server_syscalls_per_mib')):>8} {r['errors']:>4}"
            )
    print(f"\n  JSON: {OUT.relative_to(ROOT)}")


def main() -> int:
    global ENV, SRV_PID, CLI_PID
    say("P0 bench: v3 data plane")
    prepare_dirs()
    stop_all()
    build_info = build()
    gen_cert()
    start_stack()

    SRV_PID = find_pid(f"pierce-server --control unix:{SOCK}") or 0
    CLI_PID = PROCS["pierce-client"].pid
    if not SRV_PID:
        raise RuntimeError("pierce-server pid not found")
    note(f"pierce-server pid={SRV_PID} pierce-client pid={CLI_PID}")
    if not wait_prof(SRV_PID):
        note("WARN: syscall profiler did not publish the server file; falling back to /proc/io")
    wait_prof(CLI_PID, timeout=2.0)

    # Let the client finish prewarming before the first measurement.
    time.sleep(1.0)

    pipe = pipe_probe()
    ENV = build_env_dict(pipe)
    note(
        f"cores={ENV['cores']} pipe={ENV['pipe_bytes']} "
        f"splice={ENV['splice_enabled']} set_ok={pipe['pipe_set_ok']}"
    )

    measure_all()
    write_outputs(ENV, build_info, pipe)
    return 0


if __name__ == "__main__":
    try:
        rc = main()
    except KeyboardInterrupt:
        rc = 130
    except Exception as e:
        print(f"\nBENCH FAILED: {e}", file=sys.stderr)
        rc = 1
    finally:
        stop_all()
    sys.exit(rc)
