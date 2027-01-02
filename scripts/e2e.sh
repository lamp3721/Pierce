#!/usr/bin/env bash
# Pierce 端到端验收脚本
#   起全栈：pierced(Go 控制面) + pierce-server(Rust 服务端数据面) + pierce-client(Rust 客户端)
#   四档模式：https(默认) / http(L7) / tcp(SNI 透传) / port(端口直达)
# 用法：bash scripts/e2e.sh
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORK="$ROOT/tmp-e2e"
BIN="$WORK/bin"
API="http://127.0.0.1:18080"
TUNNEL="127.0.0.1:15000"
PUBLIC_HTTPS="127.0.0.1:18444"
PUBLIC_HTTP="127.0.0.1:18091"
PORT_TUNNEL=18081
PASS=0; FAIL=0

say() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
check() { # check <描述> <期望子串> <实际>
  if grep -qF -- "$2" <<<"$3"; then ok "$1"; else bad "$1（期望含: $2）实际: $(head -c 200 <<<"$3")"; fi
}

cleanup() {
  pkill -f "$BIN/pierce-server-init" 2>/dev/null
  pkill -f "$BIN/pierced" 2>/dev/null
  pkill -f "pierce-server --control unix:$WORK/data/control.sock" 2>/dev/null
  pkill -f "$ROOT/rust/target/release/pierce-client-init" 2>/dev/null
  pkill -f "pierce-client --config $WORK/client.toml" 2>/dev/null
  pkill -f "pierce-client --config $WORK/plain-token/client.toml" 2>/dev/null
  pkill -f "pierce-server --control unix:$WORK/plain-token/data/control.sock" 2>/dev/null
  pkill -f "$WORK/update/serve.py" 2>/dev/null
  pkill -f "http.server 1900" 2>/dev/null
  pgrep -x openssl | xargs -r kill 2>/dev/null
}
trap cleanup EXIT

rm -rf "$WORK"; mkdir -p "$BIN" "$WORK/data" "$WORK/www1" "$WORK/www2" "$WORK/certs"
echo '<h1>WEB1-OK</h1>' > "$WORK/www1/index.html"
mkdir -p "$WORK/www1/api"
echo '<h1>WEB1-API-OK</h1>' > "$WORK/www1/api/index.html"
echo '<h1>WEB2-OK</h1>' > "$WORK/www2/index.html"

say "0. 构建"
( cd "$ROOT/go" && go build -o "$BIN/pierced" ./cmd/pierced && go build -o "$BIN/pierce-server-init" ./cmd/pierce-server-init ) || { echo "go build failed"; exit 1; }
# 总是增量构建：只检查「二进制存在」会拿旧产物跑出新结论（v3 重构时踩过）。
( cd "$ROOT/rust" && cargo build --release ) || exit 1
[ -f "$ROOT/web/dist/index.html" ] || ( cd "$ROOT/web" && npm run build ) || exit 1
cp "$ROOT/rust/target/release/pierce-server" "$BIN/pierce-server"
# 客户端跑在包内副本上：自更新会替换这个文件，不能动 target/release 里的构建产物。
cp "$ROOT/rust/target/release/pierce-client" "$BIN/pierce-client"
chmod +x "$BIN/pierce-server" "$BIN/pierce-client"
echo "  pierced / pierce-server-init / pierce-server / pierce-client / web dist 就绪"

say "1. 生成自签证书（app.example.com + *.example.com；ssh.example.com 给透传用）"
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=app.example.com" \
  -addext "subjectAltName=DNS:app.example.com,DNS:*.example.com" \
  -keyout "$WORK/certs/app.key" -out "$WORK/certs/app.crt" 2>/dev/null
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=ssh.example.com" \
  -addext "subjectAltName=DNS:ssh.example.com" \
  -keyout "$WORK/certs/ssh.key" -out "$WORK/certs/ssh.crt" 2>/dev/null
echo "  ok"

say "2. 起内网服务：19001(HTTP) 19002(HTTP) 19003(TLS，SNI 透传目标)"
( cd "$WORK/www1" && python3 -m http.server 19001 --bind 127.0.0.1 >/dev/null 2>&1 & )
( cd "$WORK/www2" && python3 -m http.server 19002 --bind 127.0.0.1 >/dev/null 2>&1 & )
openssl s_server -accept 127.0.0.1:19003 -cert "$WORK/certs/ssh.crt" -key "$WORK/certs/ssh.key" -www -quiet >/dev/null 2>&1 &
cat > "$WORK/udp_echo.py" <<'PY'
import socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind(("127.0.0.1", 19004))
while True:
    data, addr = s.recvfrom(65535)
    s.sendto(data, addr)
PY
python3 "$WORK/udp_echo.py" >/dev/null 2>&1 &
sleep 1
curl -sf http://127.0.0.1:19001/ | grep -q WEB1-OK && echo "  19001 ok" || echo "  19001 FAIL"
curl -sf http://127.0.0.1:19002/ | grep -q WEB2-OK && echo "  19002 ok" || echo "  19002 FAIL"

say "2b. 准备本地假版本清单（自动更新演练）"
mkdir -p "$WORK/update/download/v99.0.0" "$WORK/update/certs" "$WORK/update/pkg/pierce-server-v99.0.0-linux-x86_64"
cp "$BIN/pierce-server" "$WORK/update/pkg/pierce-server-v99.0.0-linux-x86_64/pierce-server"
# 假包内的控制面是真实构建的 pierced（注入 v99.0.0，健康标记后 /api/version 才会显示新版本）
( cd "$ROOT/go" && go build -trimpath -ldflags "-X pierce/pierced/internal/version.Version=v99.0.0" \
  -o "$WORK/update/pkg/pierce-server-v99.0.0-linux-x86_64/pierced" ./cmd/pierced ) || { echo "go build fake pierced failed"; exit 1; }
UPKG="$WORK/update/download/v99.0.0/pierce-server-v99.0.0-linux-x86_64.tar.gz"
tar -czf "$UPKG" -C "$WORK/update/pkg" "pierce-server-v99.0.0-linux-x86_64"
USHA=$(sha256sum "$UPKG" | awk '{print $1}')
USIZE=$(stat -c %s "$UPKG")
# 双版本号：服务端 v99.0.0（自更新用），客户端 v77.0.0（下发用），刻意不同以证明分流。
cp "$UPKG" "$WORK/update/download/v99.0.0/pierce-client-v77.0.0-linux-x86_64.tar.gz"
CSHA=$(sha256sum "$WORK/update/download/v99.0.0/pierce-client-v77.0.0-linux-x86_64.tar.gz" | awk '{print $1}')
CSIZE=$(stat -c %s "$WORK/update/download/v99.0.0/pierce-client-v77.0.0-linux-x86_64.tar.gz")
# 先写成 manifest.v2.json，等 4a 记录旧 PID/版本后再发布为 manifest.json，避免启动即更新造成竞态。
cat > "$WORK/update/manifest.v2.json" <<EOF
{
  "schema": 2,
  "server_version": "v99.0.0",
  "client_version": "v77.0.0",
  "published_at": "2027-01-01T00:00:00Z",
  "min_supported": "v0.1.0",
  "notes": "local e2e update drill",
  "url_base": "https://127.0.0.1:18092/download/v99.0.0",
  "targets": [{
    "id": "linux-x86_64",
    "server": {"name": "pierce-server-v99.0.0-linux-x86_64.tar.gz", "sha256": "$USHA", "size": $USIZE},
    "client": {"name": "pierce-client-v77.0.0-linux-x86_64.tar.gz", "sha256": "$CSHA", "size": $CSIZE},
    "docker": {"server_image": "ghcr.io/lamp3721/pierce-server", "client_image": "ghcr.io/lamp3721/pierce-client", "tag": "v99.0.0"}
  }]
}
EOF
# 正规两段式证书：CA 只做信任锚，叶子证书只做服务器实体。
# 单条自签证书会带 CA:TRUE，rustls 会以 CaUsedAsEndEntity 拒绝（客户端 TLS 握手失败），
# 所以必须把“信任锚”和“服务器证书”分开：
#   update/certs/ca.crt     → 信任锚（PIERCE_UPDATE_CA_FILE / curl --cacert）
#   update/certs/server.crt → 叶子（serve.py 使用）
openssl req -x509 -newkey rsa:2048 -nodes -days 2 \
  -subj "/CN=pierce-e2e-update-ca" \
  -addext "basicConstraints=critical,CA:TRUE" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" \
  -keyout "$WORK/update/certs/ca.key" -out "$WORK/update/certs/ca.crt" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj "/CN=127.0.0.1" \
  -keyout "$WORK/update/certs/server.key" -out "$WORK/update/certs/server.csr" 2>/dev/null
cat > "$WORK/update/certs/server.ext" <<'EXT'
subjectAltName = IP:127.0.0.1
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature,keyEncipherment
extendedKeyUsage = serverAuth
EXT
openssl x509 -req -in "$WORK/update/certs/server.csr" -days 2 \
  -CA "$WORK/update/certs/ca.crt" -CAkey "$WORK/update/certs/ca.key" -CAcreateserial \
  -extfile "$WORK/update/certs/server.ext" \
  -out "$WORK/update/certs/server.crt" 2>/dev/null
cat > "$WORK/update/serve.py" <<'PY'
import http.server, os, ssl, sys
root, port, cert, key = sys.argv[1], int(sys.argv[2]), sys.argv[3], sys.argv[4]
os.chdir(root)
httpd = http.server.ThreadingHTTPServer(("127.0.0.1", port), http.server.SimpleHTTPRequestHandler)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(cert, key)
httpd.socket = ctx.wrap_socket(httpd.socket, server_side=True)
httpd.serve_forever()
PY
python3 "$WORK/update/serve.py" "$WORK/update" 18092 "$WORK/update/certs/server.crt" "$WORK/update/certs/server.key" > "$WORK/update/server.log" 2>&1 &
for i in $(seq 1 20); do
  curl -sf --cacert "$WORK/update/certs/ca.crt" --max-time 1 "https://127.0.0.1:18092/manifest.json" >/dev/null 2>&1 && break
  sleep 0.1
done
curl -s --cacert "$WORK/update/certs/ca.crt" --max-time 2 "https://127.0.0.1:18092/manifest.v2.json" | grep -q "v99.0.0" && echo "  update manifest ok" || echo "  update manifest FAIL"

say "3. 写配置并通过 pierce-server-init 启动 pierced"
cat > "$WORK/pierced.toml" <<EOF
listen          = "127.0.0.1:18080"
data_dir        = "$WORK/data"
rust_bin        = "$BIN/pierce-server"
tunnel_listen   = ["127.0.0.1:15000"]
admin_user      = "admin"
admin_password  = "admin123"
pool_target     = 32
pool_low        = 8
pool_max        = 128
http_idle_per_tunnel = 32
port_range      = "18081-18100"
web_dir         = "$ROOT/web/dist"
update_url          = "https://127.0.0.1:18092/manifest.json"
update_interval_sec = 60
update_timeout_sec  = 60
update_keep_backups = 1
update_check_insecure = true

# 公网入口：同一端口 http/https 都接（按首字节判定）
public_listen = ["127.0.0.1:18091", "127.0.0.1:18444"]

# 继续接受 v1 明文 token HELLO（兼容旧客户端；默认 true）
allow_plain_token = true
EOF
"$BIN/pierce-server-init" --config "$WORK/pierced.toml" > "$WORK/pierced.log" 2>&1 &
LAUNCHER_PID=$!
for i in $(seq 1 50); do curl -sf "$API/api/health" >/dev/null 2>&1 && break; sleep 0.2; done
curl -sf "$API/api/health" && echo "  health ok"
OLD_PID=""
for i in $(seq 1 40); do
  OLD_PID=$(pgrep -P "$LAUNCHER_PID" | head -n1 || true)
  [ -n "$OLD_PID" ] && break
  sleep 0.05
done
OLD_PIERCE_SHA=$(sha256sum "$BIN/pierced" | awk '{print $1}')
echo "  launcher=$LAUNCHER_PID pierced=$OLD_PID"

say "4. 登录 → 建客户端 → 传证书 → 建四条隧道"
TOKEN=$(curl -s -X POST "$API/api/auth/login" -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"admin123"}' | python3 -c 'import sys,json;print(json.load(sys.stdin)["token"])')
[ -n "$TOKEN" ] && ok "登录拿到 JWT" || bad "登录失败"
AUTH="Authorization: Bearer $TOKEN"

