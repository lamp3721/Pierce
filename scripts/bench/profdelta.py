#!/usr/bin/env python3
"""Print key=value deltas between two profiles written by scripts/bench/prof.c.

  profdelta.py <before.json> <after.json>
"""
import json
import sys

KEYS = ["read", "write", "readv", "writev", "recv", "send", "recvfrom", "sendto",
        "splice", "pipe2", "dup", "accept4", "connect", "close",
        "epoll_wait", "epoll_ctl", "fcntl"]


def load(path):
    with open(path) as f:
        return json.load(f)


def main():
    a, b = load(sys.argv[1]), load(sys.argv[2])
    for k in KEYS:
        print(f"{k}={b['calls'].get(k, 0) - a['calls'].get(k, 0)}")
    aa, ab = a["alloc"], b["alloc"]
    print(f"alloc_n={ab['n'] - aa['n']}")
    print(f"alloc_bytes={ab['bytes'] - aa['bytes']}")
    print(f"alloc_free={ab['free'] - aa['free']}")
    for i in range(5):
        print(f"alloc_bucket{i}_n={ab['bucket_n'][i] - aa['bucket_n'][i]}")
        print(f"alloc_bucket{i}_bytes={ab['bucket_bytes'][i] - aa['bucket_bytes'][i]}")
    print(f"elapsed_ms={b['t_ms'] - a['t_ms']}")


if __name__ == "__main__":
    main()
