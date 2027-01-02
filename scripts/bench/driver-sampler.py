#!/usr/bin/env python3
"""P0 benchmark driver for docs/perf-v4.md (domain/port data plane).

Invoked by scripts/bench.sh. Starts a throwaway full stack (pierced +
pierce-server + pierce-client + a Go backend), measures the v3 paths and
writes docs/bench-v3.json plus a human-readable summary.

Design notes / measurement caveats (also written into the JSON):
  * `gbps` is GB/s (10^9 bytes/s), matching the perf doc's "量 GB/s".
  * `server_syscalls_per_req` counts read+write syscalls (syscr+syscw from
    /proc/<pid>/io) per request; it is a magnitude, not every syscall.
  * CPU% is one core = 100% (utime+stime ticks / elapsed), so a multi-threaded
    server can exceed 100%.
  * v4 has no TLS termination: L7 is HTTP/1.1 only. h2 can only be measured
    end-to-end through the domain `tls_upstream` passthrough, not on the L7
    path. That limitation is reported rather than hidden.
"""
from __future__ import annotations

import fcntl
import hashlib
import json
import threading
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
WORK = ROOT / "tmp-bench-v4"
BIN = WORK / "bin"
CERTS = WORK / "certs"
DATA = WORK / "data"
LOGS = WORK / "logs"
WEB = WORK / "web"
PROF = WORK / "prof"
PROF_SO = BIN / "prof.so"
OUT = ROOT / "docs" / "bench-v4.json"
PERF_DOC = ROOT / "docs" / "perf-v4.md"

API = "http://127.0.0.1:18180"
TUNNEL = "127.0.0.1:19100"
PUB_HTTP = 18200
PUB_TLS = 18243
PORTMAP = 18281
PORT_UDP = 18282
BACK_PLAIN = 19301
BACK_TLS = 19302
BACK_UDP = 19303
SOCK = DATA / "control.sock"

HOST_H1 = "h1.bench.test"
HOST_PASS = "pass.bench.test"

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


def prof_json(pid: int) -> dict | None:
    try:
        return json.loads((PROF / f"{pid}.json").read_text())
    except (OSError, ValueError):
        return None


def syscall_total(pid: int) -> int | None:
    """Total syscalls counted by the LD_PRELOAD profiler (all wrapped calls)."""
    d = prof_json(pid)
    if d is None:
        return None
    return sum(int(v) for v in (d.get("calls") or {}).values())