say "4a. 服务端自动更新（本地假清单；含控制面替换与启动器重启）"
OLD_VER=$(curl -s "$API/api/version" -H "$AUTH" | python3 -c 'import sys,json;print(json.load(sys.stdin)["version"]["current_version"])')
OLD_PID=$(pgrep -P "$LAUNCHER_PID" | head -n1 || true)
cp "$WORK/update/manifest.v2.json" "$WORK/update/manifest.json"
R=$(curl -s -o "$WORK/check_update.out" -w '%{http_code}' -X POST "$API/api/version/check" -H "$AUTH")
if [ "$R" = "202" ]; then
  ok "触发自动更新检查（202，旧版本 $OLD_VER，旧 PID $OLD_PID）"
else
  bad "触发自动更新检查失败，实际 $R $(cat "$WORK/check_update.out")"
fi
VER_OK=0; STATE=""; VER=""
for i in $(seq 1 120); do
  VER=$(curl -s "$API/api/version" -H "$AUTH" 2>/dev/null || true)
  STATE=$(python3 -c 'import sys,json;print(json.load(sys.stdin)["version"]["state"])' <<<"$VER" 2>/dev/null || true)
  if [ "$STATE" = "updated" ] || [ "$STATE" = "rolled_back" ] || [ "$STATE" = "failed" ]; then VER_OK=1; break; fi
  sleep 0.5
done
if [ "$VER_OK" = "1" ] && python3 - "$VER" <<'PY'
import json,sys
st=json.loads(sys.argv[1])["version"]
state=st["state"]; cur=st["current_version"]
# 服务端自更新只看 server_version（v99.0.0），不是 client_version（v77.0.0）
sys.exit(0 if state == "updated" and cur == "v99.0.0" and st.get("latest_version") == "v99.0.0" else 1)
PY
then
  ok "自动更新完成：state=$STATE current_version=$(python3 -c 'import sys,json;print(json.load(sys.stdin)["version"]["current_version"])' <<<"$VER")"
else
  bad "自动更新未成功（state=$STATE）: $VER"
fi
# updater 在 selfReplace 前就写了 state=updated，轮询到 updated 时旧进程可能
# 还没退出、launcher 还没拉起新进程；PID 变化要单独轮询（最多 12s）。
NEW_PID=""
for i in $(seq 1 60); do
  NEW_PID=$(pgrep -P "$LAUNCHER_PID" | head -n1 || true)
  [ -n "$NEW_PID" ] && [ "$NEW_PID" != "$OLD_PID" ] && break
  sleep 0.2
done
if [ -n "$NEW_PID" ] && [ "$NEW_PID" != "$OLD_PID" ]; then
  ok "新版落地后 pierced PID 变化（$OLD_PID → $NEW_PID）"
else
  bad "新版落地后 pierced PID 未变化（$OLD_PID → ${NEW_PID:-none}）"
fi
if curl -sf "$API/api/health" >/dev/null; then ok "更新后 /api/health 可用"; else bad "更新后 /api/health 不可用"; fi
if [ "$(curl -s -o /dev/null -w '%{http_code}' "$API/")" = "200" ]; then
  ok "更新后 listen 端口 18080 仍可访问（控制台 200）"
else
  bad "更新后 listen 端口 18080 不可访问"
fi
NEW_PIERCE_SHA=$(sha256sum "$BIN/pierced" | awk '{print $1}')
if [ "$NEW_PIERCE_SHA" != "$OLD_PIERCE_SHA" ]; then
  ok "pierced 文件已被替换（sha256 变化）"
else
  bad "pierced 文件未被替换（sha256 未变）"
fi
BAK="$BIN/pierced.bak-$OLD_VER"
if [ -f "$BAK" ] && [ "$(sha256sum "$BAK" | awk '{print $1}')" = "$OLD_PIERCE_SHA" ]; then
  ok "旧控制面备份存在且内容一致：$(basename "$BAK")"
else
  bad "缺少旧控制面备份 $BAK 或内容不一致"
fi
MARKER_GONE=0
for i in $(seq 1 40); do
  [ ! -e "$WORK/data/update_pending.json" ] && { MARKER_GONE=1; break; }
  sleep 0.1
done
if [ "$MARKER_GONE" = "1" ]; then ok "更新 marker 已清理（update_pending.json 不存在）"; else bad "更新 marker 未清理"; fi
if kill -0 "$LAUNCHER_PID" 2>/dev/null; then ok "pierce-server-init 启动器仍在运行（PID $LAUNCHER_PID）"; else bad "pierce-server-init 启动器已退出"; fi
# 双版本号分流：latest_client_version 应是 client_version（v77.0.0），不是发布 tag（v99.0.0）
if python3 - "$VER" <<'PY'
import json,sys
st=json.loads(sys.argv[1])["version"]
sys.exit(0 if st.get("latest_client_version") == "v77.0.0" else 1)
PY
then
  ok "latest_client_version=v77.0.0（与服务端 v99.0.0 分流）"
else
  bad "latest_client_version 不是 v77.0.0: $VER"
fi
PS_OK=0
for i in $(seq 1 50); do
  if pgrep -f "$BIN/pierce-server --control unix:$WORK/data/control.sock" >/dev/null; then PS_OK=1; break; fi
  sleep 0.1
done
if [ "$PS_OK" = "1" ]; then
  ok "更新/重启后 pierce-server 进程仍在运行"
else
  bad "更新/重启后 pierce-server 进程不存在"
fi
# 手动触发立即检查（此时清单版本与当前一致，应 202 accepted=true，随后回到 idle 且 last_checked_at 增大）
BEFORE_VER=$(curl -s "$API/api/version" -H "$AUTH")
BEFORE_TS=$(python3 -c 'import sys,json;print(json.loads(sys.argv[1])["version"]["last_checked_at"])' "$BEFORE_VER")
# 等到下一秒再触发，确保秒级 last_checked_at 必然严格增大（不是固定 sleep，按时间轮询）
while [ "$(date +%s)" -le "$BEFORE_TS" ]; do sleep 0.05; done
R=$(curl -s -o "$WORK/check.out" -w '%{http_code}' -X POST "$API/api/version/check" -H "$AUTH")
if [ "$R" = "202" ] && python3 -c '
import json,sys
d=json.load(open(sys.argv[1]))
sys.exit(0 if d.get("accepted") is True and isinstance(d.get("version"),dict) else 1)
' "$WORK/check.out"; then
  ok "POST /api/version/check 返回 202 accepted=true"
else
  bad "POST /api/version/check 应返回 202 accepted=true，实际 $R $(cat "$WORK/check.out")"
fi
CHECK_OK=0
for i in $(seq 1 40); do
  sleep 0.25
  CUR_VER=$(curl -s "$API/api/version" -H "$AUTH")
  if python3 -c '
import json,sys
st=json.loads(sys.argv[2])["version"]
sys.exit(0 if st["state"] in ("idle","updated") and st["last_checked_at"] > int(sys.argv[1]) else 1)
' "$BEFORE_TS" "$CUR_VER"; then CHECK_OK=1; break; fi
done
if [ "$CHECK_OK" = "1" ]; then
  ok "手动检查完成：state=idle 且 last_checked_at 增大（$BEFORE_TS → $(python3 -c 'import sys,json;print(json.loads(sys.argv[1])["version"]["last_checked_at"])' "$CUR_VER")）"
else
  bad "手动检查后状态未回到 idle 或 last_checked_at 未增大: $CUR_VER"
fi

CLIENT_JSON=$(curl -s -X POST "$API/api/clients" -H "$AUTH" -H 'Content-Type: application/json' -d '{"name":"home"}')
CID=$(python3 -c 'import sys,json;print(json.loads(sys.argv[1])["client"]["id"])' "$CLIENT_JSON")
CTOKEN=$(python3 -c 'import sys,json;print(json.loads(sys.argv[1])["token"])' "$CLIENT_JSON")
echo "  client_id=$CID token=${CTOKEN:0:8}…"

# 服务端下发客户端更新（假清单 v99.0.0；此时客户端离线，指令也应保存）
UPD=$(curl -s -o "$WORK/upd_single.out" -w '%{http_code}' -X POST "$API/api/clients/$CID/update" -H "$AUTH")
if [ "$UPD" = "202" ] && python3 - "$WORK/upd_single.out" <<'PY'
import json,sys
d=json.load(open(sys.argv[1]))
sys.exit(0 if d.get("version")=="v77.0.0" and d.get("requested")==1 and d.get("skipped")==[] else 1)
PY
then
  ok "POST /api/clients/{id}/update 返回 202（version=v77.0.0 = client_version，requested=1）"
else
  bad "POST /api/clients/{id}/update 应返回 202，实际 $UPD $(cat "$WORK/upd_single.out")"
fi
CLIENTS_JSON=$(curl -s "$API/api/clients" -H "$AUTH")
if python3 - "$CLIENTS_JSON" "$CID" <<'PY'
import json,sys
clients=json.loads(sys.argv[1])["clients"]; cid=sys.argv[2]
for c in clients:
    if c["id"]==cid:
        u=c.get("update")
        sys.exit(0 if isinstance(u,dict) and u.get("state") in ("requested","updating") and u.get("target_version")=="v77.0.0" else 1)
sys.exit(1)
PY
then
  ok "/api/clients 显示该客户端 update.state=requested 且 target_version=v77.0.0"
else
  bad "/api/clients 未反映 update=requested: $CLIENTS_JSON"
fi
DEL=$(curl -s -o "$WORK/upd_del.out" -w '%{http_code}' -X DELETE "$API/api/clients/$CID/update" -H "$AUTH")
if [ "$DEL" = "204" ] || [ "$DEL" = "409" ]; then
  ok "DELETE /api/clients/{id}/update 返回 $DEL"
else
  bad "DELETE /api/clients/{id}/update 应返回 204/409，实际 $DEL $(cat "$WORK/upd_del.out")"
fi

python3 -c 'import json,sys;print(json.dumps({"domain":"app.example.com","cert_pem":open(sys.argv[1]).read(),"key_pem":open(sys.argv[2]).read()}))' \
  "$WORK/certs/app.crt" "$WORK/certs/app.key" > "$WORK/cert.json"
curl -s -o "$WORK/cert.out" -w '%{http_code}' -X POST "$API/api/certs" -H "$AUTH" -H 'Content-Type: application/json' --data-binary @"$WORK/cert.json" | grep -q 201 \
  && ok "上传证书 app.example.com" || bad "上传证书失败: $(cat "$WORK/cert.out")"
# 同一张证书（SAN *.example.com）也给 api.example.com 用，后面验证「只有 http 块的站点 TLS 用托管证书终止后按 Host 回落」。
python3 -c 'import json,sys;print(json.dumps({"domain":"api.example.com","cert_pem":open(sys.argv[1]).read(),"key_pem":open(sys.argv[2]).read()}))' \
  "$WORK/certs/app.crt" "$WORK/certs/app.key" > "$WORK/cert-api.json"
curl -s -o "$WORK/cert-api.out" -w '%{http_code}' -X POST "$API/api/certs" -H "$AUTH" -H 'Content-Type: application/json' --data-binary @"$WORK/cert-api.json" | grep -q 201 \
  && ok "上传证书 api.example.com" || bad "上传 api 证书失败: $(cat "$WORK/cert-api.out")"

