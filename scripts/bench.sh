#!/usr/bin/env bash
# Pierce data-plane benchmark — one command, repeatable baseline.
#
#   bash scripts/bench.sh
#
# Measures (all through the real proxied path, loopback, this container):
#   - small-request latency p50/p99 (port/direct, http L7, https TLS; keep-alive & fresh conn)
#   - single-stream / 16-stream throughput
#   - RSS and CPU at 100 / 500 concurrent connections, idle CPU
#   - per-connection setup cost, pool hit/miss behaviour (pool_target / pool_low / pool_max)
#   - syscall + allocation counts per connection (LD_PRELOAD profiler: scripts/bench/prof.c)
#   - splice vs copy microbenchmark (scripts/bench/splice_bench.c)
#
# Results: tmp-bench/results.txt (key=value), tmp-bench/baseline.json, console table.
# NOTE: does not rebuild Rust (uses rust/target/release/pierce-{server,client} as-is);
#       rebuilds the Go control plane + helpers into tmp-bench/bin.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORK="$ROOT/tmp-bench"
BIN="$WORK/bin"
PROF="$WORK/prof"
API="http://127.0.0.1:28080"
GW="127.0.0.1:28443"
GWPORT=28443
TUN="127.0.0.1:27000"
PORT=28181
BACK="127.0.0.1:29001"
SOCK="$WORK/data/control.sock"
RES="$WORK/results.txt"
BASE="$WORK/baseline.json"

HOST_HTTPS="app.bench.test"
HOST_HTTP="api.bench.test"
CTL="$ROOT/scripts/bench/ctl.py"
PROFDELTA="$ROOT/scripts/bench/profdelta.py"
RS="$ROOT/rust/target/release/pierce-server"
RC="$ROOT/rust/target/release/pierce-client"

export TMPDIR=/root/.cache/go-tmp
mkdir -p "$TMPDIR" "$BIN" "$WORK/certs"
export PATH="$HOME/.cargo/bin:$PATH"

say() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
record() { printf '%s=%s\n' "$1" "$2" >> "$RES"; printf '  %-40s %s\n' "$1" "$2"; }
jf() { python3 -c 'import sys,json;d=json.load(sys.stdin);print(d.get(sys.argv[1],""))' "$1"; }
top_reason() { python3 -c 'import sys,json
d=json.load(sys.stdin); r=d.get("reasons") or {}
print(max(r, key=r.get) if r else "")'; }

stop_stack() {
  [ -n "${PIERCED_PID:-}" ] && kill "$PIERCED_PID" 2>/dev/null
  [ -n "${DCLIENT_PID:-}" ] && kill "$DCLIENT_PID" 2>/dev/null
  [ -n "${MCLIENT_PID:-}" ] && kill "$MCLIENT_PID" 2>/dev/null
  pkill -f "pierce-server --control unix:$SOCK" 2>/dev/null
  pkill -f "pierce-client --config $WORK/" 2>/dev/null
  pkill -f "$BIN/pierced --config $WORK/pierced.toml" 2>/dev/null
  sleep 0.3
  PIERCED_PID=""; DCLIENT_PID=""; MCLIENT_PID=""; SRV_PID=""
}
cleanup() {
  stop_stack
  [ -n "${BACK_PID:-}" ] && kill "$BACK_PID" 2>/dev/null
  pkill -f "$BIN/backend -addr $BACK" 2>/dev/null
}
trap cleanup EXIT

rss_kb() { awk '/VmRSS/{print $2}' "/proc/$1/status" 2>/dev/null || echo 0; }
all_rss_kb() {
  local sum=0 p
  for p in "$PIERCED_PID" "$SRV_PID" "$DCLIENT_PID" "$MCLIENT_PID"; do
    [ -n "$p" ] && sum=$((sum + $(rss_kb "$p")))
  done
  echo "$sum"
}
cpu_pct() { # pid seconds
  python3 - "$1" "$2" <<'PY'
import sys, time
pid, dur = int(sys.argv[1]), float(sys.argv[2])
def ticks(p):
    try:
        f = open(f"/proc/{p}/stat").read().rsplit(")", 1)[1].split()
        return int(f[11]) + int(f[12])
    except Exception:
        return 0
t0 = ticks(pid); time.sleep(dur); t1 = ticks(pid)
print(round((t1 - t0) / 100.0 / dur * 100.0, 1))
PY
}
stat_field() { python3 "$CTL" field "$SOCK" "$1" "$2"; }
wait_idle() { # client min timeout_s
  local c=$1 min=$2 to=${3:-15}
  local end=$(( $(date +%s%N) / 1000000 + to * 1000 ))
  while :; do
    local v; v=$(stat_field "$c" idle_conns 2>/dev/null || echo 0)
    if [ "${v:-0}" -ge "$min" ]; then echo "$v"; return 0; fi
    if [ $(( $(date +%s%N) / 1000000 )) -ge "$end" ]; then echo "${v:-0}"; return 1; fi
    sleep 0.05
  done
}
auth_get() { curl -s "$API$1" -H "Authorization: Bearer $TOKEN"; }
auth_put() { curl -s -X PUT "$API$1" -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' -d "$2"; }
auth_post() { curl -s -X POST "$API$1" -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' -d "$2"; }
set_settings() { auth_put /api/settings "$1" >/dev/null; sleep 0.4; }
pfield() { # prof json file field
  python3 -c 'import json,sys
try:
    d=json.load(open(sys.argv[1]))
except Exception:
    print(0); raise SystemExit
k=sys.argv[2]
print(d["alloc"]["n"] if k=="alloc_n" else d["calls"].get(k,0))' "$1" "$2"
}

# ---------------------------------------------------------------- 0. pre-clean + build helpers
say "0. 构建辅助工具（不改 Rust 源码）"
stop_stack
pkill -f "$BIN/backend -addr $BACK" 2>/dev/null
rm -rf "$WORK/data" "$PROF" "$WORK/ids.env"
mkdir -p "$WORK/data" "$PROF"
: > "$RES"

[ -x "$RS" ] && [ -x "$RC" ] || { echo "missing rust release binaries: $RS / $RC"; exit 1; }
TMPDIR=/root/.cache/go-tmp go build -o "$BIN/backend" "$ROOT/scripts/bench/backend.go" || exit 1
TMPDIR=/root/.cache/go-tmp go build -o "$BIN/loadgen" "$ROOT/scripts/bench/loadgen.go" || exit 1
( cd "$ROOT/go" && TMPDIR=/root/.cache/go-tmp go build -o "$BIN/pierced" ./cmd/pierced ) || exit 1
gcc -O2 -shared -fPIC -o "$BIN/prof.so" "$ROOT/scripts/bench/prof.c" -ldl -lpthread || exit 1
gcc -O2 -o "$BIN/splice_bench" "$ROOT/scripts/bench/splice_bench.c" -lpthread || exit 1
record rust_server_sha256 "$(sha256sum "$RS" | cut -c1-16)"
record rust_client_sha256 "$(sha256sum "$RC" | cut -c1-16)"

# ---------------------------------------------------------------- 0b. microbench
say "0b. splice / copy / pipe 微基准（scripts/bench/splice_bench.c）"
while IFS='=' read -r k v; do record "micro_$k" "$v"; done < <("$BIN/splice_bench")

# ---------------------------------------------------------------- 1. stack
say "1. 起后端、证书、pierced、客户端"
"$BIN/backend" -addr "$BACK" >"$WORK/backend.log" 2>&1 &
BACK_PID=$!
sleep 0.4
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=$HOST_HTTPS" \
  -addext "subjectAltName=DNS:$HOST_HTTPS,DNS:$HOST_HTTP" \
  -keyout "$WORK/certs/bench.key" -out "$WORK/certs/bench.crt" 2>/dev/null

cat > "$WORK/pierced.toml" <<EOF
listen          = "127.0.0.1:28080"
data_dir        = "$WORK/data"
rust_bin        = "$RS"
gateway_listen  = "$GW"
tunnel_listen   = "$TUN"
ingress_enabled = false
admin_user      = "admin"
admin_password  = "admin123"
pool_target     = 32
pool_low        = 8
pool_max        = 128
http_idle_per_tunnel = 32
port_range      = "28181-28190"
heartbeat_sec   = 15
web_dir         = "$ROOT/web/dist"
EOF

start_pierced() {
  local prof="${1:-}"
  if [ "$prof" = prof ]; then
    rm -f "$PROF"/*.json
    env LD_PRELOAD="$BIN/prof.so" PIERCE_PROF_DIR="$PROF" "$BIN/pierced" --config "$WORK/pierced.toml" >"$WORK/pierced.log" 2>&1 &
  else
    "$BIN/pierced" --config "$WORK/pierced.toml" >"$WORK/pierced.log" 2>&1 &
  fi
  PIERCED_PID=$!
  for i in $(seq 1 80); do curl -sf "$API/api/health" >/dev/null 2>&1 && break; sleep 0.1; done
  for i in $(seq 1 50); do SRV_PID=$(pgrep -f "pierce-server --control unix:$SOCK" | head -1); [ -n "$SRV_PID" ] && break; sleep 0.1; done
  TOKEN=$(curl -s -X POST "$API/api/auth/login" -H 'Content-Type: application/json' \
    -d '{"username":"admin","password":"admin123"}' | python3 -c 'import sys,json;print(json.load(sys.stdin)["token"])')
  AUTH="Authorization: Bearer $TOKEN"
}
start_clients() {
  local prof="${1:-}"
  if [ "$prof" = prof ]; then
    env LD_PRELOAD="$BIN/prof.so" PIERCE_PROF_DIR="$PROF" "$RC" --config "$WORK/direct.toml" --webui-listen 127.0.0.1:0 >"$WORK/direct.log" 2>&1 &
    DCLIENT_PID=$!
    env LD_PRELOAD="$BIN/prof.so" PIERCE_PROF_DIR="$PROF" "$RC" --config "$WORK/multi.toml" --webui-listen 127.0.0.1:0 >"$WORK/multi.log" 2>&1 &
    MCLIENT_PID=$!
  else
    "$RC" --config "$WORK/direct.toml" --webui-listen 127.0.0.1:0 >"$WORK/direct.log" 2>&1 &
    DCLIENT_PID=$!
    "$RC" --config "$WORK/multi.toml" --webui-listen 127.0.0.1:0 >"$WORK/multi.log" 2>&1 &
    MCLIENT_PID=$!
  fi
}

start_pierced

CL1=$(curl -s -X POST "$API/api/clients" -H "$AUTH" -H 'Content-Type: application/json' -d '{"name":"direct"}')
CID1=$(python3 -c 'import sys,json;print(json.loads(sys.argv[1])["client"]["id"])' "$CL1")
TOK1=$(python3 -c 'import sys,json;print(json.loads(sys.argv[1])["token"])' "$CL1")
CL2=$(curl -s -X POST "$API/api/clients" -H "$AUTH" -H 'Content-Type: application/json' -d '{"name":"multi"}')
CID2=$(python3 -c 'import sys,json;print(json.loads(sys.argv[1])["client"]["id"])' "$CL2")
TOK2=$(python3 -c 'import sys,json;print(json.loads(sys.argv[1])["token"])' "$CL2")
for dom in "$HOST_HTTPS" "$HOST_HTTP"; do
  python3 -c 'import json,sys;print(json.dumps({"domain":sys.argv[1],"cert_pem":open(sys.argv[2]).read(),"key_pem":open(sys.argv[3]).read()}))' \
    "$dom" "$WORK/certs/bench.crt" "$WORK/certs/bench.key" > "$WORK/cert.json"
  curl -s -o /dev/null -X POST "$API/api/certs" -H "$AUTH" -H 'Content-Type: application/json' --data-binary @"$WORK/cert.json"
done
cat > "$WORK/direct.toml" <<EOF
server    = "$TUN"
client_id = "$CID1"
token     = "$TOK1"
pool      = 32
pool_max  = 128
EOF
cat > "$WORK/multi.toml" <<EOF
server    = "$TUN"
client_id = "$CID2"
token     = "$TOK2"
pool      = 32
pool_max  = 128
EOF
auth_post /api/tunnels "{\"name\":\"p-direct\",\"client_id\":\"$CID1\",\"mode\":\"port\",\"bind_port\":$PORT,\"local\":\"$BACK\",\"enabled\":true}" >/dev/null
auth_post /api/tunnels "{\"name\":\"m-http\",\"client_id\":\"$CID2\",\"mode\":\"http\",\"domains\":[\"$HOST_HTTP\"],\"path_prefix\":\"/\",\"local\":\"$BACK\",\"enabled\":true}" >/dev/null
auth_post /api/tunnels "{\"name\":\"m-https\",\"client_id\":\"$CID2\",\"mode\":\"https\",\"domains\":[\"$HOST_HTTPS\"],\"path_prefix\":\"/\",\"local\":\"$BACK\",\"enabled\":true}" >/dev/null
start_clients

wait_clients() {
  local to=${1:-15}
  local end=$(( $(date +%s%N) / 1000000 + to * 1000 ))
  while :; do
    local o1 i1 o2 i2
    o1=$(stat_field "$CID1" online 2>/dev/null || echo 0)
    i1=$(stat_field "$CID1" idle_conns 2>/dev/null || echo 0)
    o2=$(stat_field "$CID2" online 2>/dev/null || echo 0)
    i2=$(stat_field "$CID2" idle_conns 2>/dev/null || echo 0)
    if [ "$o1" = "1" ] && [ "$i1" -ge 32 ] && [ "$o2" = "1" ] && [ "$i2" -ge 32 ]; then
      echo "direct idle=$i1 work=$(stat_field "$CID1" work_conns) | multi idle=$i2 work=$(stat_field "$CID2" work_conns)"
      return 0
    fi
    if [ $(( $(date +%s%N) / 1000000 )) -ge "$end" ]; then
      echo "TIMEOUT direct online=$o1 idle=$i1 multi online=$o2 idle=$i2"
      return 1
    fi
    sleep 0.1
  done
}
say "  等待两个客户端上线且池预热到 32"
wait_clients 20 || exit 1

# ---------------------------------------------------------------- 2. latency (port / direct)
say "2. 端口直达（单隧道绑定直连）延迟"
out=$("$BIN/loadgen" latency -url "http://127.0.0.1:$PORT/small" -conc 1 -n 2000)
record lat_port_keepalive_p50_ms "$(echo "$out" | jf p50_ms)"
record lat_port_keepalive_p99_ms "$(echo "$out" | jf p99_ms)"
record lat_port_keepalive_rps "$(echo "$out" | jf rps)"

out=$("$BIN/loadgen" latency -url "http://127.0.0.1:$PORT/small" -fresh -conc 1 -n 500)
record lat_port_fresh_ok "$(echo "$out" | jf total)"
record lat_port_fresh_errors "$(echo "$out" | jf errors)"
record lat_port_fresh_p50_ms "$(echo "$out" | jf p50_ms)"
record lat_port_fresh_p99_ms "$(echo "$out" | jf p99_ms)"
record lat_port_fresh_top_error "$(echo "$out" | top_reason)"
sleep 0.5

say "  burst64（pool_target=32, pool_low=8）"
out=$("$BIN/loadgen" latency -url "http://127.0.0.1:$PORT/small" -fresh -conc 64 -n 1)
record burst64_default_errors "$(echo "$out" | jf errors)"
record burst64_default_p50_ms "$(echo "$out" | jf p50_ms)"
record burst64_default_p99_ms "$(echo "$out" | jf p99_ms)"
record burst64_default_top_error "$(echo "$out" | top_reason)"
sleep 0.5

say "  4 波 × 16 并发：pool_low=8 vs pool_low=24（pool_target=32）"
out=$("$BIN/loadgen" latency -url "http://127.0.0.1:$PORT/small" -fresh -conc 16 -n 4)
record waves4x16_low8_errors "$(echo "$out" | jf errors)"
record waves4x16_low8_p99_ms "$(echo "$out" | jf p99_ms)"
sleep 0.5
set_settings '{"pool_low":24}'
sleep 0.8
out=$("$BIN/loadgen" latency -url "http://127.0.0.1:$PORT/small" -fresh -conc 16 -n 4)
record waves4x16_low24_errors "$(echo "$out" | jf errors)"
record waves4x16_low24_p99_ms "$(echo "$out" | jf p99_ms)"
set_settings '{"pool_low":8}'
sleep 0.8

say "  burst64（pool_target=64）"
set_settings '{"pool_target":64}'
idle=$(wait_idle "$CID1" 64 10)
record burst64_pt64_idle_ready "$idle"
out=$("$BIN/loadgen" latency -url "http://127.0.0.1:$PORT/small" -fresh -conc 64 -n 1)
record burst64_pt64_errors "$(echo "$out" | jf errors)"
record burst64_pt64_p50_ms "$(echo "$out" | jf p50_ms)"
record burst64_pt64_p99_ms "$(echo "$out" | jf p99_ms)"
set_settings '{"pool_target":32}'
sleep 0.5

# ---------------------------------------------------------------- 3. http / https
say "3. mode=http（L7 复用）与 mode=https（TLS 终止直通）"
wait_idle "$CID2" 32 10 >/dev/null
out=$("$BIN/loadgen" latency -url "http://$GW/small" -addr "$GW" -host "$HOST_HTTP" -conc 1 -n 2000)
record lat_http_keepalive_p50_ms "$(echo "$out" | jf p50_ms)"
record lat_http_keepalive_p99_ms "$(echo "$out" | jf p99_ms)"
record lat_http_keepalive_rps "$(echo "$out" | jf rps)"

wait_idle "$CID2" 32 10 >/dev/null
out=$("$BIN/loadgen" latency -url "http://$GW/small" -addr "$GW" -host "$HOST_HTTP" -fresh -conc 32 -n 1)
record http_fresh32_errors "$(echo "$out" | jf errors)"
record http_fresh32_p50_ms "$(echo "$out" | jf p50_ms)"
record http_fresh32_p99_ms "$(echo "$out" | jf p99_ms)"
sleep 0.5
wait_idle "$CID2" 32 10 >/dev/null
out=$("$BIN/loadgen" latency -url "http://$GW/small" -addr "$GW" -host "$HOST_HTTP" -fresh -conc 40 -n 1)
record http_fresh40_errors "$(echo "$out" | jf errors)"
record http_fresh40_p50_ms "$(echo "$out" | jf p50_ms)"
record http_fresh40_p99_ms "$(echo "$out" | jf p99_ms)"

wait_idle "$CID2" 32 10 >/dev/null
out=$("$BIN/loadgen" latency -url "https://$HOST_HTTPS:$GWPORT/small" -addr "$GW" -sni "$HOST_HTTPS" -insecure -conc 1 -n 1000)
record lat_https_keepalive_p50_ms "$(echo "$out" | jf p50_ms)"
record lat_https_keepalive_p99_ms "$(echo "$out" | jf p99_ms)"
record lat_https_keepalive_rps "$(echo "$out" | jf rps)"

wait_idle "$CID2" 32 10 >/dev/null
out=$("$BIN/loadgen" latency -url "https://$HOST_HTTPS:$GWPORT/small" -addr "$GW" -sni "$HOST_HTTPS" -insecure -fresh -conc 1 -n 200)
record lat_https_fresh_errors "$(echo "$out" | jf errors)"
record lat_https_fresh_p50_ms "$(echo "$out" | jf p50_ms)"
record lat_https_fresh_p99_ms "$(echo "$out" | jf p99_ms)"
record lat_https_fresh_top_error "$(echo "$out" | top_reason)"

# ---------------------------------------------------------------- 4. throughput
say "4. 吞吐"
wait_idle "$CID2" 32 10 >/dev/null
out=$("$BIN/loadgen" throughput -url "http://127.0.0.1:$PORT/big?bytes=268435456" -streams 1)
record thr_port_1s_mb_s "$(echo "$out" | jf mb_per_s)"
out=$("$BIN/loadgen" throughput -url "http://127.0.0.1:$PORT/big?bytes=33554432" -streams 16)
record thr_port_16s_mb_s "$(echo "$out" | jf mb_per_s)"
wait_idle "$CID2" 32 10 >/dev/null
out=$("$BIN/loadgen" throughput -url "https://$HOST_HTTPS:$GWPORT/big?bytes=134217728" -addr "$GW" -sni "$HOST_HTTPS" -insecure -streams 1)
record thr_https_1s_mb_s "$(echo "$out" | jf mb_per_s)"
wait_idle "$CID2" 32 10 >/dev/null
out=$("$BIN/loadgen" throughput -url "http://$GW/big?bytes=134217728" -addr "$GW" -host "$HOST_HTTP" -streams 1)
record thr_http_1s_mb_s "$(echo "$out" | jf mb_per_s)"

# ---------------------------------------------------------------- 5. concurrency / memory / CPU
say "5. 并发连接内存（hold）与 CPU"
hold_run() { # label conns hold_ms pool_target pool_max
  local label=$1 N=$2 HOLD=$3 PT=$4 PM=$5
  set_settings "{\"pool_target\":$PT,\"pool_max\":$PM}"
  local want=$N; [ "$PT" -lt "$want" ] && want=$PT
  local idle; idle=$(wait_idle "$CID1" "$want" 25)
  record "${label}_idle_ready" "$idle"
  rm -f "$WORK/ready"
  "$BIN/loadgen" hold -addr "127.0.0.1:$PORT" -conns "$N" -hold-ms "$HOLD" -readyfile "$WORK/ready" > "$WORK/hold_$label.json" 2>&1 &
  local hp=$!
  for i in $(seq 1 80); do [ -f "$WORK/ready" ] && break; sleep 0.05; done
  sleep 0.4
  local s; s=$(python3 "$CTL" sample "$SOCK" "$CID1" 0.8 100)
  record "${label}_ok" "$(awk '{print $1}' "$WORK/ready" 2>/dev/null)"
  record "${label}_fail" "$(awk '{print $2}' "$WORK/ready" 2>/dev/null)"
  record "${label}_pool_min_idle" "$(echo "$s" | jf min_idle)"
  record "${label}_pool_max_work" "$(echo "$s" | jf max_work)"
  record "${label}_rss_server_kb" "$(rss_kb "$SRV_PID")"
  record "${label}_rss_direct_client_kb" "$(rss_kb "$DCLIENT_PID")"
  record "${label}_rss_multi_client_kb" "$(rss_kb "$MCLIENT_PID")"
  record "${label}_rss_pierced_kb" "$(rss_kb "$PIERCED_PID")"
  record "${label}_rss_all_kb" "$(all_rss_kb)"
  wait "$hp" 2>/dev/null
  sleep 1.2
  record "${label}_rss_after_kb" "$(rss_kb "$SRV_PID")"
}

hold_run hold64_default 64 2500 32 128
hold_run hold100 100 2500 100 128
hold_run hold500 500 3500 500 600

sleep 1
record idle_cpu_server_pct "$(cpu_pct "$SRV_PID" 3)"
record idle_cpu_direct_client_pct "$(cpu_pct "$DCLIENT_PID" 3)"
record idle_cpu_multi_client_pct "$(cpu_pct "$MCLIENT_PID" 3)"

set_settings '{"pool_target":32,"pool_max":128}'
wait_idle "$CID1" 32 10 >/dev/null
"$BIN/loadgen" latency -url "http://127.0.0.1:$PORT/small" -conc 32 -dur 3 > "$WORK/load_cpu.json" 2>&1 &
lp=$!
read -r cpu_s cpu_d < <(python3 - "$SRV_PID" "$DCLIENT_PID" <<'PYC'
import sys, time
def ticks(p):
    try:
        f = open(f"/proc/{p}/stat").read().rsplit(")", 1)[1].split()
        return int(f[11]) + int(f[12])
    except Exception:
        return 0
pids = [int(x) for x in sys.argv[1:3]]
a = [ticks(p) for p in pids]
time.sleep(3)
b = [ticks(p) for p in pids]
print(" ".join(str(round((b[i] - a[i]) / 100.0 / 3.0 * 100.0, 1)) for i in range(len(pids))))
PYC
)
wait "$lp" 2>/dev/null
record load_cpu_server_pct "$cpu_s"
record load_cpu_direct_client_pct "$cpu_d"
record load_cpu_rps "$(jf rps < "$WORK/load_cpu.json")"
record load_cpu_errors "$(jf errors < "$WORK/load_cpu.json")"
record load_cpu_top_error "$(top_reason < "$WORK/load_cpu.json")"

# ---------------------------------------------------------------- 6. profiler phase
say "6. 系统调用/分配剖析（LD_PRELOAD prof.so）"
set_settings '{"pool_target":32,"pool_max":128,"pool_low":8}'
sleep 0.5
stop_stack
start_pierced prof
sleep 0.5
start_clients prof
wait_clients 20 || exit 1
SRV_PID=$(pgrep -f "pierce-server --control unix:$SOCK" | head -1)
sleep 0.5

profpid() { case "$1" in server) echo "$SRV_PID" ;; direct) echo "$DCLIENT_PID" ;; multi) echo "$MCLIENT_PID" ;; esac; }
snap() { cp "$PROF/$(profpid "$1").json" "$PROF/$1.$2.json"; }
record prof_startup_connect_server "$(pfield "$PROF/$SRV_PID.json" connect)"
record prof_startup_connect_direct_client "$(pfield "$PROF/$DCLIENT_PID.json" connect)"
record prof_startup_connect_multi_client "$(pfield "$PROF/$MCLIENT_PID.json" connect)"
record prof_startup_alloc_direct_client "$(pfield "$PROF/$DCLIENT_PID.json" alloc_n)"

say "  空闲 6s：控制连接写入次数"
for r in server direct multi; do snap "$r" idle0; done
sleep 6
for r in server direct multi; do snap "$r" idle1; done
for r in server direct multi; do
  while IFS='=' read -r k v; do record "prof_idle6s_${r}_${k}" "$v"; done < <(python3 "$PROFDELTA" "$PROF/$r.idle0.json" "$PROF/$r.idle1.json")
done

say "  一次 apply（改 pool_target 33）：控制面写入"
for r in server direct multi; do snap "$r" apply0; done
auth_put /api/settings '{"pool_target":33}' >/dev/null
sleep 0.7
for r in server direct multi; do snap "$r" apply1; done
for r in server direct multi; do
  while IFS='=' read -r k v; do record "prof_apply_${r}_${k}" "$v"; done < <(python3 "$PROFDELTA" "$PROF/$r.apply0.json" "$PROF/$r.apply1.json")
done
auth_put /api/settings '{"pool_target":32}' >/dev/null
sleep 0.6

say "  32 次新建连接（端口直达，就绪池全命中）"
wait_idle "$CID1" 32 10 >/dev/null
for r in server direct; do snap "$r" fresh0; done
out=$("$BIN/loadgen" latency -url "http://127.0.0.1:$PORT/small" -fresh -conc 1 -n 32)
record prof_fresh32_p50_ms "$(echo "$out" | jf p50_ms)"
record prof_fresh32_p99_ms "$(echo "$out" | jf p99_ms)"
record prof_fresh32_errors "$(echo "$out" | jf errors)"
sleep 0.3
for r in server direct; do snap "$r" fresh1; done
for r in server direct; do
  while IFS='=' read -r k v; do record "prof_fresh32_${r}_${k}" "$v"; done < <(python3 "$PROFDELTA" "$PROF/$r.fresh0.json" "$PROF/$r.fresh1.json")
done

say "  64 MiB 吞吐（端口直达，1 流）"
for r in server direct; do snap "$r" thr0; done
out=$("$BIN/loadgen" throughput -url "http://127.0.0.1:$PORT/big?bytes=67108864" -streams 1)
record prof_thr64_mb_s "$(echo "$out" | jf mb_per_s)"
sleep 0.3
for r in server direct; do snap "$r" thr1; done
for r in server direct; do
  while IFS='=' read -r k v; do record "prof_thr64_${r}_${k}" "$v"; done < <(python3 "$PROFDELTA" "$PROF/$r.thr0.json" "$PROF/$r.thr1.json")
done

say "  mode=http 复用：200 个请求 / 1 条浏览器连接"
wait_idle "$CID2" 32 10 >/dev/null
for r in multi; do snap "$r" reuse0; done
out=$("$BIN/loadgen" latency -url "http://$GW/small" -addr "$GW" -host "$HOST_HTTP" -conc 1 -n 200)
record prof_reuse_p50_ms "$(echo "$out" | jf p50_ms)"
record prof_reuse_p99_ms "$(echo "$out" | jf p99_ms)"
sleep 0.3
for r in multi; do snap "$r" reuse1; done
while IFS='=' read -r k v; do record "prof_reuse_multi_${k}" "$v"; done < <(python3 "$PROFDELTA" "$PROF/multi.reuse0.json" "$PROF/multi.reuse1.json")

say "  mode=http 复用：50 个新浏览器连接（fresh）"
for r in multi; do snap "$r" reuse2; done
out=$("$BIN/loadgen" latency -url "http://$GW/small" -addr "$GW" -host "$HOST_HTTP" -fresh -conc 1 -n 50)
record prof_reuse_fresh50_errors "$(echo "$out" | jf errors)"
record prof_reuse_fresh50_p50_ms "$(echo "$out" | jf p50_ms)"
sleep 0.3
for r in multi; do snap "$r" reuse3; done
while IFS='=' read -r k v; do record "prof_reuse_fresh50_multi_${k}" "$v"; done < <(python3 "$PROFDELTA" "$PROF/multi.reuse2.json" "$PROF/multi.reuse3.json")

# ---------------------------------------------------------------- 7. derived + summary
say "7. 派生指标与汇总"
python3 - "$RES" "$BASE" <<'PY'
import json, sys

res_path, out_path = sys.argv[1], sys.argv[2]
kv = {}
with open(res_path) as f:
    for line in f:
        if "=" in line:
            k, v = line.rstrip("\n").split("=", 1)
            kv[k] = v

def num(k, default=0.0):
    try:
        return float(kv.get(k, default))
    except ValueError:
        return default

def derive(k, v):
    kv[k] = str(v)
    print(f"  {k:<42} {v}")

N = 32
for who in ("server", "direct"):
    for key in ("recv", "send", "epoll_wait", "epoll_ctl", "accept4", "connect", "close", "alloc_n", "alloc_bytes"):
        derive(f"derived_fresh32_{who}_{key}_per_conn", round(num(f"prof_fresh32_{who}_{key}") / N, 2))
for who in ("server", "direct"):
    for key in ("recv", "send", "splice", "epoll_wait", "alloc_n"):
        derive(f"derived_thr64_{who}_{key}_per_mib", round(num(f"prof_thr64_{who}_{key}") / 64.0, 2))
derive("derived_idle6s_server_writes", int(num("prof_idle6s_server_write")))
derive("derived_idle6s_direct_writes", int(num("prof_idle6s_direct_write")))
derive("derived_apply_server_writes", int(num("prof_apply_server_write")))

with open(out_path, "w") as f:
    json.dump(kv, f, indent=2, sort_keys=True)
print(f"\n  results: {out_path}  ({len(kv)} keys)")
PY
