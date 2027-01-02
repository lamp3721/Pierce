#!/usr/bin/env bash
# Pierce P0 benchmark — repeatable low-latency / high-throughput baseline.
#
#   bash scripts/bench.sh
#
# Self-contained: builds the helpers, starts pierced + pierce-server +
# pierce-client + backends, creates the v4 domain/port routes, measures L7 h1,
# TLS passthrough/h2, large responses, TCP/UDP port mappings and connection
# setup, then writes docs/bench-v4.json and prints a summary.
#
# The actual driver is scripts/bench/driver.py (Python stdlib only, no network).
# Ports: API 18180, tunnel 19100, public 18200/18243, port maps 18281/18282,
#        backends 19301/19302/19303 — deliberately outside scripts/e2e.sh ranges.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# Keep the noexec /tmp off the build path (see project memory).
export TMPDIR="${TMPDIR:-/root/.cache/go-tmp}"
mkdir -p "$TMPDIR"

# Cargo/go are not always on a minimal PATH.
[ -x "$HOME/.cargo/bin/cargo" ] && export PATH="$HOME/.cargo/bin:$PATH"
if ! command -v go >/dev/null 2>&1 && [ -x /other/runtimes/go/bin/go ]; then
  export PATH="/other/runtimes/go/bin:$PATH"
fi

exec python3 "$ROOT/scripts/bench/driver.py" "$@"
