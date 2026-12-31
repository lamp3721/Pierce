#!/usr/bin/env python3
"""Live stats helper for scripts/bench.sh (talks to pierce-server's unix control port).

  ctl.py field <sock> <client> <idle_conns|work_conns|online>   -> prints one value
  ctl.py sample <sock> <client> <seconds> <interval_ms>         -> JSON summary while sampling
"""
import json
import socket
import sys
import time


def stats(sock_path):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(3.0)
    s.connect(sock_path)
    s.sendall(b'{"op":"stats"}\n')
    buf = b""
    while b"\n" not in buf:
        chunk = s.recv(65536)
        if not chunk:
            break
        buf += chunk
    s.close()
    line = buf.split(b"\n", 1)[0]
    return json.loads(line)["stats"]


def field(sock, client, name):
    st = stats(sock)
    c = st["clients"].get(client, {})
    v = c.get(name, 0)
    if name == "online":
        print("1" if v else "0")
    else:
        print(int(v))


def sample(sock, client, seconds, interval_ms):
    end = time.time() + seconds
    min_idle, max_idle, max_work, max_active = None, 0, 0, 0
    n = 0
    while time.time() < end:
        st = stats(sock)
        c = st["clients"].get(client, {})
        idle = int(c.get("idle_conns", 0))
        work = int(c.get("work_conns", 0))
        active = int(st.get("active_streams", 0))
        min_idle = idle if min_idle is None else min(min_idle, idle)
        max_idle = max(max_idle, idle)
        max_work = max(max_work, work)
        max_active = max(max_active, active)
        n += 1
        time.sleep(interval_ms / 1000.0)
    print(json.dumps({
        "client": client, "n": n,
        "min_idle": min_idle or 0, "max_idle": max_idle,
        "max_work": max_work, "max_active": max_active,
    }))


if __name__ == "__main__":
    if len(sys.argv) < 2:
        print(__doc__)
        sys.exit(2)
    cmd = sys.argv[1]
    if cmd == "field":
        field(sys.argv[2], sys.argv[3], sys.argv[4])
    elif cmd == "sample":
        sample(sys.argv[2], sys.argv[3], float(sys.argv[4]), float(sys.argv[5]))
    else:
        print(__doc__)
        sys.exit(2)