mk() { curl -s -X POST "$API/api/tunnels" -H "$AUTH" -H 'Content-Type: application/json' -d "$1"; }
# v3 站点（spec-v3 §2）：一条记录同时管 80 与 443。app.example.com 已上传证书 → 443 由边缘终止后转明文到 19002。
mk "{\"kind\":\"site\",\"name\":\"web1\",\"client_id\":\"$CID\",\"domains\":[\"app.example.com\"],\"http\":{\"upstream\":\"127.0.0.1:19001\",\"ports\":[18091]},\"https\":{\"upstream\":\"127.0.0.1:19002\",\"backend\":\"plain\",\"ports\":[18444]},\"enabled\":true}" >/dev/null
# paths 分流：/ → 19002(WEB2)，/api → 19001(WEB1-API)
mk "{\"kind\":\"site\",\"name\":\"api\",\"client_id\":\"$CID\",\"domains\":[\"api.example.com\"],\"http\":{\"upstream\":\"127.0.0.1:19002\",\"paths\":[{\"prefix\":\"/\",\"upstream\":\"127.0.0.1:19002\"},{\"prefix\":\"/api\",\"upstream\":\"127.0.0.1:19001\"}]},\"enabled\":true}" >/dev/null
# 纯 TLS 直通站点：只有 https 块、backend=tls，证书留在内网；同域明文 404。
mk "{\"kind\":\"site\",\"name\":\"ssh\",\"client_id\":\"$CID\",\"domains\":[\"ssh.example.com\"],\"https\":{\"upstream\":\"127.0.0.1:19003\",\"backend\":\"tls\"},\"enabled\":true}" >/dev/null
# 同域 80 明文 + 443 直通：v3 就是一条站点（v2 需要 https+tcp 两条）。
mk "{\"kind\":\"site\",\"name\":\"dual\",\"client_id\":\"$CID\",\"domains\":[\"dual.example.com\"],\"http\":{\"upstream\":\"127.0.0.1:19001\"},\"https\":{\"upstream\":\"127.0.0.1:19003\",\"backend\":\"tls\"},\"enabled\":true}" >/dev/null
# 缺证书站点：https(backend=plain) 没有托管证书 → TLS 不可用、明文正常、error 说明原因（spec §7.6）。
mk "{\"kind\":\"site\",\"name\":\"nocert\",\"client_id\":\"$CID\",\"domains\":[\"nocert.example.com\"],\"http\":{\"upstream\":\"127.0.0.1:19001\"},\"https\":{\"upstream\":\"127.0.0.1:19002\",\"backend\":\"plain\"},\"enabled\":true}" >/dev/null
mk "{\"kind\":\"port\",\"name\":\"nas-http\",\"client_id\":\"$CID\",\"bind_port\":$PORT_TUNNEL,\"upstream\":\"127.0.0.1:19001\",\"enabled\":true}" >/dev/null
# 同一域名只能属于一个 site：再建一次 app.example.com → 409，并点名占用者 web1
R=$(curl -s -o "$WORK/route-conflict.out" -w '%{http_code}' -X POST "$API/api/tunnels" -H "$AUTH" -H 'Content-Type: application/json' \
  -d "{\"kind\":\"site\",\"name\":\"web-dup\",\"client_id\":\"$CID\",\"domains\":[\"APP.example.com:443\"],\"http\":{\"upstream\":\"127.0.0.1:19002\"},\"enabled\":true}")
if [ "$R" = "409" ] && grep -q '"conflict"' "$WORK/route-conflict.out" && grep -q 'app.example.com' "$WORK/route-conflict.out" && grep -q 'web1' "$WORK/route-conflict.out"; then
  ok "同一域名只能属于一个 site（409 conflict，点名 web1）"
else
  bad "同域第二个 site 应返回 409 conflict，实际 $R $(cat "$WORK/route-conflict.out")"
fi
# v2 形状必须被拒（400 且指向 spec-v3）
R=$(curl -s -o "$WORK/v2-shape.out" -w '%{http_code}' -X POST "$API/api/tunnels" -H "$AUTH" -H 'Content-Type: application/json' \
  -d "{\"name\":\"legacy\",\"client_id\":\"$CID\",\"mode\":\"https\",\"domains\":[\"legacy.example.com\"],\"local\":\"127.0.0.1:19001\",\"enabled\":true}")
if [ "$R" = "400" ] && grep -q 'docs/spec-v3.md' "$WORK/v2-shape.out"; then
  ok "v2 隧道形状被拒（400，指向 docs/spec-v3.md）"
else
  bad "v2 形状应返回 400 并指向 docs/spec-v3.md，实际 $R $(cat "$WORK/v2-shape.out")"
fi
curl -s "$API/api/tunnels" -H "$AUTH" | python3 -c 'import sys,json;[print("  site:",t["name"],t["kind"],"http=",(t.get("http") or {}).get("upstream","-"),"https=",(t.get("https") or {}).get("backend","-"),(t.get("https") or {}).get("upstream","-"),"port=",t.get("bind_port","-")) for t in json.load(sys.stdin)["tunnels"]]'

say "5. 启动 pierce-client"
cat > "$WORK/client.toml" <<EOF
server    = "$TUNNEL"
client_id = "$CID"
token     = "$CTOKEN"
pool      = 32
pool_max  = 128
EOF
PIERCE_UPDATE_CA_FILE="$WORK/update/certs/ca.crt" \
  "$ROOT/rust/target/release/pierce-client-init" \
  --config "$WORK/client.toml" --webui-listen 127.0.0.1:8081 --binary "$BIN/pierce-client" \
  > "$WORK/client.log" 2>&1 &
CLIENT_PID=$!
sleep 2
curl -s "$API/api/clients" -H "$AUTH" | python3 -c 'import sys,json;c=json.load(sys.stdin)["clients"][0];print("  client online=%s work_conns=%s idle=%s"%(c["online"],c["work_conns"],c["idle_conns"]))'

# 服务端下发客户端更新（批量，客户端在线）
ONLINE_N=$(curl -s "$API/api/clients" -H "$AUTH" | python3 -c 'import sys,json;print(sum(1 for c in json.load(sys.stdin)["clients"] if c.get("online")))')
BULK=$(curl -s -o "$WORK/upd_bulk.out" -w '%{http_code}' -X POST "$API/api/clients/update" -H "$AUTH")
if [ "$BULK" = "202" ] && python3 - "$WORK/upd_bulk.out" "$ONLINE_N" <<'PY'
import json,sys
d=json.load(open(sys.argv[1])); want=int(sys.argv[2])
sys.exit(0 if want>=1 and d.get("version")=="v77.0.0" and d.get("requested")==want and d.get("skipped")==[] else 1)
PY
then
  ok "POST /api/clients/update（全部在线）requested=$ONLINE_N 且 skipped=[]"
else
  bad "POST /api/clients/update 批量下发失败: $BULK $(cat "$WORK/upd_bulk.out")"
fi
CLIENTS_JSON=$(curl -s "$API/api/clients" -H "$AUTH")
if python3 - "$CLIENTS_JSON" "$CID" <<'PY'
import json,sys
clients=json.loads(sys.argv[1])["clients"]; cid=sys.argv[2]
for c in clients:
    if c["id"]==cid:
        u=c.get("update")
        sys.exit(0 if isinstance(u,dict) and u.get("state") in ("requested","updating") and u.get("target_version")=="v77.0.0" else 1)
sys.exit(1)
PY
then
  ok "批量下发后 /api/clients 显示在线客户端 update.state=requested（v77.0.0）"
else
  bad "批量下发后 /api/clients 未反映 update=requested: $CLIENTS_JSON"
fi
DEL=$(curl -s -o "$WORK/upd_del2.out" -w '%{http_code}' -X DELETE "$API/api/clients/$CID/update" -H "$AUTH")
if [ "$DEL" = "204" ] || [ "$DEL" = "409" ]; then
  ok "批量下发后 DELETE 指令返回 $DEL"
else
  bad "批量下发后 DELETE 指令应返回 204/409，实际 $DEL $(cat "$WORK/upd_del2.out")"
fi

say "5b. 清单 schema 1 兼容（旧清单仍可解析与比较）"
cat > "$WORK/update/manifest.json" <<EOF
{
  "schema": 1,
  "version": "v98.0.0",
  "published_at": "2027-01-01T00:00:00Z",
  "min_supported": "v0.1.0",
  "notes": "legacy schema 1 compat",
  "url_base": "https://127.0.0.1:18092/download/v99.0.0",
  "targets": [{
    "id": "linux-x86_64",
    "server": {"name": "pierce-server-v99.0.0-linux-x86_64.tar.gz", "sha256": "$USHA", "size": $USIZE}
  }]
}
EOF
BEFORE_TS=$(python3 -c 'import sys,json;print(json.loads(sys.argv[1])["version"]["last_checked_at"])' "$(curl -s "$API/api/version" -H "$AUTH")")
while [ "$(date +%s)" -le "$BEFORE_TS" ]; do sleep 0.05; done
R=$(curl -s -o "$WORK/check_s1.out" -w '%{http_code}' -X POST "$API/api/version/check" -H "$AUTH")
SCHEMA1_OK=0
for i in $(seq 1 40); do
  sleep 0.25
  S1=$(curl -s "$API/api/version" -H "$AUTH")
  if python3 - "$BEFORE_TS" "$S1" <<'PY'
import json,sys
st=json.loads(sys.argv[2])["version"]
# schema 1 解析后两个版本都取 v98.0.0，低于当前 v99.0.0 → idle + 告警，不能报错
ok = (st["state"] == "idle" and st["last_checked_at"] > int(sys.argv[1])
      and st["last_error"] == "" and "behind" in st["note"]
      and st["current_version"] == "v99.0.0")
sys.exit(0 if ok else 1)
PY
  then SCHEMA1_OK=1; break; fi
done
if [ "$SCHEMA1_OK" = "1" ]; then
  ok "schema 1 旧清单仍可解析（v98.0.0 < v99.0.0 → idle，不误更新、不报错）"
else
  bad "schema 1 旧清单兼容失败（HTTP $R）: ${S1:-}"
fi

say "5c. 清单 schema 1 双字段（信封兼容，专用字段优先）"
cat > "$WORK/update/manifest.json" <<EOF
{
  "schema": 1,
  "version": "v99.0.0",
  "server_version": "v99.0.0",
  "client_version": "v77.0.0",
  "published_at": "2027-01-01T00:00:00Z",
  "min_supported": "v0.1.0",
  "notes": "schema 1 dual-field envelope",
  "url_base": "https://127.0.0.1:18092/download/v99.0.0",
  "targets": [{
    "id": "linux-x86_64",
    "server": {"name": "pierce-server-v99.0.0-linux-x86_64.tar.gz", "sha256": "$USHA", "size": $USIZE},
    "client": {"name": "pierce-client-v77.0.0-linux-x86_64.tar.gz", "sha256": "$CSHA", "size": $CSIZE}
  }]
}
EOF
BEFORE_TS=$(python3 -c 'import sys,json;print(json.loads(sys.argv[1])["version"]["last_checked_at"])' "$(curl -s "$API/api/version" -H "$AUTH")")
while [ "$(date +%s)" -le "$BEFORE_TS" ]; do sleep 0.05; done
R=$(curl -s -o "$WORK/check_s1dual.out" -w '%{http_code}' -X POST "$API/api/version/check" -H "$AUTH")
SCHEMA1_DUAL_OK=0
for i in $(seq 1 40); do
  sleep 0.25
  S1D=$(curl -s "$API/api/version" -H "$AUTH")
  if python3 - "$BEFORE_TS" "$S1D" <<'PY'
import json,sys
st=json.loads(sys.argv[2])["version"]
# schema 1 信封：server_version 与 version 相同（v99.0.0，已装）→ idle 不重启；
# latest_client_version 必须取专用字段 client_version=v77.0.0，而不是 version/server_version 的 v99.0.0。
ok = (st["state"] == "idle" and st["last_checked_at"] > int(sys.argv[1])
      and st["last_error"] == "" and st["current_version"] == "v99.0.0"
      and st["latest_client_version"] == "v77.0.0")
sys.exit(0 if ok else 1)
PY
  then SCHEMA1_DUAL_OK=1; break; fi
done
if [ "$SCHEMA1_DUAL_OK" = "1" ]; then
  ok "schema 1 双字段：latest_client_version=v77.0.0（专用字段优先，不落 v99.0.0）"
else
  bad "schema 1 双字段解析失败（HTTP $R）: ${S1D:-}"
fi

say "6. 公网入口（站点模型）：一条 site 管两个端口 + paths 分流 + TLS 直通"
# ① 一条 site 同时管 80/443：明文 → http 上游 19001；TLS(plain) 边缘终止 → 19002
R=$(curl -s --max-time 5 -H 'Host: app.example.com' "http://127.0.0.1:18091/")
check "站点明文侧（18091）：app.example.com → 19001 → WEB1" "WEB1-OK" "$R"

R=$(curl -sk --max-time 5 --resolve "app.example.com:18444:127.0.0.1" "https://app.example.com:18444/")
check "同一站点 TLS 侧（18444，backend=plain）：边缘终止 → 19002 → WEB2" "WEB2-OK" "$R"

ONEROW=0
for i in $(seq 1 20); do
  if curl -s "$API/api/tunnels" -H "$AUTH" | python3 -c '
import sys,json
rows=[t for t in json.load(sys.stdin)["tunnels"] if "app.example.com" in (t.get("domains") or [])]
sys.exit(0 if len(rows)==1 and rows[0].get("kind")=="site" and rows[0].get("http") and rows[0].get("https")
         and (rows[0]["http"].get("ports") or [])==[18091]
         and (rows[0]["https"].get("ports") or [])==[18444] else 1)