def alloc_totals(pid: int) -> tuple[int | None, int | None]:
    """(allocation count, allocated bytes) from the full profiler."""
    d = prof_json(pid)
    if not d:
        return None, None
    a = d.get("alloc") or {}
    return int(a.get("n") or 0), int(a.get("bytes") or 0)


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
    # The bench helpers and control plane do not change between optimization
    # runs. Reuse them unless they are missing or BENCH_REBUILD_GO=1, so a
    # transient Go-side tree does not block a Rust A/B measurement.
    rebuild_go = os.environ.get("BENCH_REBUILD_GO") == "1"
    for out, pkg, cwd in [
        (BIN / "loadgen", "scripts/bench/loadgen.go", ROOT),
        (BIN / "backend", "scripts/bench/backend.go", ROOT),
        (BIN / "pierced", "./cmd/pierced", ROOT / "go"),
    ]:
        if rebuild_go or not out.exists():
            run(["go", "build", "-o", out, pkg], cwd=cwd, env=env)
    # Full profiler: syscall wrappers plus malloc buckets. The data plane is
    # measured with the same .so so syscall and allocation counts share a run.
    run(
        [
            "gcc", "-O2", "-shared", "-fPIC",
            "-o", PROF_SO, "scripts/bench/prof.c", "-ldl", "-lpthread",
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
            "-subj", f"/CN={HOST_PASS}",
            "-addext",
            f"subjectAltName=DNS:{HOST_PASS},DNS:{HOST_H1}",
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
pool_max             = {POOL_MAX}
reuse_max            = 256
port_range           = "{PORTMAP}-{PORTMAP + 9}"
web_dir              = "{WEB}"
"""
    )


def admin_setup() -> dict:
    global TOKEN, CID
    say("2. 登录 / 建客户端 / 建 v4 domain+port 路由")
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

    tunnels = [
        {
            "kind": "domain",
            "name": "h1",
            "client_id": CID,
            "domains": [HOST_H1],
            "upstream": f"127.0.0.1:{BACK_PLAIN}",
            "enabled": True,
        },
        {
            "kind": "domain",
            "name": "pass",
            "client_id": CID,
            "domains": [HOST_PASS],
            "upstream": f"127.0.0.1:{BACK_PLAIN}",
            "tls_upstream": f"127.0.0.1:{BACK_TLS}",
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
        {
            "kind": "port",
            "name": "udpmap",
            "client_id": CID,
            "bind_port": PORT_UDP,
            "proto": "udp",
            "upstream": f"127.0.0.1:{BACK_UDP}",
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
    udp_echo = (
        "import socket,sys\n"
        "s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM)\n"
        "s.bind(('127.0.0.1',int(sys.argv[1])))\n"
        "while True:\n"
        " d,a=s.recvfrom(65535)\n"
        " s.sendto(d,a)\n"
    )
    start("backend-udp", [sys.executable, "-c", udp_echo, str(BACK_UDP)])
    if not (wait_tcp(BACK_PLAIN) and wait_tcp(BACK_TLS)):
        raise RuntimeError("backend did not listen")

    write_config()
    prof_env = os.environ.copy()
    if not os.environ.get("BENCH_NO_PROF"):
        prof_env["LD_PRELOAD"] = str(PROF_SO)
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
    an0, ab0 = alloc_totals(SRV_PID)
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
    an1, ab1 = alloc_totals(SRV_PID)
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
    if total and an0 is not None and an1 is not None:
        res["server_allocs_per_req"] = round((an1 - an0) / total, 2)
        res["server_alloc_bytes_per_req"] = round((ab1 - ab0) / total, 1)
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
    an0, ab0 = alloc_totals(SRV_PID)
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
    an1, ab1 = alloc_totals(SRV_PID)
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
    if nbytes and an0 is not None and an1 is not None:
        mib = nbytes / (1 << 20)
        res["server_allocs_per_mib"] = round((an1 - an0) / mib, 2)
        res["server_alloc_bytes_per_mib"] = round((ab1 - ab0) / mib, 1)
    return res



def fd_snapshot(pid):
    try:
        fd_dir = f"/proc/{pid}/fd"
        n = 0; pipes = 0
        for fd in os.listdir(fd_dir):
            n += 1
            try:
                if "pipe" in os.readlink(f"{fd_dir}/{fd}"):
                    pipes += 1
            except OSError:
                pass
        return n, pipes
    except OSError:
        return None, None

def sample_during(tag, pid):
    stop = threading.Event()
    samples = []
    def run():
        while not stop.is_set():
            n, p = fd_snapshot(pid)
            if n: samples.append((n, p))
            time.sleep(0.2)
    t = threading.Thread(target=run, daemon=True)
    t.start()
    return stop, t, samples

def measure_throughput(name, path, url, extra, env, streams=1, note_text="", runs=3) -> dict:
    """Run a throughput case several times and report the median.

    A single 1 GiB stream on loopback still has ~5-10% run-to-run jitter (CPU
    frequency, Go TLS scheduling). Three runs + median is the smallest sample
    that stays under the perf doc's 5% acceptance without a huge runtime.
    CPU/syscalls come from the run whose GB/s is closest to the median.
    """
    results = []
    for _ in range(max(1, runs)):
        if path != "direct":
            stop, th, samples = sample_during(name, CLI_PID)
        else:
            stop, th, samples = None, None, []
        r = _measure_throughput_once(name, path, url, extra, env, streams, note_text)
        if stop:
            stop.set(); th.join()
            if samples:
                fds = [s[0] for s in samples]; pps = [s[1] for s in samples]
                note(f"SAMPLE {name}: cli fds min/max={min(fds)}/{max(fds)} pipes min/max={min(pps)}/{max(pps)} n={len(samples)}")
            try:
                ov = overview()
                for tname, t in (ov.get("tunnels") or {}).items():
                    note(f"STATS {tname}: splice_conns={t.get('splice_conns')} copy_conns={t.get('copy_conns')} rx={t.get('rx_bytes')}")
            except Exception as e:
                note(f"stats fetch failed: {e}")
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


def udp_latency(port: int, n: int = 1000, size: int = 256) -> dict:
    """Stop-and-wait UDP echo RTT/percentiles (direct or kind=port mapped)."""
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.settimeout(2.0)
    target = ("127.0.0.1", port)
    payload = b"x" * max(4, size)
    lat: list[float] = []
    ok = 0
    t0 = time.perf_counter()
    for _ in range(n):
        a = time.perf_counter()
        sock.sendto(payload, target)
        try:
            data, _ = sock.recvfrom(65535)
        except OSError:
            continue
        if data == payload:
            ok += 1
        lat.append((time.perf_counter() - a) * 1000.0)
    elapsed = time.perf_counter() - t0
    sock.close()
    lat.sort()

    def pct(p: float) -> float:
        if not lat:
            return 0.0
        return round(lat[min(len(lat) - 1, int(p * (len(lat) - 1)))], 3)

    return {
        "packets": n,
        "ok": ok,
        "errors": n - ok,
        "p50_ms": pct(0.50),
        "p99_ms": pct(0.99),
        "qps": round(ok / elapsed, 1) if elapsed else 0.0,
        "mb_s": round(ok * len(payload) / elapsed / 1e6, 3) if elapsed else 0.0,
    }


def udp_throughput(port: int, n: int = 8000, size: int = 1024, window: int = 32) -> dict:
    """Windowed UDP echo throughput (batches of `window` datagrams)."""
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.settimeout(2.0)
    target = ("127.0.0.1", port)
    payload = b"y" * max(4, size)
    ok = 0
    t0 = time.perf_counter()
    sent = 0
    while sent < n:
        batch = min(window, n - sent)
        for _ in range(batch):
            sock.sendto(payload, target)
        for _ in range(batch):
            try:
                data, _ = sock.recvfrom(65535)
            except OSError:
                break
            if data == payload:
                ok += 1
        sent += batch
    elapsed = time.perf_counter() - t0
    sock.close()
    return {
        "packets": n,
        "ok": ok,
        "errors": n - ok,
        "window": window,
        "qps": round(ok / elapsed, 1) if elapsed else 0.0,
        "mb_s": round(ok * len(payload) / elapsed / 1e6, 3) if elapsed else 0.0,
    }


def tcp_first_byte(port: int, host: str, n: int = 120) -> dict:
    """Fresh TCP connect -> request -> first response byte latency."""
    lat: list[float] = []
    ok = 0
    t0 = time.perf_counter()
    for _ in range(n):
        a = time.perf_counter()
        try:
            s = socket.create_connection(("127.0.0.1", port), timeout=3.0)
            req = f"GET /small HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
            s.sendall(req.encode())
            b = s.recv(1)
            s.close()
        except OSError:
            continue
        if b:
            ok += 1
            lat.append((time.perf_counter() - a) * 1000.0)
    elapsed = time.perf_counter() - t0
    lat.sort()

    def pct(p: float) -> float:
        if not lat:
            return 0.0
        return round(lat[min(len(lat) - 1, int(p * (len(lat) - 1)))], 3)

    return {
        "connections": n,
        "ok": ok,
        "errors": n - ok,
        "p50_ms": pct(0.50),
        "p99_ms": pct(0.99),
        "conn_s": round(ok / elapsed, 1) if elapsed else 0.0,
    }


def print_row(r: dict) -> None:
    if r.get("error"):
        print(f"  {r['name']:<28} ERROR {r['error'][:90]}")
        return
    if r["kind"] == "conn":
        print(
            f"  {r['name']:<28} conn={r.get('connections', 0):<4} "
            f"p50={r.get('p50_ms', 0):>7.2f} p99={r.get('p99_ms', 0):>7.2f} "
            f"conn/s={r.get('conn_s', 0):>8.1f} "
            f"sys/conn={str(r.get('server_syscalls_per_conn')):>7} err={r['errors']}"
        )
    elif r["kind"] == "udp":
        print(
            f"  {r['name']:<28} pkt/s={r.get('qps', 0):>9.1f} "
            f"MB/s={r.get('mb_s', 0):>7.3f} p50={r.get('p50_ms', 0):>7.3f} "
            f"p99={r.get('p99_ms', 0):>7.3f} err={r['errors']}"
        )
    elif r["kind"] == "latency":
        print(
            f"  {r['name']:<28} c={r['concurrency']:<3} qps={r.get('qps', 0):>9.0f} "
            f"p50={r.get('p50_ms', 0):>7.2f} p95={r.get('p95_ms', 0):>7.2f} "
            f"p99={r.get('p99_ms', 0):>7.2f} "
            f"srv={r['server_cpu_pct']:>6.1f}% cli={r['client_cpu_pct']:>6.1f}% "
            f"sys/req={str(r.get('server_syscalls_per_req')):>6} "
            f"alloc/req={str(r.get('server_allocs_per_req')):>6} err={r['errors']}"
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


def measure_conn(name: str, path: str, port: int, host: str, env: dict) -> dict:
    s0, c0 = ticks(SRV_PID), ticks(CLI_PID)
    sc0 = syscall_total(SRV_PID)
    t0 = time.monotonic()
    out = tcp_first_byte(port, host)
    wall = time.monotonic() - t0
    d_s, d_c = ticks(SRV_PID) - s0, ticks(CLI_PID) - c0
    time.sleep(0.15)
    sc1 = syscall_total(SRV_PID)
    res = base_result(name, path, "conn", env)
    res.update(out)
    res["server_cpu_pct"] = cpu_pct(d_s, wall)
    res["client_cpu_pct"] = cpu_pct(d_c, wall)
    res["elapsed_s"] = round(wall, 3)
    if out["ok"] and sc0 is not None and sc1 is not None:
        res["server_syscalls_per_conn"] = round((sc1 - sc0) / out["ok"], 2)
    return res


def measure_udp(name: str, path: str, fn, port: int, env: dict, **kw) -> dict:
    s0, c0 = ticks(SRV_PID), ticks(CLI_PID)
    sc0 = syscall_total(SRV_PID)
    t0 = time.monotonic()
    out = fn(port, **kw)
    wall = time.monotonic() - t0
    d_s, d_c = ticks(SRV_PID) - s0, ticks(CLI_PID) - c0
    time.sleep(0.15)
    sc1 = syscall_total(SRV_PID)
    res = base_result(name, path, "udp", env)
    res.update(out)
    res["server_cpu_pct"] = cpu_pct(d_s, wall)
    res["client_cpu_pct"] = cpu_pct(d_c, wall)
    res["elapsed_s"] = round(wall, 3)
    if out.get("ok") and sc0 is not None and sc1 is not None:
        res["server_syscalls_per_packet"] = round((sc1 - sc0) / out["ok"], 2)
    return res


def measure_all() -> None:
    global SRV_PID, CLI_PID
    only = os.environ.get("BENCH_ONLY", "").strip().lower()

    def want(group: str) -> bool:
        return only in ("", "full", group)

    h1_url = f"http://{HOST_H1}:{PUB_HTTP}/small"
    h1_extra = ["-addr", f"127.0.0.1:{PUB_HTTP}", "-host", HOST_H1]
    h2_url = f"https://{HOST_PASS}:{PUB_TLS}/small"
    h2_extra = ["-addr", f"127.0.0.1:{PUB_TLS}", "-sni", HOST_PASS, "-insecure", "-http2"]
    big = f"/big?bytes={LARGE_BYTES}"

    if want("h1"):
        say("3. L7 域名路由 h1（1 KiB，keep-alive，c32/c200；直连对照）")
        direct_url = f"http://127.0.0.1:{BACK_PLAIN}/small"
        for c in (32, 200):
            r = measure_latency(
                f"h1_direct_c{c}", "direct", c, direct_url, [], ENV,
                note_text="direct Go backend, no proxy",
            )
            RESULTS.append(r)
            print_row(r)
        wait_pool()
        warm_latency(h1_url, h1_extra, conc=8, n=80)
        for c in (32, 200):
            r = measure_latency(
                f"h1_domain_c{c}", "domain_l7", c, h1_url, h1_extra, ENV,
                note_text="domain plaintext Host route, no paths",
            )
            RESULTS.append(r)
            print_row(r)

        say("3c. h1 新连接（c32，含完整连接建立与首字节）")
        wait_pool()
        r = measure_latency(
            "h1_fresh_c32", "domain_l7", 32, h1_url, h1_extra + ["-fresh"], ENV,
            note_text="fresh TCP connection per request",
        )
        RESULTS.append(r)
        print_row(r)

    if want("h2"):
        say("4. h2：v4 无 TLS 终止，只能在 tls_upstream 直通上端到端测 h2")
        wait_pool()
        warm_latency(h2_url, h2_extra, conc=16, n=100)
        for c in (32, 200):
            r = measure_latency(
                f"h2_passthrough_c{c}", "domain_tls_passthrough", c, h2_url, h2_extra, ENV,
                note_text="h2 end-to-end through domain tls_upstream (L7 h2 not reachable in v4)",
            )
            RESULTS.append(r)
            print_row(r)

    if want("tcp") or want("port"):
        say("5. 端口映射 TCP 大响应（1 GiB/stream；直连对照）")
        wait_pool(timeout=20)
        for name, path, url, extra, text in [
            ("large_direct_plain", "direct", f"http://127.0.0.1:{BACK_PLAIN}{big}", [], "direct plain baseline"),
            ("large_port_tcp", "kind_port", f"http://127.0.0.1:{PORTMAP}{big}", [], "kind=port tcp mapping"),
        ]:
            r = measure_throughput(name, path, url, extra, ENV, streams=1, note_text=text)
            RESULTS.append(r)
            print_row(r)

    if want("tls"):
        say("6. TLS 直通大响应（tls_upstream → Go TLS backend；直连对照）")
        wait_pool(timeout=20)
        for name, path, url, extra, text in [
            (
                "large_direct_tls", "direct",
                f"https://{HOST_PASS}:{BACK_TLS}{big}",
                ["-addr", f"127.0.0.1:{BACK_TLS}", "-sni", HOST_PASS, "-insecure"],
                "direct TLS baseline",
            ),
            (
                "large_tls_passthrough", "domain_tls_passthrough",
                f"https://{HOST_PASS}:{PUB_TLS}{big}",
                ["-addr", f"127.0.0.1:{PUB_TLS}", "-sni", HOST_PASS, "-insecure"],
                "domain tls_upstream passthrough, no decryption",
            ),
        ]:
            r = measure_throughput(name, path, url, extra, ENV, streams=1, note_text=text)
            RESULTS.append(r)
            print_row(r)

    if want("udp"):
        say("7. UDP 端口映射（直连对照）：stop-and-wait 延迟 + 窗口吞吐")
        for name, path, port in [
            ("udp_direct", "direct", BACK_UDP),
            ("udp_portmap", "kind_port_udp", PORT_UDP),
        ]:
            time.sleep(0.3)
            r = measure_udp(name + "_lat", path, udp_latency, port, ENV, n=1000, size=256)
            RESULTS.append(r)
            print_row(r)
            r = measure_udp(name + "_tput", path, udp_throughput, port, ENV, n=8000, size=1024, window=32)
            RESULTS.append(r)
            print_row(r)

    if want("conn"):
        say("8. 新连接 accept → 首字节（直连对照）")
        for name, path, port, host in [
            ("conn_direct", "direct", BACK_PLAIN, "bench"),
            ("conn_domain", "domain_l7", PUB_HTTP, HOST_H1),
        ]:
            r = measure_conn(name, path, port, host, ENV)
            RESULTS.append(r)
            print_row(r)

    if not RESULTS:
        note(f"BENCH_ONLY={only!r} matched no group; running full suite")
        os.environ["BENCH_ONLY"] = ""
        measure_all()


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
        "v4 has no TLS termination: L7 is HTTP/1.1 only. h2 rows are end-to-end through domain tls_upstream, not L7 h2.",
        "UDP rows are stop-and-wait latency and 32-datagram window throughput against a local UDP echo backend.",
        "conn rows are fresh TCP connect -> HTTP request -> first response byte, with server syscalls per connection from the profiler.",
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
        print_row(r)
    print(f"\n  JSON: {OUT.relative_to(ROOT)}")


def main() -> int:
    global ENV, SRV_PID, CLI_PID
    say("P0 bench: v4 data plane (domain/port)")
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
