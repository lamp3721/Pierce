#!/usr/bin/env python3
"""C-batch verification (run outside e2e).

Checks:
  C1  h2 200 concurrent streams -> no 502 (integration test, includes global
      `tls_termination_http1_and_h2` which asserts errors/busy == 0).
  C2  public connection budget: open 1000 idle h1 keep-alive connections
      against max_public_conns=250 -> rejected > 0, server fd delta bounded;
      after idle_sec=3 the idle sockets are closed and permits recover.
  C3  per-tunnel upstream quota: 200 concurrent requests with /hold?ms=50 and
      upstream_max_per_tunnel=32 -> all 200 succeed (no 502/503), elapsed shows
      throttling, then a second wave + a concurrent other-tunnel request prove
      recovery and per-tunnel isolation.

Run: python3 scripts/bench/c-verify.py
"""
from __future__ import annotations

import importlib.util
import json
import os
import socket
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "bench"))
spec = importlib.util.spec_from_file_location("drv", ROOT / "scripts" / "bench" / "driver.py")
d = importlib.util.module_from_spec(spec)
spec.loader.exec_module(d)

MAX_PUBLIC = 250
IDLE_SEC = 3
UPSTREAM_MAX = 32
PERMIT_WAIT_MS = 3000
TOTAL_IDLE = 1000


def ctl_stats() -> dict:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5)
    s.connect(str(d.SOCK))
    s.sendall(b'{"op":"stats"}\n')
    buf = b""
    while b"\n" not in buf:
        chunk = s.recv(65536)
        if not chunk:
            break
        buf += chunk
    s.close()
    return json.loads(buf.split(b"\n", 1)[0])["stats"]


def fd_count(pid: int) -> int:
    return len(os.listdir(f"/proc/{pid}/fd"))


def read_http_response(sock: socket.socket):
    buf = b""
    while b"\r\n\r\n" not in buf:
        chunk = sock.recv(4096)
        if not chunk:
            return None
        buf += chunk
        if len(buf) > 64 * 1024:
            return None
    head, rest = buf.split(b"\r\n\r\n", 1)
    first = head.split(b"\r\n", 1)[0]
    if not first.startswith(b"HTTP/1.1 200"):
        return None
    cl = 0
    for line in head.split(b"\r\n"):
        if line.lower().startswith(b"content-length:"):
            cl = int(line.split(b":", 1)[1].strip())
    while len(rest) < cl:
        chunk = sock.recv(4096)
        if not chunk:
            break
        rest += chunk
    return head


def try_idle_conn(_):
    try:
        s = socket.create_connection(("127.0.0.1", d.PUB_HTTP), timeout=3)
        s.settimeout(3)
        s.sendall(
            b"GET /small HTTP/1.1\r\nHost: h1.bench.test\r\n"
            b"Connection: keep-alive\r\n\r\n"
        )
        if read_http_response(s) is not None:
            return s
        s.close()
    except Exception:
        pass
    return None