'; then ONEROW=1; break; fi
  sleep 0.2
done
if [ "$ONEROW" = "1" ]; then
  ok "一条 site 同时管 80/443：列表 app.example.com 只有一行，且带 http+https"
else
  bad "站点列表不是一行 http+https: $(curl -s "$API/api/tunnels" -H "$AUTH" | head -c 300)"
fi

# ② paths 分流：/ → 19002(WEB2)，/api → 19001(WEB1-API)
R=$(curl -s --max-time 5 -H 'Host: api.example.com' "http://127.0.0.1:18091/")
check "paths 分流：/ → 19002 → WEB2" "WEB2-OK" "$R"
R=$(curl -s --max-time 5 -H 'Host: api.example.com' "http://127.0.0.1:18091/api/")
check "paths 分流：/api → 19001 → WEB1-API-OK" "WEB1-API-OK" "$R"

# 回落语义（v3.3）：api 只有 http 块 → TLS 流量用该域名托管证书（没有则
# default_cert / 自签）终止后按 Host 落到 http 块；/ → 19002 → WEB2。
R=$(curl -sk --max-time 5 --resolve "api.example.com:18444:127.0.0.1" "https://api.example.com:18444/")
check "只有 http 块的站点：TLS 用托管证书终止后按 Host 回落 → WEB2" "WEB2-OK" "$R"

# ③ TLS 直通：ssh.example.com backend=tls → 内网 19003；同域明文 404
R=$(curl -sk --max-time 5 --resolve "ssh.example.com:18444:127.0.0.1" "https://ssh.example.com:18444/" | head -c 200)
check "TLS 直通（backend=tls）：SNI → 内网 s_server" "s_server" "$R"

R=$(curl -s --max-time 5 -o /dev/null -w '%{http_code}' -H 'Host: ssh.example.com' "http://127.0.0.1:18091/")
if [ "$R" = "404" ]; then
  ok "只有 https 块的站点：同域明文回 404（不回落 tcp）"
else
  bad "只有 https 块时明文应回 404，实际 $R"
fi

# ④ 同站点双入口：明文 19001 + TLS 直通 19003
R=$(curl -s --max-time 5 -H 'Host: dual.example.com' "http://127.0.0.1:18091/")
check "同站点双入口：明文 → 19001 → WEB1" "WEB1-OK" "$R"
R=$(curl -sk --max-time 5 --resolve "dual.example.com:18444:127.0.0.1" "https://dual.example.com:18444/" | head -c 200)
check "同站点双入口：TLS(backend=tls) → 19003 → s_server" "s_server" "$R"

# ⑤ 缺证书：明文正常，TLS 不可用，隧道 error 说明原因
R=$(curl -s --max-time 5 -H 'Host: nocert.example.com' "http://127.0.0.1:18091/")
check "缺证书站点：明文入口正常 → WEB1" "WEB1-OK" "$R"
if curl -sk --max-time 3 --resolve "nocert.example.com:18444:127.0.0.1" "https://nocert.example.com:18444/" >/dev/null 2>&1; then
  bad "缺证书站点：TLS 入口不应可用"
else
  ok "缺证书站点：TLS(backend=plain) 入口不可用"
fi
CERT_ERR=0
for i in $(seq 1 20); do
  if curl -s "$API/api/tunnels" -H "$AUTH" | python3 -c '
import sys,json
for t in json.load(sys.stdin)["tunnels"]:
    if t.get("name")=="nocert":
        e=((t.get("stats") or {}).get("error") or "")
        sys.exit(0 if e and ("证书" in e or "cert" in e.lower()) else 1)
sys.exit(1)
'; then CERT_ERR=1; break; fi
  sleep 0.3
done
if [ "$CERT_ERR" = "1" ]; then
  ok "缺证书站点：隧道 error 说明原因"
else
  bad "缺证书站点没有证书相关 error: $(curl -s "$API/api/tunnels" -H "$AUTH" | head -c 300)"
fi

# ⑥ port 映射 + 未知域名
R=$(curl -s --max-time 5 "http://127.0.0.1:$PORT_TUNNEL/")
check "port 映射：独占端口直达 → WEB1" "WEB1-OK" "$R"

R=$(curl -s --max-time 5 -o /dev/null -w '%{http_code}' -H 'Host: unknown.example.com' "http://127.0.0.1:18091/")
[ "$R" = "404" ] && ok "未知域名明文 HTTP 回 404" || bad "未知域名应回 404，实际 $R"

# 快照：1 条 tunnel + 2 条 public，listening 全 true
ENTRY_OK=0
for i in $(seq 1 20); do
  if curl -s "$API/api/overview" -H "$AUTH" | python3 -c '
import sys,json
entries=json.load(sys.stdin)["server"]["entry"]
tun=[e for e in entries if e.get("role")=="tunnel"]
pub=[e for e in entries if e.get("role","").startswith("public")]
sys.exit(0 if len(tun)==1 and len(pub)==2 and all(e.get("listening") for e in entries) else 1)
'; then ENTRY_OK=1; break; fi
  sleep 0.3
done
if [ "$ENTRY_OK" = "1" ]; then
  ok "server.entry：1 条 tunnel + 2 条 public，listening 全 true"
else
  bad "server.entry 形状/监听状态不对: $(curl -s "$API/api/overview" -H "$AUTH" | python3 -c 'import sys,json;print(json.load(sys.stdin)["server"]["entry"])' 2>/dev/null)"
fi

# 保留端口：两个列表的地址都不能被 port 模式占用
for P in 15000 18091 18444; do
  R=$(curl -s -o "$WORK/reserved.out" -w '%{http_code}' -X POST "$API/api/tunnels" -H "$AUTH" -H 'Content-Type: application/json' \
    -d "{\"kind\":\"port\",\"name\":\"p-entry\",\"client_id\":\"$CID\",\"bind_port\":$P,\"upstream\":\"127.0.0.1:19001\",\"enabled\":true}")
  if [ "$R" = "400" ] && grep -q "port_reserved" "$WORK/reserved.out"; then
    ok "port 模式不能占用入口端口 $P（port_reserved）"
  else
    bad "入口端口 $P 应返回 400 port_reserved，实际 $R $(cat "$WORK/reserved.out")"
  fi
done

say "6b. 两类入口互斥：tunnel 只收客户端，public 只收公网"
# ① pierce 客户端用 TLS + ALPN pierce/1 连 public 口 → 必须连不上（保持离线）
NEG_JSON=$(curl -s -X POST "$API/api/clients" -H "$AUTH" -H 'Content-Type: application/json' -d '{"name":"neg"}')
NEG_ID=$(python3 -c 'import sys,json;print(json.loads(sys.argv[1])["client"]["id"])' "$NEG_JSON")
NEG_TOKEN=$(python3 -c 'import sys,json;print(json.loads(sys.argv[1])["token"])' "$NEG_JSON")
cat > "$WORK/neg.toml" <<EOF
server    = "127.0.0.1:18444"
tls       = true
client_id = "$NEG_ID"
token     = "$NEG_TOKEN"
EOF
"$ROOT/rust/target/release/pierce-client-init" \
  --config "$WORK/neg.toml" --webui-listen 127.0.0.1:8082 --binary "$BIN/pierce-client" \
  > "$WORK/neg.log" 2>&1 &
NEG_PID=$!
sleep 2
if curl -s "$API/api/clients" -H "$AUTH" | python3 -c '
import sys,json
cid=sys.argv[1]
for c in json.load(sys.stdin)["clients"]:
    if c["id"]==cid:
        sys.exit(0 if not c.get("online") else 1)
sys.exit(1)
' "$NEG_ID"; then
  ok "互斥①：pierce 客户端 TLS+ALPN pierce/1 连 public 口 18444 → 拒绝（未上线）"
else
  bad "互斥①：客户端不应能通过 public 口 18444 接入"
fi
kill $NEG_PID 2>/dev/null; wait $NEG_PID 2>/dev/null || true

# ② 明文帧首字节 0x01 连 public 口 → 不得进入隧道
if python3 - 127.0.0.1 18091 <<'PY'
import socket,sys
host,port=sys.argv[1],int(sys.argv[2])
s=socket.create_connection((host,port),timeout=3)
s.sendall(b"\x01"+b"\x00"*9)
s.settimeout(3)
data=b""
try:
    while True:
        chunk=s.recv(4096)
        if not chunk: break
        data+=chunk
        if len(data)>65536: break
except Exception:
    pass
s.close()
sys.exit(0 if b"WEB" not in data else 1)
PY
then
  ok "互斥②：明文帧 0x01 连 public 口 18091 → 未进入隧道"
else
  bad "互斥②：明文帧 0x01 不应在 public 口进入隧道"
fi

# ③ 普通 HTTPS（ALPN 非 pierce/1）连 tunnel 口 → 不得按四档路由
R=$(curl -sk --max-time 5 --resolve "app.example.com:15000:127.0.0.1" "https://app.example.com:15000/" 2>/dev/null | head -c 200)
if [ -z "$R" ] || ! printf '%s' "$R" | grep -q "WEB1-OK"; then
  ok "互斥③：普通 HTTPS 连 tunnel 口 15000 → 不返回隧道内容"
else
  bad "互斥③：tunnel 口 15000 不应返回四档路由内容"
fi

say "6c. UDP 隧道（proto=udp）与 local=unix:/path"
# proto=udp 的 port 隧道：创建 + proto 回传
R=$(curl -s -o "$WORK/udp-create.out" -w '%{http_code}' -X POST "$API/api/tunnels" -H "$AUTH" -H 'Content-Type: application/json' \
  -d "{\"kind\":\"port\",\"name\":\"dns-udp\",\"client_id\":\"$CID\",\"bind_port\":18083,\"upstream\":\"127.0.0.1:19004\",\"proto\":\"udp\",\"enabled\":true}")
if [ "$R" = "201" ] && python3 -c '
import json,sys
t=json.load(open(sys.argv[1]))
sys.exit(0 if t.get("proto")=="udp" and t.get("kind")=="port" and t.get("bind_port")==18083 else 1)
' "$WORK/udp-create.out"; then
  ok "创建 proto=udp 的 port 隧道（201，proto 回传）"
else
  bad "proto=udp 隧道创建失败，实际 $R $(cat "$WORK/udp-create.out")"
fi

# 数据面绑定成功（该隧道 online=true 且无 port 错误）
UDP_ONLINE=0
for i in $(seq 1 20); do
  sleep 0.3
  if curl -s "$API/api/tunnels" -H "$AUTH" | python3 -c '
import sys,json
for t in json.load(sys.stdin)["tunnels"]:
    if t.get("name")=="dns-udp":
        s=t.get("stats") or {}
        sys.exit(0 if s.get("online") and not s.get("error") else 1)
sys.exit(1)
'; then UDP_ONLINE=1; break; fi
done
if [ "$UDP_ONLINE" = "1" ]; then
  ok "UDP 隧道 bind 成功（数据面 online）"
else
  bad "UDP 隧道未上线: $(curl -s "$API/api/tunnels" -H "$AUTH" | python3 -c 'import sys,json;print([t.get("stats") for t in json.load(sys.stdin)["tunnels"] if t.get("name")=="dns-udp"])' 2>/dev/null)"
fi

# UDP 中继回环：发一个报文经 18083 到 127.0.0.1:19004 并原样返回
if python3 - <<'PY'
import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(2)
try:
    s.sendto(b"PIERCE-UDP", ("127.0.0.1", 18083))
    data, _ = s.recvfrom(65535)
except Exception:
    sys.exit(1)
sys.exit(0 if data == b"PIERCE-UDP" else 1)
PY
then
  ok "UDP 隧道：18083 → 127.0.0.1:19004 回环成功"
else
  bad "UDP 隧道回环失败（18083 → 19004 无回包）"
fi

# local=unix:/path：创建被接受，且经 CONFIG 下发写回客户端配置
R=$(curl -s -o "$WORK/unix-create.out" -w '%{http_code}' -X POST "$API/api/tunnels" -H "$AUTH" -H 'Content-Type: application/json' \
  -d "{\"kind\":\"site\",\"name\":\"unix-web\",\"client_id\":\"$CID\",\"domains\":[\"unix.example.com\"],\"http\":{\"upstream\":\"unix:/tmp/pierce-e2e.sock\"},\"enabled\":true}")
if [ "$R" = "201" ] && python3 -c '
import json,sys
t=json.load(open(sys.argv[1]))
sys.exit(0 if ((t.get("http") or {}).get("upstream"))=="unix:/tmp/pierce-e2e.sock" and t.get("kind")=="site" else 1)
' "$WORK/unix-create.out"; then
  ok "创建 local=unix:/path 隧道（201，local 原样回传）"
else
  bad "local=unix:/path 隧道创建失败，实际 $R $(cat "$WORK/unix-create.out")"
fi
UNIX_PUSHED=0
for i in $(seq 1 20); do
  sleep 0.3
  if grep -q 'unix:/tmp/pierce-e2e.sock' "$WORK/client.toml" 2>/dev/null; then UNIX_PUSHED=1; break; fi
done
if [ "$UNIX_PUSHED" = "1" ]; then
  ok "unix local 已随 CONFIG 下发并写回客户端 client.toml"
else
  bad "unix local 未下发到客户端配置"
fi

say "7. 连接复用与统计"
for i in 1 2 3; do curl -sk --max-time 5 --resolve "app.example.com:18444:127.0.0.1" "https://app.example.com:18444/" >/dev/null; done
sleep 3   # 等 stats 事件（2s 一次）
curl -s "$API/api/overview" -H "$AUTH" | python3 -c '
import sys,json
o=json.load(sys.stdin)
print("  server: clients_online=%s tunnels=%s active=%s rx_bps=%s tx_bps=%s"%(
  o["server"]["clients_online"],o["server"]["tunnels_total"],o["server"]["active_streams"],
  o["server"]["rx_bps"],o["server"]["tx_bps"]))
print("  totals: rx=%s tx=%s requests=%s errors=%s"%(o["totals"]["rx_bytes"],o["totals"]["tx_bytes"],o["totals"]["requests"],o["totals"]["errors"]))
for t in o["tunnels"]:
  s=t.get("stats") or {}
  print("   %-10s %-6s online=%s rx=%s req=%s err=%s"%(t["name"],t["kind"],s.get("online"),s.get("rx_bytes"),s.get("requests"),s.get("error","")))
'
RX=$(curl -s "$API/api/overview" -H "$AUTH" | python3 -c 'import sys,json;print(json.load(sys.stdin)["totals"]["rx_bytes"])')
[ "${RX:-0}" -gt 0 ] && ok "统计有字节数（rx=$RX）" || bad "统计 rx_bytes 仍为 0"

# C5：server.relay 指标形状与流量后计数
curl -s "$API/api/overview" -H "$AUTH" > "$WORK/overview-c5.json"
if python3 - "$WORK/overview-c5.json" <<'PY'
import json,sys
relay=json.load(open(sys.argv[1]))["server"]["relay"]
def is_int(v): return isinstance(v,int) and not isinstance(v,bool)
ok=(isinstance(relay.get("splice_enabled"), bool)
    and is_int(relay.get("pipe_capacity")) and relay["pipe_capacity"] > 0
    and is_int(relay.get("splice_conns")) and relay["splice_conns"] >= 0
    and is_int(relay.get("copy_conns")) and relay["copy_conns"] >= 0)
sys.exit(0 if ok else 1)
PY
then
  ok "overview.server.relay：splice_enabled=bool、pipe_capacity>0、splice/copy_conns 非负整数"
else
  bad "overview.server.relay 字段缺失或类型错误: $(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["server"].get("relay"))' "$WORK/overview-c5.json" 2>/dev/null)"
fi
if python3 - "$WORK/overview-c5.json" <<'PY'
import json,sys
relay=json.load(open(sys.argv[1]))["server"]["relay"]
sys.exit(0 if (relay.get("copy_conns",0) > 0 or relay.get("splice_conns",0) > 0) else 1)
PY
then
  ok "跑过流量后 relay.copy_conns 或 splice_conns > 0"
else
  bad "跑过流量后 relay.copy_conns/splice_conns 仍为 0"
fi

say "8. 控制台静态资源"
R=$(curl -s -o /dev/null -w '%{http_code}' "$API/")
[ "$R" = "200" ] && ok "GET / 返回控制台 index.html（$R）" || bad "控制台首页 $R"
R=$(curl -s -o /dev/null -w '%{http_code}' "$API/tunnels")
[ "$R" = "200" ] && ok "SPA 回退：/tunnels → 200" || bad "SPA 回退 $R"
# 不存在的 hashed 资源必须 404，绝不能回落成 index.html（否则浏览器拿 HTML 当 JS → 白屏）
R=$(curl -s -o "$WORK/asset-missing.out" -w '%{http_code}' "$API/assets/not-exist.js")
CT=$(curl -s -o /dev/null -w '%{content_type}' "$API/assets/not-exist.js")
if [ "$R" = "404" ] && [ "${CT#text/html}" = "$CT" ]; then
  ok "缺失的 /assets/*.js 返回 404 且非 text/html（$R, $CT）"
else
  bad "缺失资源应 404 且非 HTML，实际 $R $CT $(head -c 120 "$WORK/asset-missing.out")"
fi
# index.html 必须 no-cache，避免发版后老用户卡在旧 index
CC=$(curl -sI "$API/" | tr -d '\r' | awk 'tolower($1)=="cache-control:"{ $1=""; sub(/^ /,""); print }')
if [ "${CC#*no-cache}" != "$CC" ]; then
  ok "index.html Cache-Control 含 no-cache（$CC）"
else
  bad "index.html Cache-Control 应含 no-cache，实际 '$CC'"
fi

say "8b. 首次启动自动生成配置（不传 --config，幂等）"
AUTO="$WORK/auto"; rm -rf "$AUTO"; mkdir -p "$AUTO"
AUTO_PORT=""
for p in $(seq 18180 18189); do
  if ! (exec 3<>/dev/tcp/127.0.0.1/$p) 2>/dev/null; then AUTO_PORT=$p; break; fi
done
[ -n "$AUTO_PORT" ] || AUTO_PORT=18180
AUTO_CFG="$AUTO/pierced.toml"
start_auto_pierced() {
  env \
    PIERCE_CONFIG="$AUTO_CFG" \
    PIERCE_LISTEN="127.0.0.1:$AUTO_PORT" \
    PIERCE_DATA_DIR="$AUTO/data" \
    PIERCE_RUST_BIN="$BIN/pierce-server" \
    PIERCE_WEB_DIR="$ROOT/web/dist" \
    PIERCE_TUNNEL_LISTEN="127.0.0.1:18191" \
    PIERCE_PUBLIC_LISTEN="127.0.0.1:18190,127.0.0.1:18192" \
    PIERCE_UPDATE_URL="" \
    "$BIN/pierced" > "$1" 2>&1 &
  echo $!
}
P1=$(start_auto_pierced "$AUTO/run1.log")
for i in $(seq 1 60); do
  curl -sf "http://127.0.0.1:$AUTO_PORT/api/health" >/dev/null 2>&1 && break
  sleep 0.1
done
if [ -f "$AUTO_CFG" ] && grep -q '^# pierced configuration' "$AUTO_CFG" && grep -q "listen = \"127.0.0.1:$AUTO_PORT\"" "$AUTO_CFG"; then
  ok "未传 --config 时自动生成带注释的 $AUTO_CFG"
else
  bad "首次启动未生成预期配置: $(ls -la "$AUTO" 2>/dev/null | head)"
fi
if grep -q 'generated default config' "$AUTO/run1.log"; then
  ok "首次启动日志提示 generated default config"
else
  bad "首次启动日志缺少 generated default config: $(head -5 "$AUTO/run1.log")"
fi
R=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$AUTO_PORT/api/health")
[ "$R" = "200" ] && ok "自动生成配置后控制台 API 可达（$R）" || bad "自动生成配置后 API 健康检查 $R"
H1=$(sha256sum "$AUTO_CFG" | awk '{print $1}')
kill -TERM "$P1" 2>/dev/null; wait "$P1" 2>/dev/null || true
P2=$(start_auto_pierced "$AUTO/run2.log")
for i in $(seq 1 60); do
  curl -sf "http://127.0.0.1:$AUTO_PORT/api/health" >/dev/null 2>&1 && break
  sleep 0.1
done
H2=$(sha256sum "$AUTO_CFG" | awk '{print $1}')
if [ "$H1" = "$H2" ]; then
  ok "第二次启动未重写配置文件（sha256 不变）"
else
  bad "第二次启动重写了配置文件（$H1 → $H2）"
fi
if grep -q 'generated default config' "$AUTO/run2.log"; then
  bad "第二次启动仍报告生成配置"
else
  ok "第二次启动未再次生成配置"
fi
kill -TERM "$P2" 2>/dev/null; wait "$P2" 2>/dev/null || true

say "9. 热生效：新增一条 port 隧道（不重启）"
HOT_PORT=""
# Keep 18082 / 18443 free for the custom-entry test in 9e.
for p in $(seq 18093 18100); do
  if ! (exec 3<>/dev/tcp/127.0.0.1/$p) 2>/dev/null; then HOT_PORT=$p; break; fi
done
[ -n "$HOT_PORT" ] || { echo "  no free port for hot-reload test"; HOT_PORT=18093; }
mk "{\"kind\":\"port\",\"name\":\"nas-http2\",\"client_id\":\"$CID\",\"bind_port\":$HOT_PORT,\"upstream\":\"127.0.0.1:19002\",\"enabled\":true}" >/dev/null
sleep 1
R=$(curl -s --max-time 5 "http://127.0.0.1:$HOT_PORT/")
check "热生效：新端口 $HOT_PORT 立刻可用 → WEB2" "WEB2-OK" "$R"

say "9b. 服务端下发配置：改客户端连接池并写回客户端本地 client.toml"
R=$(curl -s -o "$WORK/push.out" -w '%{http_code}' -X PUT "$API/api/clients/$CID" -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"pool_target":16,"pool_max":64,"direct":null}')
sleep 2
if [ "$R" = "200" ] && grep -q "^pool      = 16$" "$WORK/client.toml" && grep -q "^pool_max  = 64$" "$WORK/client.toml" \
  && grep -q '^\[\[tunnels\]\]$' "$WORK/client.toml"; then
  ok "服务端下发 pool_target=16/pool_max=64 → 客户端热生效并写回 client.toml（含隧道表）"
else
  bad "服务端下发配置未写回 client.toml（HTTP $R）: $(cat "$WORK/push.out")"
fi
R=$(curl -s -o "$WORK/push-bad.out" -w '%{http_code}' -X PUT "$API/api/clients/$CID" -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"pool_target":100,"pool_max":10,"direct":null}')
if [ "$R" = "400" ] && grep -q "pool_max must be" "$WORK/push-bad.out"; then ok "下发配置校验：pool_max < pool_target 被拒（400）"; else bad "非法下发配置应被拒，实际 $R $(cat "$WORK/push-bad.out")"; fi