def main() -> int:
    # C1: integration test (200 h2 streams through the L7 builder).
    env = d.build_env()
    for k in (
        "PIERCE_MAX_PUBLIC_CONNS",
        "PIERCE_PUBLIC_IDLE_SEC",
        "PIERCE_UPSTREAM_MAX_PER_TUNNEL",
        "PIERCE_UPSTREAM_PERMIT_WAIT_MS",
    ):
        env.pop(k, None)
    r = subprocess.run(
        ["cargo", "test", "--test", "integration", "tls_termination_http1_and_h2"],
        cwd=ROOT / "rust",
        env=env,
        capture_output=True,
        text=True,
    )
    print(f"C1 integration (200 h2 streams, 502=0): rc={r.returncode}")
    if r.returncode != 0:
        print(r.stdout[-2000:])
        print(r.stderr[-2000:])
        return 1

    d.prepare_dirs()
    d.stop_all()
    d.build()
    os.environ["PIERCE_MAX_PUBLIC_CONNS"] = str(MAX_PUBLIC)
    os.environ["PIERCE_PUBLIC_IDLE_SEC"] = str(IDLE_SEC)
    os.environ["PIERCE_UPSTREAM_MAX_PER_TUNNEL"] = str(UPSTREAM_MAX)
    os.environ["PIERCE_UPSTREAM_PERMIT_WAIT_MS"] = str(PERMIT_WAIT_MS)

    try:
        d.gen_cert()
        d.start_stack()
        srv = d.find_pid(f"pierce-server --control unix:{d.SOCK}") or 0
        cli = d.PROCS["pierce-client"].pid
        if not srv:
            raise RuntimeError("pierce-server pid not found")

        # ---------------- C2 ----------------
        base_fd = fd_count(srv)
        with ThreadPoolExecutor(max_workers=100) as ex:
            accepted = [s for s in ex.map(try_idle_conn, range(TOTAL_IDLE)) if s]
        st = ctl_stats()
        rejected = int(st["rejected"])
        after_fd = fd_count(srv)
        print(
            f"C2 idle burst: accepted={len(accepted)}/{TOTAL_IDLE} "
            f"rejected={rejected} fd_delta={after_fd - base_fd} "
            f"(max_public={MAX_PUBLIC})"
        )
        assert rejected > 0, "cap must reject excess public connections"
        # Each live public connection costs two server fds: the downstream
        # socket and its borrowed work socket. The cap bounds the pair.
        assert after_fd - base_fd <= 2 * MAX_PUBLIC + 40, (
            f"server fd delta {after_fd - base_fd} exceeds 2x public cap {MAX_PUBLIC}"
        )

        # Idle TTL: the server closes the accepted idle sockets and frees permits.
        time.sleep(IDLE_SEC + 1.5)
        closed = 0
        for s in accepted:
            try:
                s.settimeout(1)
                if s.recv(1) == b"":
                    closed += 1
            except Exception:
                pass
        ttl_fd = fd_count(srv)
        print(
            f"C2 idle TTL ({IDLE_SEC}s): closed_by_server={closed}/{len(accepted)} "
            f"fd_delta_after_ttl={ttl_fd - base_fd}"
        )
        assert closed >= max(1, len(accepted) - 5), "idle keep-alive connections must be reaped"
        # Permit recovery: a fresh request must still work.
        probe = try_idle_conn(None)
        assert probe is not None, "public permit did not recover after idle TTL"
        probe.close()
        for s in accepted:
            try:
                s.close()
            except Exception:
                pass

        # L7 path (hyper keep-alive) must use the same connection-level idle TTL.
        l7conn = socket.create_connection(("127.0.0.1", d.PUB_HTTP), timeout=3)
        l7conn.settimeout(3)
        l7conn.sendall(
            f"GET /small HTTP/1.1\r\nHost: {d.HOST_L7}\r\n"
            "Connection: keep-alive\r\n\r\n".encode()
        )
        assert read_http_response(l7conn) is not None
        time.sleep(IDLE_SEC + 1.5)
        l7conn.settimeout(1)
        try:
            l7_eof = l7conn.recv(1) == b""
        except Exception:
            l7_eof = False
        l7conn.close()
        print(f"C2 L7 idle TTL ({IDLE_SEC}s): closed_by_server={l7_eof}")
        assert l7_eof, "idle L7 keep-alive connection must be reaped"

        # ---------------- C3 ----------------
        l7_url = f"http://{d.HOST_L7}:{d.PUB_HTTP}/hold?ms=50"
        h1_url = f"http://{d.HOST_H1}:{d.PUB_HTTP}/small"
        l7_args = [
            "latency",
            "-url", l7_url, "-addr", f"127.0.0.1:{d.PUB_HTTP}",
            "-host", d.HOST_L7, "-conc", "200", "-n", "1", "-timeout", "15000",
        ]
        wave = d.run_loadgen(l7_args)
        st = ctl_stats()
        busy = int(st["tunnels"]["l7"].get("busy", 0))
        errors = int(st["tunnels"]["l7"]["errors"])
        print(
            f"C3 wave1: total={wave['total']} errors={wave['errors']} "
            f"elapsed={wave['elapsed']}s tunnel_errors={errors} busy={busy}"
        )
        assert wave["total"] == 200 and wave["errors"] == 0
        assert errors == 0 and busy == 0
        assert wave["elapsed"] > 0.2, "quota 32 should throttle 200 x 50ms requests"

        # Wave2 concurrently with another tunnel on the same client.
        p = subprocess.Popen(
            [str(d.BIN / "loadgen")] + l7_args, stdout=subprocess.PIPE, text=True
        )
        time.sleep(0.05)
        h1 = d.run_loadgen(
            [
                "latency", "-url", h1_url, "-addr", f"127.0.0.1:{d.PUB_HTTP}",
                "-host", d.HOST_H1, "-conc", "8", "-n", "8", "-timeout", "5000",
            ]
        )
        out2 = p.communicate(timeout=20)[0]
        wave2 = json.loads([ln for ln in out2.splitlines() if ln.strip()][-1])
        st = ctl_stats()
        busy2 = int(st["tunnels"]["l7"].get("busy", 0))
        errors2 = int(st["tunnels"]["l7"]["errors"])
        print(
            f"C3 wave2+isolation: l7 total={wave2['total']} errors={wave2['errors']} "
            f"l7 tunnel_errors={errors2} busy={busy2} | "
            f"h1 total={h1['total']} errors={h1['errors']}"
        )
        assert wave2["total"] == 200 and wave2["errors"] == 0
        assert errors2 == 0 and busy2 == 0
        assert h1["total"] == 64 and h1["errors"] == 0

        print("C verification PASS")
        return 0
    finally:
        d.stop_all()


if __name__ == "__main__":
    sys.exit(main())