say "9c. 入口热生效：改 public_listen 增删地址"
R=$(curl -s -o "$WORK/entry-add.out" -w '%{http_code}' -X PUT "$API/api/settings" -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"public_listen":["127.0.0.1:18091","127.0.0.1:18444","127.0.0.1:18445"]}')
if [ "$R" = "200" ]; then ok "PUT /api/settings 新增 public 地址 18445"; else bad "新增 public 地址失败：$R $(cat "$WORK/entry-add.out")"; fi
WEB1_ID=$(curl -s "$API/api/tunnels" -H "$AUTH" | python3 -c '
import sys,json
for t in json.load(sys.stdin)["tunnels"]:
    if t.get("name")=="web1":
        print(t["id"]); break
else:
    sys.exit(1)
')
# ports 语义：18445 不在 web1 的 https.ports([18444]) 里 → 新监听起来了，但该站点不应答（404）
FILTER_OK=0; CODE=""
for i in $(seq 1 20); do
  sleep 0.3
  CODE=$(curl -sk --max-time 3 -o "$WORK/p18445.out" -w '%{http_code}' --resolve "app.example.com:18445:127.0.0.1" "https://app.example.com:18445/" 2>/dev/null)
  [ "$CODE" = "404" ] && { FILTER_OK=1; break; }
done
if [ "$FILTER_OK" = "1" ]; then
  ok "ports 语义：18445 不在 web1 https.ports 中 → 该站点不回应该端口（404）"
else
  bad "18445 不在 ports 中应回 404，实际 $CODE $(head -c 120 "$WORK/p18445.out" 2>/dev/null)"
fi
# 把 18445 加进 web1 的 https.ports → 同一地址立刻通（web1 的 443 上游是 19002 → WEB2）
R=$(curl -s -o "$WORK/ports-add.out" -w '%{http_code}' -X PUT "$API/api/tunnels/$WEB1_ID" -H "$AUTH" -H 'Content-Type: application/json' \
  -d "{\"kind\":\"site\",\"name\":\"web1\",\"client_id\":\"$CID\",\"domains\":[\"app.example.com\"],\"http\":{\"upstream\":\"127.0.0.1:19001\",\"ports\":[18091]},\"https\":{\"upstream\":\"127.0.0.1:19002\",\"backend\":\"plain\",\"ports\":[18444,18445]},\"enabled\":true}")
if [ "$R" = "200" ]; then ok "把 18445 加入 web1 的 https.ports"; else bad "更新 web1 https.ports 失败：$R $(cat "$WORK/ports-add.out")"; fi
R3=""
for i in $(seq 1 20); do
  sleep 0.3
  R3=$(curl -sk --max-time 3 --resolve "app.example.com:18445:127.0.0.1" "https://app.example.com:18445/" 2>/dev/null)
  printf '%s' "$R3" | grep -q "WEB2-OK" && break
done
check "加入 ports 后 18445 立刻生效（https → WEB2，web1 的 443 上游）" "WEB2-OK" "$R3"
# 复原 web1 的 https.ports，后续断言继续用 18444
curl -s -o /dev/null -X PUT "$API/api/tunnels/$WEB1_ID" -H "$AUTH" -H 'Content-Type: application/json' \
  -d "{\"kind\":\"site\",\"name\":\"web1\",\"client_id\":\"$CID\",\"domains\":[\"app.example.com\"],\"http\":{\"upstream\":\"127.0.0.1:19001\",\"ports\":[18091]},\"https\":{\"upstream\":\"127.0.0.1:19002\",\"backend\":\"plain\",\"ports\":[18444]},\"enabled\":true}"
GROW_OK=0
for i in $(seq 1 20); do
  if curl -s "$API/api/overview" -H "$AUTH" | python3 -c '
import sys,json
entries=json.load(sys.stdin)["server"]["entry"]
pub=[e for e in entries if e.get("role","").startswith("public")]
sys.exit(0 if len(pub)==3 and all(e.get("listening") for e in pub) else 1)
'; then GROW_OK=1; break; fi
  sleep 0.3
done
if [ "$GROW_OK" = "1" ]; then
  ok "快照 server.entry：public 增至 3 条且全部 listening"
else
  bad "新增地址后快照不对: $(curl -s "$API/api/overview" -H "$AUTH" | python3 -c 'import sys,json;print(json.load(sys.stdin)["server"]["entry"])' 2>/dev/null)"
fi

R=$(curl -s -o "$WORK/entry-del.out" -w '%{http_code}' -X PUT "$API/api/settings" -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"public_listen":["127.0.0.1:18091","127.0.0.1:18444"]}')
if [ "$R" = "200" ]; then ok "PUT /api/settings 移除 public 地址 18445"; else bad "移除 public 地址失败：$R $(cat "$WORK/entry-del.out")"; fi
GONE=0
for i in $(seq 1 20); do
  sleep 0.3
  if ! (exec 3<>/dev/tcp/127.0.0.1/18445) 2>/dev/null; then GONE=1; break; fi
done
[ "$GONE" = "1" ] && ok "移除后 18445 停止监听" || bad "移除后 18445 仍在监听"
R=$(curl -s --max-time 5 -H 'Host: api.example.com' "http://127.0.0.1:18091/")
check "移除 18445 后其余 public 地址不受影响（18091 → WEB2）" "WEB2-OK" "$R"
SHRINK_OK=0
for i in $(seq 1 20); do
  if curl -s "$API/api/overview" -H "$AUTH" | python3 -c '
import sys,json
entries=json.load(sys.stdin)["server"]["entry"]
pub=[e for e in entries if e.get("role","").startswith("public")]
sys.exit(0 if len(pub)==2 and all(e.get("listening") for e in pub) else 1)
'; then SHRINK_OK=1; break; fi
  sleep 0.3
done
if [ "$SHRINK_OK" = "1" ]; then
  ok "快照 server.entry：public 回到 2 条且 listening 全 true"
else
  bad "移除地址后快照不对: $(curl -s "$API/api/overview" -H "$AUTH" | python3 -c 'import sys,json;print(json.load(sys.stdin)["server"]["entry"])' 2>/dev/null)"
fi

say "9d. 更新设置整块可改（保存即生效 → GET 回显 → 越界 400 → 恢复）"
ORIG_SETTINGS=$(curl -s "$API/api/settings" -H "$AUTH")
R=$(curl -s -o "$WORK/updset.out" -w '%{http_code}' -X PUT "$API/api/settings" -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"update_interval_sec":120,"update_timeout_sec":90,"update_stall_timeout_sec":30,"update_keep_backups":3,"update_check_insecure":false}')
if [ "$R" = "200" ]; then ok "PUT 更新设置（interval/timeout/stall/keep/insecure）"; else bad "PUT 更新设置失败：$R $(cat "$WORK/updset.out")"; fi
if curl -s "$API/api/settings" -H "$AUTH" | python3 -c '
import sys,json
s=json.load(sys.stdin)["settings"]
sys.exit(0 if s.get("update_interval_sec")==120 and s.get("update_timeout_sec")==90
         and s.get("update_stall_timeout_sec")==30 and s.get("update_keep_backups")==3
         and s.get("update_check_insecure") is False else 1)
'; then
  ok "GET /api/settings 回显新的更新设置"
else
  bad "GET /api/settings 未回显更新设置: $(curl -s "$API/api/settings" -H "$AUTH" | head -c 300)"
fi
UPD_RANGE_OK=0
for CASE in '{"update_interval_sec":59}|update_interval_sec' '{"update_timeout_sec":3601}|update_timeout_sec' '{"update_stall_timeout_sec":601}|update_stall_timeout_sec' '{"update_keep_backups":11}|update_keep_backups'; do
  BODY="${CASE%%|*}"; FIELD="${CASE##*|}"
  R=$(curl -s -o "$WORK/updset-bad.out" -w '%{http_code}' -X PUT "$API/api/settings" -H "$AUTH" -H 'Content-Type: application/json' -d "$BODY")
  if [ "$R" = "400" ] && grep -q "$FIELD" "$WORK/updset-bad.out"; then UPD_RANGE_OK=$((UPD_RANGE_OK+1)); fi
done
if [ "$UPD_RANGE_OK" = "4" ]; then
  ok "更新设置越界返回 400 且错误信息带字段名（4 项）"
else
  bad "更新设置越界校验不完整（$UPD_RANGE_OK/4）: $(cat "$WORK/updset-bad.out")"
fi
RESTORE=$(python3 - "$ORIG_SETTINGS" <<'PY'
import json,sys
s=json.loads(sys.argv[1])["settings"]
keys=("update_interval_sec","update_timeout_sec","update_stall_timeout_sec","update_keep_backups","update_check_insecure")
print(json.dumps({k:s.get(k) for k in keys}))
PY
)
R=$(curl -s -o "$WORK/updset-restore.out" -w '%{http_code}' -X PUT "$API/api/settings" -H "$AUTH" -H 'Content-Type: application/json' -d "$RESTORE")
if [ "$R" = "200" ] && curl -s "$API/api/settings" -H "$AUTH" | python3 -c '
import sys,json
s=json.load(sys.stdin)["settings"]
want=json.loads(sys.argv[1])
sys.exit(0 if all(s.get(k)==want.get(k) for k in want) else 1)
' "$RESTORE"; then
  ok "更新设置已恢复原值"
else
  bad "更新设置恢复失败：$R $(cat "$WORK/updset-restore.out")"
fi

say "9e. 自定义入口端口 + 端口选择 + 明文入口→TLS 出站"
R=$(curl -s -o "$WORK/entry-custom.out" -w '%{http_code}' -X PUT "$API/api/settings" -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"public_listen":["127.0.0.1:18091","127.0.0.1:18444","127.0.0.1:18082","127.0.0.1:18443"]}')
if [ "$R" = "200" ]; then ok "新增自定义入口端口（18082 / 18443，全部并入 public_listen）"; else bad "新增自定义入口端口失败：$R $(cat "$WORK/entry-custom.out")"; fi
# Site only listens on the explicitly selected entry port 18082.
mk "{\"kind\":\"site\",\"name\":\"only80\",\"client_id\":\"$CID\",\"domains\":[\"only.example.com\"],\"http\":{\"upstream\":\"127.0.0.1:19001\",\"ports\":[18082]},\"enabled\":true}" >/dev/null
OK=0
for i in $(seq 1 30); do
  sleep 0.2
  R=$(curl -s --max-time 3 -H 'Host: only.example.com' "http://127.0.0.1:18082/")
  printf '%s' "$R" | grep -q "WEB1-OK" && { OK=1; break; }
done
[ "$OK" = "1" ] && ok "站点只在选定的入口 18082 生效 → WEB1" || bad "选定入口 18082 未生效: ${R:-}"
R=$(curl -s --max-time 3 -o /dev/null -w '%{http_code}' -H 'Host: only.example.com' "http://127.0.0.1:18091/")
[ "$R" = "404" ] && ok "未选中的入口 18091 明文 → 404（ports 过滤）" || bad "未选中入口明文应 404，实际 $R"
# Unselected entry ports also 404 over TLS: the fallback terminates (self-signed
# / managed cert) then the Host dispatch is filtered by the accept port.
TLS404=0
for i in $(seq 1 20); do
  R=$(curl -sk --max-time 3 -o /dev/null -w '%{http_code}' --resolve "only.example.com:18091:127.0.0.1" "https://only.example.com:18091/" 2>/dev/null)
  [ "$R" = "404" ] && { TLS404=1; break; }
  sleep 0.2
done
[ "$TLS404" = "1" ] && ok "未选中的入口 18091 https → 404（按 accept 端口过滤）" || bad "未选中入口 https 应 404，实际 ${R:-}"
TLS404B=0
for i in $(seq 1 20); do
  R=$(curl -sk --max-time 3 -o /dev/null -w '%{http_code}' --resolve "only.example.com:18443:127.0.0.1" "https://only.example.com:18443/" 2>/dev/null)
  [ "$R" = "404" ] && { TLS404B=1; break; }
  sleep 0.2
done
[ "$TLS404B" = "1" ] && ok "未选中的入口 18443 https → 404（ports 过滤）" || bad "18443 未选中应 404，实际 ${R:-}"
# 明文入口 -> TLS 出站（2x2 的新格）：边缘向 19003 重新发起 TLS。
mk "{\"kind\":\"site\",\"name\":\"tlsout\",\"client_id\":\"$CID\",\"domains\":[\"tlsout.example.com\"],\"http\":{\"upstream\":\"127.0.0.1:19003\",\"ports\":[18082],\"backend\":\"tls\",\"tls_verify\":false,\"tls_sni\":\"app.example.com\"},\"enabled\":true}" >/dev/null
OUT_OK=0
for i in $(seq 1 30); do
  sleep 0.2
  R=$(curl -s --max-time 4 -H 'Host: tlsout.example.com' "http://127.0.0.1:18082/" | head -c 300)
  printf '%s' "$R" | grep -q "s_server" && { OUT_OK=1; break; }
done
[ "$OUT_OK" = "1" ] && ok "明文入口 → TLS 出站（tls_verify=false）→ 内网 s_server" || bad "明文入口→TLS 出站失败: ${R:-}"
# Invalid address is rejected with 400 naming public_listen.
R=$(curl -s -o "$WORK/entry-bad.out" -w '%{http_code}' -X PUT "$API/api/settings" -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"public_listen":["127.0.0.1:99999"]}')
if [ "$R" = "400" ] && grep -q 'public_listen' "$WORK/entry-bad.out"; then
  ok "非法入口地址被拒（400，点名 public_listen）"
else
  bad "非法入口地址应 400，实际 $R $(cat "$WORK/entry-bad.out")"
fi
# Restore the original single entry list.
R=$(curl -s -o /dev/null -w '%{http_code}' -X PUT "$API/api/settings" -H "$AUTH" -H 'Content-Type: application/json' \
  -d '{"public_listen":["127.0.0.1:18091","127.0.0.1:18444"]}')
[ "$R" = "200" ] && ok "入口已恢复（public_listen = 18091 / 18444）" || bad "恢复入口失败：$R"

say "10. 端口占用 → port_errors 只影响该隧道"
curl -s -X POST "$API/api/tunnels" -H "$AUTH" -H 'Content-Type: application/json' \
  -d "{\"kind\":\"port\",\"name\":\"clash\",\"client_id\":\"$CID\",\"bind_port\":18081,\"upstream\":\"127.0.0.1:19001\",\"enabled\":true}" >/dev/null
sleep 1
curl -s "$API/api/tunnels" -H "$AUTH" | python3 -c '
import sys,json
for t in json.load(sys.stdin)["tunnels"]:
    if t["name"]=="clash":
        s=t.get("stats") or {}
        print("  clash online=%s error=%r"%(s.get("online"), s.get("error","")))
'
curl -s --max-time 5 -H 'Host: api.example.com' "http://127.0.0.1:18091/" | grep -q WEB2-OK && ok "冲突隧道不影响其它隧道（api 仍 200）" || bad "冲突影响了其它隧道"

say "12. 性能（环回，仅供参考）"
dd if=/dev/zero of="$WORK/www1/big.bin" bs=1M count=200 2>/dev/null
B0=$(curl -s -o /dev/null -w '%{speed_download}' "http://127.0.0.1:19001/big.bin")
B1=$(curl -s -o /dev/null -w '%{speed_download}' "http://127.0.0.1:$PORT_TUNNEL/big.bin")
B2=$(curl -sk -o /dev/null -w '%{speed_download}' --resolve "app.example.com:18444:127.0.0.1" "https://app.example.com:18444/big.bin")
for i in $(seq 1 100); do
  curl -sk -o /dev/null -w '%{time_starttransfer}\n' --resolve "app.example.com:18444:127.0.0.1" "https://app.example.com:18444/"
done > "$WORK/lat.txt"
python3 - "$B0" "$B1" "$B2" "$WORK/lat.txt" <<'PYEOF'
import sys
b0,b1,b2=[float(x)/1048576 for x in sys.argv[1:4]]
lat=sorted(float(x)*1000 for x in open(sys.argv[4]) if x.strip())
print("  吞吐: 直连 %.0f MB/s | port 模式 %.0f MB/s (%.0f%%) | https 模式 %.0f MB/s (%.0f%%)"%(
  b0,b1,100*b1/b0,b2,100*b2/b0))
print("  延迟(https, 小响应): p50 %.2f ms  p99 %.2f ms  (n=%d)"%(lat[len(lat)//2],lat[int(len(lat)*0.99)-1],len(lat)))
PYEOF

say "11. 客户端改走 TLS + ALPN pierce/1（同一 tunnel 口 15000）"
# 等旧启动器把客户端（及其 8081 WebUI 监听）收干净，再起新的；否则第 14 节的
# 健康闸门可能因子进程抢不到 8081 而误判并回滚。
kill $CLIENT_PID 2>/dev/null
for i in $(seq 1 30); do
  kill -0 "$CLIENT_PID" 2>/dev/null || break
  sleep 0.1
done
sleep 0.5
cat > "$WORK/client.toml" <<EOF
server    = "127.0.0.1:15000"
tls       = true
client_id = "$CID"
token     = "$CTOKEN"
pool      = 32
pool_max  = 128
EOF
PIERCE_UPDATE_CA_FILE="$WORK/update/certs/ca.crt" \
  "$ROOT/rust/target/release/pierce-client-init" \
  --config "$WORK/client.toml" --webui-listen 127.0.0.1:8081 --binary "$BIN/pierce-client" \
  > "$WORK/client-alpn.log" 2>&1 &
CLIENT_PID=$!
sleep 3
curl -s "$API/api/clients" -H "$AUTH" | python3 -c 'import sys,json;c=json.load(sys.stdin)["clients"][0];print("  client(ALPN 15000) online=%s work_conns=%s idle=%s"%(c["online"],c["work_conns"],c["idle_conns"]))'
R=$(curl -sk --max-time 5 --resolve "app.example.com:18444:127.0.0.1" "https://app.example.com:18444/")
check "ALPN 隧道入口：客户端连 15000 上线后 https 侧仍通 → WEB2（web1 的 443 上游）" "WEB2-OK" "$R"
R=$(curl -s --max-time 5 "http://127.0.0.1:$PORT_TUNNEL/")
check "ALPN 隧道入口：port 模式仍通 → WEB1" "WEB1-OK" "$R"

say "12b. v2 → v3 迁移（同域 https+tcp 两条合并成一条 site，只跑一次）"
MIG="$WORK/migrate"
rm -rf "$MIG"; mkdir -p "$MIG/data"
python3 - "$MIG/data/pierced.db" <<'PY'
import sqlite3, sys
db = sqlite3.connect(sys.argv[1])
db.executescript("""
CREATE TABLE tunnels (
  id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, client_id TEXT NOT NULL,
  mode TEXT NOT NULL, bind_port INTEGER, domains TEXT NOT NULL,
  path_prefix TEXT NOT NULL DEFAULT '', local TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
INSERT INTO settings (key, value) VALUES ('schema_version', '3');
""")
rows = [
    ("m-web", "web1", "https", '["mig.example.com"]', "", "127.0.0.1:19001", 1),
    ("m-tls", "tls1", "tcp", '["mig.example.com"]', "", "127.0.0.1:19003", 2),
]
for tid, name, mode, domains, pp, local, ts in rows:
    db.execute("INSERT INTO tunnels (id,name,client_id,mode,domains,path_prefix,local,enabled,created_at,updated_at) VALUES (?,?,?,?,?,?,?,1,?,?)",
               (tid, name, "home", mode, domains, pp, local, ts, ts))
db.commit(); db.close()
PY
cat > "$MIG/pierced.toml" <<EOF
listen = "127.0.0.1:18280"
data_dir = "$MIG/data"
rust_bin = "$BIN/pierce-server"
tunnel_listen = ["127.0.0.1:15100"]
admin_user = "admin"
admin_password = "admin123"
web_dir = "$ROOT/web/dist"
update_url = ""
update_dir = ""

[public]
http  = ["127.0.0.1:15092"]
https = []
EOF
"$BIN/pierced" --config "$MIG/pierced.toml" > "$MIG/run1.log" 2>&1 &
MIG_PID=$!
for i in $(seq 1 80); do curl -sf "http://127.0.0.1:18280/api/health" >/dev/null 2>&1 && break; sleep 0.1; done
MIG_TOKEN=$(curl -s -X POST "http://127.0.0.1:18280/api/auth/login" -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"admin123"}' | python3 -c 'import sys,json;print(json.load(sys.stdin)["token"])')
MIG_LIST=$(curl -s "http://127.0.0.1:18280/api/tunnels" -H "Authorization: Bearer $MIG_TOKEN")
if python3 - "$MIG_LIST" <<'PY'
import json,sys
rows=json.loads(sys.argv[1])["tunnels"]
sys.exit(0 if len(rows)==1 and rows[0].get("name")=="web1" and rows[0].get("kind")=="site"
         and (rows[0].get("http") or {}).get("upstream")=="127.0.0.1:19001"
         and (rows[0].get("https") or {}).get("backend")=="tls"
         and (rows[0].get("https") or {}).get("upstream")=="127.0.0.1:19003" else 1)
PY
then
  ok "迁移：同域 https+tcp 合并成一条 site（http 19001 + https/tls 19003）"
else
  bad "迁移后隧道列表不对: $MIG_LIST"
fi
if grep -q 'tunnel web1 migrated: mode=https -> site(http+https/plain)' "$MIG/run1.log" \
  && grep -q 'tunnel tls1 merged into site web1' "$MIG/run1.log"; then
  ok "迁移日志有逐条记录（web1 migrated / tls1 merged）"
else
  bad "迁移日志缺少记录: $(grep -i 'migrat\|merged' "$MIG/run1.log" | head -5)"
fi
kill -TERM "$MIG_PID" 2>/dev/null; wait "$MIG_PID" 2>/dev/null || true
"$BIN/pierced" --config "$MIG/pierced.toml" > "$MIG/run2.log" 2>&1 &
MIG_PID=$!
for i in $(seq 1 80); do curl -sf "http://127.0.0.1:18280/api/health" >/dev/null 2>&1 && break; sleep 0.1; done
if grep -q 'tunnel web1 migrated' "$MIG/run2.log"; then
  bad "第二次启动又执行了迁移"
else
  ok "第二次启动不重复迁移"
fi
MIG_LIST2=$(curl -s "http://127.0.0.1:18280/api/tunnels" -H "Authorization: Bearer $MIG_TOKEN")
if python3 - "$MIG_LIST2" <<'PY'
import json,sys
rows=json.loads(sys.argv[1])["tunnels"]
sys.exit(0 if len(rows)==1 and rows[0].get("name")=="web1" and rows[0].get("kind")=="site" else 1)
PY
then
  ok "二次启动后仍是同一条 site（迁移幂等）"
else
  bad "二次启动后隧道被改动: $MIG_LIST2"
fi
kill -TERM "$MIG_PID" 2>/dev/null; wait "$MIG_PID" 2>/dev/null || true

say "13. 回滚演练（假包内 pierced 立即 panic → launcher 自动还原 .bak）"
PRE_PID=$(pgrep -P "$LAUNCHER_PID" | head -n1 || true)
PRE_SHA=$(sha256sum "$BIN/pierced" | awk '{print $1}')
mkdir -p "$WORK/update/pkg/pierce-server-v100.0.0-linux-x86_64" "$WORK/update/download/v100.0.0" "$WORK/panicpierced"
cp "$BIN/pierce-server" "$WORK/update/pkg/pierce-server-v100.0.0-linux-x86_64/pierce-server"
cat > "$WORK/panicpierced/main.go" <<'GO'
package main

func main() { panic("simulated broken control plane") }
GO
if ( cd "$WORK/panicpierced" && go mod init panicpierced >/dev/null 2>&1 && go build -o "$WORK/update/pkg/pierce-server-v100.0.0-linux-x86_64/pierced" . ); then
  RPATH="$WORK/update/pkg/pierce-server-v100.0.0-linux-x86_64"
else
  bad "构建 panic pierced 失败"
  RPATH=""
fi
RPKG="$WORK/update/download/v100.0.0/pierce-server-v100.0.0-linux-x86_64.tar.gz"
if [ -n "$RPATH" ]; then
  tar -czf "$RPKG" -C "$WORK/update/pkg" "pierce-server-v100.0.0-linux-x86_64"
fi
RSHA=$(sha256sum "$RPKG" 2>/dev/null | awk '{print $1}')
RSIZE=$(stat -c %s "$RPKG" 2>/dev/null || echo 0)
cat > "$WORK/update/manifest.json" <<EOF
{
  "schema": 2,
  "server_version": "v100.0.0",
  "client_version": "v77.0.0",
  "published_at": "2027-01-01T00:00:00Z",
  "min_supported": "v0.1.0",
  "notes": "rollback drill",
  "url_base": "https://127.0.0.1:18092/download/v100.0.0",
  "targets": [{
    "id": "linux-x86_64",
    "server": {"name": "pierce-server-v100.0.0-linux-x86_64.tar.gz", "sha256": "$RSHA", "size": $RSIZE}
  }]
}
EOF
R=$(curl -s -o "$WORK/check_rollback.out" -w '%{http_code}' -X POST "$API/api/version/check" -H "$AUTH")
ROLLBACK_OK=0; RB_VER=""
for i in $(seq 1 120); do
  sleep 0.5
  RB_VER=$(curl -s "$API/api/version" -H "$AUTH" 2>/dev/null || true)
  if python3 - "$RB_VER" <<'PY'
import json,sys
try:
    st=json.loads(sys.argv[1])["version"]
except Exception:
    sys.exit(1)
ok = (st.get("state")=="rolled_back" and st.get("current_version")=="v99.0.0"
      and bool(st.get("last_error","").strip()))
sys.exit(0 if ok else 1)
PY
  then ROLLBACK_OK=1; break; fi
done
if [ "$ROLLBACK_OK" = "1" ]; then
  ok "回滚演练：/api/version state=rolled_back 且 last_error 非空（current_version=v99.0.0）"
else
  bad "回滚演练失败（HTTP $R）: ${RB_VER:-<no response>}"
fi
RB_PID=""
for i in $(seq 1 40); do
  RB_PID=$(pgrep -P "$LAUNCHER_PID" | head -n1 || true)
  [ -n "$RB_PID" ] && [ "$RB_PID" != "$PRE_PID" ] && break
  sleep 0.1
done
if [ -n "$RB_PID" ] && [ "$RB_PID" != "$PRE_PID" ]; then
  ok "回滚后旧版 pierced 重新拉起（PID $PRE_PID → $RB_PID）"
else
  bad "回滚后 pierced PID 未变化（$PRE_PID → ${RB_PID:-none}）"
fi
RB_SHA=$(sha256sum "$BIN/pierced" | awk '{print $1}')
if [ "$RB_SHA" = "$PRE_SHA" ]; then
  ok "回滚自动还原了旧版 pierced 二进制"
else
  bad "回滚后 pierced 二进制与旧版不一致（$PRE_SHA → $RB_SHA）"
fi
if curl -sf "$API/api/health" >/dev/null; then ok "回滚后 /api/health 可用"; else bad "回滚后 /api/health 不可用"; fi
if kill -0 "$LAUNCHER_PID" 2>/dev/null; then ok "回滚后 pierce-server-init 启动器仍在运行"; else bad "回滚后 pierce-server-init 启动器已退出"; fi
if [ ! -e "$WORK/data/update_pending.json" ]; then ok "回滚 marker 已清理"; else bad "回滚 marker 仍存在"; fi
RB_PS_OK=0
for i in $(seq 1 50); do
  if pgrep -f "$BIN/pierce-server --control unix:$WORK/data/control.sock" >/dev/null; then RB_PS_OK=1; break; fi
  sleep 0.1
done
if [ "$RB_PS_OK" = "1" ]; then
  ok "回滚后 pierce-server 仍在运行"
else
  bad "回滚后 pierce-server 不存在"
fi

say "14. 客户端自更新演练（pierce-client-init → pierce-client，退出码 76 + 健康闸门）"
CLI_CHILD_PID=$(pgrep -P "$CLIENT_PID" -x pierce-client | head -n1 || true)
echo "  更新前 client launcher=$CLIENT_PID child=${CLI_CHILD_PID:-none}"
# 真客户端包（内容就是当前二进制；目录名带 v77.0.0 只为演练版本门控）。
mkdir -p "$WORK/update/pkgcli/pierce-client-v77.0.0-linux-x86_64" "$WORK/update/download/v77.0.0"
cp "$BIN/pierce-client" "$WORK/update/pkgcli/pierce-client-v77.0.0-linux-x86_64/pierce-client"
CLIPKG="$WORK/update/download/v77.0.0/pierce-client-v77.0.0-linux-x86_64.tar.gz"
tar -czf "$CLIPKG" -C "$WORK/update/pkgcli" "pierce-client-v77.0.0-linux-x86_64"
CLISHA=$(sha256sum "$CLIPKG" | awk '{print $1}')
CLISIZE=$(stat -c %s "$CLIPKG")
cat > "$WORK/update/manifest.json" <<EOF
{
  "schema": 2,
  "server_version": "v99.0.0",
  "client_version": "v77.0.0",
  "published_at": "2027-01-01T00:00:00Z",
  "min_supported": "v0.1.0",
  "notes": "client self-update drill",
  "url_base": "https://127.0.0.1:18092/download/v77.0.0",
  "targets": [{
    "id": "linux-x86_64",
    "client": {"name": "pierce-client-v77.0.0-linux-x86_64.tar.gz", "sha256": "$CLISHA", "size": $CLISIZE}
  }]
}
EOF
R=$(curl -s -o "$WORK/cli_update.out" -w '%{http_code}' -X POST "$API/api/clients/$CID/update" -H "$AUTH")
[ "$R" = "202" ] && ok "客户端更新指令已下发（HTTP 202）" || bad "客户端更新指令下发失败：$R $(cat "$WORK/cli_update.out")"
CLI_NEW_PID=""
for i in $(seq 1 100); do
  sleep 0.2
  CLI_NEW_PID=$(pgrep -P "$CLIENT_PID" -x pierce-client | head -n1 || true)
  [ -n "$CLI_NEW_PID" ] && [ "$CLI_NEW_PID" != "$CLI_CHILD_PID" ] && break
done
if [ -z "$CLI_CHILD_PID" ]; then
  bad "采集不到更新前的客户端子进程（启动器 $CLIENT_PID 下没有 pierce-client）"
elif [ -n "$CLI_NEW_PID" ] && [ "$CLI_NEW_PID" != "$CLI_CHILD_PID" ]; then
  ok "退出码 76 → 启动器立即重启客户端（PID $CLI_CHILD_PID → $CLI_NEW_PID）"
else
  bad "客户端 PID 未变化（$CLI_CHILD_PID → ${CLI_NEW_PID:-none}）"
fi
# 立刻撤销指令，避免版本号是假的 v77 造成反复安装。
curl -s -o /dev/null -X DELETE "$API/api/clients/$CID/update" -H "$AUTH" || true
# 新客户端启动后才会消费 marker（healthy/rolled_back），先等它重新上线。
ONLINE_OK=0
for i in $(seq 1 100); do
  if curl -s "$API/api/clients" -H "$AUTH" | python3 -c '
import sys,json
for c in json.load(sys.stdin)["clients"]:
    if c.get("online"):
        sys.exit(0)
sys.exit(1)
'; then ONLINE_OK=1; break; fi
  sleep 0.2
done
[ "$ONLINE_OK" = "1" ] && ok "重启后的客户端重新上线" || bad "重启后的客户端未上线"
MARK_CLEAN=0
for i in $(seq 1 80); do
  [ ! -e "$WORK/client_update.json" ] && { MARK_CLEAN=1; break; }
  sleep 0.1
done
if [ "$MARK_CLEAN" = "1" ]; then ok "客户端更新 marker 已清理（client_update.json 不存在）"; else bad "client_update.json 未清理"; fi
if kill -0 "$CLIENT_PID" 2>/dev/null; then ok "客户端启动器存活（PID $CLIENT_PID）"; else bad "客户端启动器已退出"; fi
# --binary 指向 $BIN/pierce-client，备份由 updater 写在同目录的 pierce-client.bak0。
if [ -f "$BIN/pierce-client.bak0" ]; then ok "旧客户端已备份为 $BIN/pierce-client.bak0"; else bad "缺少 $BIN/pierce-client.bak0 备份"; fi

say "14b. allow_plain_token：v1 明文 token 兼容 / 关闭后 auth_failed"
PT="$WORK/plain-token"; rm -rf "$PT"; mkdir -p "$PT"
PT_API=18380; PT_TUN=15300; PT_WEBUI=8083
pt_start_server() { # $1 = allow_plain_token (true|false)
  cat > "$PT/pierced.toml" <<EOF
listen = "127.0.0.1:$PT_API"
data_dir = "$PT/data"
rust_bin = "$BIN/pierce-server"
tunnel_listen = ["127.0.0.1:$PT_TUN"]
public_listen = []
admin_user = "admin"
admin_password = "admin123"
web_dir = "$ROOT/web/dist"
update_url = ""
update_dir = ""
allow_plain_token = $1
EOF
  "$BIN/pierced" --config "$PT/pierced.toml" > "$PT/pierced-$1.log" 2>&1 &
  PT_PID=$!
}
pt_stop_client() {
  kill "$PT_CLIENT_PID" 2>/dev/null || true
  for i in $(seq 1 50); do
    kill -0 "$PT_CLIENT_PID" 2>/dev/null || break
    sleep 0.1
  done
  # The launcher forwards SIGTERM; make sure the child (and its WebUI port) is gone.
  pkill -f "pierce-client --config $PT/client.toml" 2>/dev/null || true
  for i in $(seq 1 50); do
    if ! (exec 3<>/dev/tcp/127.0.0.1/$PT_WEBUI) 2>/dev/null; then break; fi
    sleep 0.1
  done
}
pt_start_client() { # $1 = log file
  "$ROOT/rust/target/release/pierce-client-init" \
    --config "$PT/client.toml" --webui-listen "127.0.0.1:$PT_WEBUI" --binary "$BIN/pierce-client" \
    > "$1" 2>&1 &
  PT_CLIENT_PID=$!
}

# --- allow_plain_token=true: auth=token 的旧客户端能上线 ---
pt_start_server true
for i in $(seq 1 80); do curl -sf "http://127.0.0.1:$PT_API/api/health" >/dev/null 2>&1 && break; sleep 0.1; done
PT_TOKEN=$(curl -s -X POST "http://127.0.0.1:$PT_API/api/auth/login" -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"admin123"}' | python3 -c 'import sys,json;print(json.load(sys.stdin)["token"])')
PT_JSON=$(curl -s -X POST "http://127.0.0.1:$PT_API/api/clients" -H "Authorization: Bearer $PT_TOKEN" \
  -H 'Content-Type: application/json' -d '{"name":"v1-compat"}')
PT_CID=$(python3 -c 'import sys,json;print(json.loads(sys.argv[1])["client"]["id"])' "$PT_JSON")
PTOK=$(python3 -c 'import sys,json;print(json.loads(sys.argv[1])["token"])' "$PT_JSON")
cat > "$PT/client.toml" <<EOF
server    = "127.0.0.1:$PT_TUN"
client_id = "$PT_CID"
token     = "$PTOK"
auth      = "token"
pool      = 2
pool_max  = 4
EOF
pt_start_client "$PT/client-on.log"
PT_ON=0
for i in $(seq 1 60); do
  sleep 0.2
  if curl -s "http://127.0.0.1:$PT_API/api/clients" -H "Authorization: Bearer $PT_TOKEN" | python3 -c '
import sys,json
for c in json.load(sys.stdin)["clients"]:
    if c.get("online"):
        sys.exit(0)
sys.exit(1)
'; then PT_ON=1; break; fi
done
if [ "$PT_ON" = "1" ]; then
  ok "allow_plain_token=true：auth=token 的 v1 客户端正常上线"
else
  bad "allow_plain_token=true 时 v1 客户端未上线: $(tail -c 300 "$PT/client-on.log" 2>/dev/null)"
fi
pt_stop_client
kill "$PT_PID" 2>/dev/null || true
for i in $(seq 1 50); do kill -0 "$PT_PID" 2>/dev/null || break; sleep 0.1; done
wait "$PT_PID" 2>/dev/null || true
pkill -f "pierce-server --control unix:$PT/data/control.sock" 2>/dev/null || true
# Wait for the tunnel port to be released so the next instance really owns it
# (otherwise the restarted server could still be the old data plane).
for i in $(seq 1 50); do
  if ! (exec 3<>/dev/tcp/127.0.0.1/$PT_TUN) 2>/dev/null; then break; fi
  sleep 0.1
done

# --- allow_plain_token=false: 同一个 token 客户端被拒（auth_failed） ---
pt_start_server false
for i in $(seq 1 80); do curl -sf "http://127.0.0.1:$PT_API/api/health" >/dev/null 2>&1 && break; sleep 0.1; done
pt_start_client "$PT/client-off.log"
PT_DENY=0
for i in $(seq 1 80); do
  sleep 0.2
  if grep -q 'auth_failed' "$PT/client-off.log" 2>/dev/null; then PT_DENY=1; break; fi
done
if [ "$PT_DENY" = "1" ]; then
  ok "allow_plain_token=false：v1 明文 token 被拒（客户端记录 auth_failed）"
else
  bad "allow_plain_token=false 未拒绝 v1 客户端: $(tail -c 300 "$PT/client-off.log" 2>/dev/null)"
fi
PT_STILL_ON=$(curl -s "http://127.0.0.1:$PT_API/api/clients" -H "Authorization: Bearer $PT_TOKEN" \
  | python3 -c 'import sys,json;print(sum(1 for c in json.load(sys.stdin)["clients"] if c.get("online")))')
if [ "$PT_STILL_ON" = "0" ]; then
  ok "allow_plain_token=false：控制台显示该客户端离线"
else
  bad "allow_plain_token=false 时客户端仍在线（$PT_STILL_ON）"
fi
pt_stop_client
kill "$PT_PID" 2>/dev/null || true
for i in $(seq 1 50); do kill -0 "$PT_PID" 2>/dev/null || break; sleep 0.1; done
wait "$PT_PID" 2>/dev/null || true
pkill -f "pierce-server --control unix:$PT/data/control.sock" 2>/dev/null || true
# Wait for the tunnel port to be released so the next instance really owns it
# (otherwise the restarted server could still be the old data plane).
for i in $(seq 1 50); do
  if ! (exec 3<>/dev/tcp/127.0.0.1/$PT_TUN) 2>/dev/null; then break; fi
  sleep 0.1
done

say "结果"
echo "  PASS=$PASS FAIL=$FAIL"
echo "  日志：$WORK/pierced.log  $WORK/client.log"
[ "$FAIL" -eq 0 ]
