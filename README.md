# Pierce

**一个公开端口跑网关，按域名 / SNI 把流量路由到内网多个服务，网页打开要快。**

服务端：Rust 数据面 `pierce-server` + Go 控制面 `pierced` + React 控制台 `pierce-console`；客户端：`pierce-client`（参考 frps / frpc，**服务端和客户端是两个独立程序、两个独立镜像、两个独立发布包**）。

---

## 特性

- **按域名分流的网关**：Ingress 开关 `ingress_enabled`（默认开）打开时自动占用 `ingress_http_listen`（默认 `0.0.0.0:80`，按 Host）与 `ingress_https_listen`（默认 `0.0.0.0:443`，按 SNI）做域名分流，把请求转发到对应客户端隧道；关闭后完全不占用这两个端口，可留给 `port` 模式。另有合并入口 `gateway_listen`（默认 `:8443`，同一端口同时接 HTTP/HTTPS，还能兼作隧道入口 ALPN `pierce/1`）。
- **四档隧道模式**：`port` 端口直达 / `tcp` SNI 透传 / `https` 终止后字节直通（默认）/ `http` L7 转发——按「要不要解析 HTTP」付费，默认不解析。
- **连接池零握手**：客户端启动即建满 `pool_target`(32) 条 work 连接；单隧道客户端是**绑定直连**（预拨内网，网关零帧 `splice` 直通），多隧道是**乐观 ATTACH**（不等确认就转发首包）。新连接 0 额外 RTT。
- **网页快**：直通路径双向 `splice(2)` 零拷贝、`TCP_NODELAY`/`TCP_QUICKACK`/`SO_REUSEPORT`/backlog ≥ 4096、TLS 1.3 会话复用、响应流式不整包缓冲、`mode=http` 有按隧道的 keep-alive 复用池（下个请求不重拨内网）。
- **管理面**：JWT 登录 + 改密码、客户端 / 隧道 / 证书 / **设置**（`GET/PUT /api/settings`）、SSE 2s 实时流量；**配置的唯一入口是控制台**，保存即写 SQLite 并 `apply` 热生效（不重启、不断在途连接）。
- **`mode=port` 端口直达**：独占 `bind_port` 做 1:1 映射（SSH / 数据库 / RDP / 裸 80、443），不嗅探不解析，最快路径；端口冲突只影响本隧道（`port_errors`）。

## 架构

```
公网侧（一台机器 / pierce-server 镜像：控制台 + 控制面 + 数据面）
  浏览器 ──:8443（SNI/Host 路由）──────┐
  client  ──:8443 + ALPN pierce/1 ────┤
  任意    ──:bind_port（mode=port）───┴──▶  pierce-server（Rust 数据面）
  client  ──:7000（明文隧道入口）─────┘         ▲
                                              │ TCP :7000 出站
  pierce-console ──REST/SSE──▶ pierced（Go，:8080）──unix NDJSON──▶ pierce-server
                  SQLite · JWT · 监督 pierce-server · 托管 web/dist

内网侧（每台内网机器只装 pierce-client，纯出站，不装 Go 控制面）
  pierce-client（Rust）──▶ 内网服务
```

## 四档模式

| mode | 入口 | 边缘做什么 | 内网侧 | 适用 |
|---|---|---|---|---|
| `https`（默认） | `:443`（或 `:8443`）+ SNI | 托管证书终止 TLS，随后**字节直通**（不解析 HTTP） | 明文 HTTP | 内网只有 HTTP、要对外 HTTPS |
| `http` | `:80` / `:443`（或 `:8443`）+ SNI/Host | 终止 TLS + **解析 HTTP**（h2/h1），补 `X-Forwarded-*`、按 `path_prefix` 路由 | HTTP/1.1（复用池） | 要 h2 / path 路由 / 转发头 |
| `tcp` | `:443`（或 `:8443`）+ SNI | **TLS 透传**（端到端加密，证书在内网） | 自带证书的 HTTPS / 任意 TLS | 内网自己能上 TLS |
| `port` | 独占 `bind_port` | accept 即搬字节，**不嗅探、不解析、不路由** | 任意 TCP 端口 | 端口 1:1 映射：SSH / DB / RDP / 裸 80、443 |

### 域名分流入口开关（Ingress）

- **开（默认 `ingress_enabled = true`）**：自动占用 `ingress_http_listen`（默认 `0.0.0.0:80`，按 Host）与 `ingress_https_listen`（默认 `0.0.0.0:443`，按 SNI），把请求按域名转发到对应客户端隧道；地址留空时按默认 80/443 下发。
- **关（`ingress_enabled = false`）**：完全不占用这两个端口（下发给数据面的地址为空），80/443 可给 `mode=port` 隧道；库里保存的地址保留，再打开即恢复。
- 绑定是尽力而为：若 80/443 被其他服务占用，不会阻断其它配置，控制台概览会显示绑定失败原因（`ingress.http/https.error`）。
- 入口端口（网关端口 + 开启时的 ingress 端口）保留，`mode=port` 申请会返回 `400 port_reserved`。

### 服务端自动更新（v1.4）

- `pierced` 启动即拉取 release 的 `manifest.json`（默认 `https://github.com/lamp3721/Pierce/releases/latest/download/manifest.json`），之后默认每小时检查一次；有新版时只下载并替换 `rust_bin` 指向的 `pierce-server`（校验 sha256，旧版保留为 `.bak`），重启并做健康检查，失败自动回滚到旧版本。
- 状态可在控制台 `GET /api/version` / SSE `version` 事件查看（`state=updated` 即自动更新成功，`rolled_back` 表示已回滚）。
- **关闭自动更新**：把 `pierced.toml` 里的 `update_url` 设为空字符串 `""`（或环境变量 `PIERCE_UPDATE_URL=""`）；相关参数：`update_interval_sec`（默认 3600，最小 60）、`update_timeout_sec`（默认 300）、`update_keep_backups`（默认 1）、`update_check_insecure`（默认 false）。
- Docker 部署可在仓库 Variables 配置 `DEPLOY_WEBHOOK`（Portainer stack webhook）；`main` 分支服务端镜像推送成功后会 POST 触发栈自动拉新镜像。

### 服务端下发客户端更新（v1.5）

除客户端自己按清单定时自检外，控制台可以**主动下发**：客户端页每行「更新」按钮（或页头「全部更新」）→ `pierced` 取版本清单里的 client 包（版本 + url + sha256 + 大小）→ 存成指令随 `apply` 的 `clients[].update` 经 `CONFIG` 帧下发 → 客户端**立即**走下载 → 校验 sha256 → 原子替换 → 重启 → 5s 存活判定 → 失败回滚，并通过 `STATS.update` 回报 `updating/updated/failed`。

- 接口：`POST /api/clients/{id}/update`、`POST /api/clients/update`（缺省全部在线）、`DELETE /api/clients/{id}/update`（取消未开始的指令）。
- 下发优先、自检兜底；离线客户端先存指令，上线后 apply 即生效；超 15 分钟未完成记 `timeout`。
- 下发失败**不**记 `skipped_version`（该跳过只用于自检防重启风暴），可人工重复触发。

---

## 快速开始

```bash
make          # 等同于 make help，列出全部目标
make check    # 统一质量门：Go(gofmt/build/vet/test) → Rust(fmt/clippy -D warnings/test) → Web(tsc/build)
make fmt      # 自动格式化 gofmt -w . + cargo fmt（不碰 web）
make build    # 构建 Rust 数据面 + Go 控制面 + 前端产物
make e2e      # 起全栈跑端到端验收（四档模式 + 热生效 + 端口冲突），退出码 0 = 全过
make dev      # 开发模式：起 pierced（:8080）+ 前端 vite（:5173，代理 /api）
```

`make check` 串行、失败即停，每阶段打印一行标题与耗时，最后打印总耗时；本地与 CI（`.github/workflows/ci.yml`）跑的是同一套命令，只在 Makefile 维护一份。

等价的原始命令（没装 `make` 时）：

```bash
# 1) 构建
cd web && npm ci && npm run build && cd ..
cd rust && cargo build --release && cd ..          # → rust/target/release/pierce-server + pierce-client
cd go && go build -o ../bin/pierced ./cmd/pierced && cd ..

# 2) 起控制面（在 go/ 下执行，配置里的相对路径以它为基准）
cd go && ../bin/pierced --config pierced.toml      # 控制台 http://127.0.0.1:8080，admin / admin123
#    打开浏览器进控制台，在「设置 / 隧道 / 客户端 / 证书」里点点点配完即可——不用手改 TOML

# 3) 起客户端：没有配置文件也能启动，打开 http://127.0.0.1:8081 在 WebUI 里填服务器 / 客户端 ID / Token
#    （ID 和 token 在控制台「客户端」页新建后得到）；保存即写入 client.toml 并热生效
./rust/target/release/pierce-client --config client.toml

# 4) 端到端验收（自动起全栈、跑完清理）
bash scripts/e2e.sh
```

开发前端：`cd web && npm run dev`（`/api` 已代理到 `http://localhost:8080`）。

## 部署

### Docker（推荐，两个镜像）

| 镜像 | 内容 | 装在哪 |
|---|---|---|
| `ghcr.io/lamp3721/pierce-server:latest` | `pierced`（控制面）+ `pierce-server`（数据面）+ 控制台静态产物 | 公网服务器 |
| `ghcr.io/lamp3721/pierce-client:latest` | 只有 `pierce-client` 一个二进制 + 本地配置 WebUI | 内网机器（可选，也可以直接跑二进制） |

```bash
# 服务端
docker run -d --name pierce-server \
  -p 80:80 -p 443:443 -p 8080:8080 -p 8443:8443 -p 7000:7000 \
  -v /opt/pierce-server/data:/data \
  -e PIERCE_ADMIN_PASSWORD=change-me \
  ghcr.io/lamp3721/pierce-server:latest
# 或：docker compose up -d   （见 docker-compose.yml）

# 客户端：不需要预先准备配置文件，直接起，然后打开 http://<host>:8081 在 WebUI 里配置
docker run -d --name pierce-client \
  -p 8081:8081 \
  -v /opt/pierce-client:/etc/pierce \
  ghcr.io/lamp3721/pierce-client:latest
# 或：docker compose --profile client up -d pierce-client

# 本地构建（Dockerfile.server / Dockerfile.client 各自多阶段构建）
docker build -f Dockerfile.server -t pierce-server:local .
docker build -f Dockerfile.client -t pierce-client:local .
```

> Portainer 里没有 shell 的 `$PWD`，请把 `-v` 左边写成宿主机绝对路径（如 `/opt/pierce-server/data:/data`、`/opt/pierce-client:/etc/pierce`），或改用命名卷。

服务端镜像里：`/usr/local/bin/pierced`、`/usr/local/bin/pierce-server`、`/app/web`（控制台产物），配置 `/etc/pierce/pierced.toml`，数据卷 `/data`。
端口：`80` + `443` 域名分流入口 / `8443` 合并网关 / `8080` 控制台 / `7000` 客户端接入 / 客户端 `8081` 本地配置 WebUI；`mode=port` 的独占端口按需再映射（如 `-p 2222:2222`）。

### 二进制发布版（两个包）

打 `v*` 标签自动出两个包 + `SHA256SUMS.txt`（**目前只发 amd64**）：

| 包 | 内含 | 给谁 |
|---|---|---|
| `pierce-server-<version>-x86_64-unknown-linux-gnu.tar.gz` | `pierced`、`pierce-server`、`web/`、`pierced.toml.example`、`README.md` | 公网服务器 |
| `pierce-client-<version>-x86_64-unknown-linux-gnu.tar.gz` | `pierce-client`、`client.toml.example`、`README.md` | 内网机器 |

```bash
# 服务端
tar xzf pierce-server-v1.1.0-x86_64-unknown-linux-gnu.tar.gz && cd pierce-server-v1.1.0-x86_64-unknown-linux-gnu
./pierced --config pierced.toml.example       # 控制台 http://127.0.0.1:8080

# 客户端（内网机器）：无配置也能起，浏览器打开 http://<host>:8081 配置，保存即生成 client.toml 并热生效
tar xzf pierce-client-v1.1.0-x86_64-unknown-linux-gnu.tar.gz && cd pierce-client-v1.1.0-x86_64-unknown-linux-gnu
./pierce-client --config client.toml          # 默认 WebUI 监听 0.0.0.0:8081（--webui-listen 可改）
```

### 工作流

| 工作流 | 触发 | 做什么 |
|---|---|---|
| `.github/workflows/ci.yml` | push main / PR | 只调 `make check`：Go（gofmt + build + vet + test）、Rust（fmt --check + clippy -D warnings + test）、Web（tsc + build），与本地完全同一套命令 |
| `.github/workflows/docker.yml` | push main / tag / 改到相关路径 | 构建并推两个镜像：`ghcr.io/lamp3721/pierce-server`、`ghcr.io/lamp3721/pierce-client`（`latest`、`main`、`sha-xxxx`、版本 tag） |
| `.github/workflows/release.yml` | 推 `v*` 标签 | 编译 `pierce-server` / `pierce-client` / `pierced`，打服务端包 + 客户端包 + SHA256SUMS |

## 最小配置

**`pierced.toml` 只留启动最小项**（控制面；字段也支持 `PIERCE_*` 环境变量）：

> **不传 `--config` 也能启动**：首次启动会在默认路径（`./pierced.toml`，或 `PIERCE_CONFIG` 指定的路径）自动生成一份带中文注释的默认配置，内容与 `Default()` 叠加 `PIERCE_*` 后的值一致。**已存在的文件永远不会被覆盖**（Docker 镜像里的 `/etc/pierce/pierced.toml` 也保持不变），生成后可直接编辑或用控制台设置。

```toml
listen          = "0.0.0.0:8080"   # 控制台 + REST API
data_dir        = "./data"          # SQLite、证书、控制口 socket
rust_bin        = "../rust/target/release/pierce-server"
web_dir         = "../web/dist"
admin_user      = "admin"           # 仅首次启动写入 SQLite（bcrypt）；改密码走 POST /api/auth/password
admin_password  = "admin123"
```

> **配置的唯一入口是服务端控制台**：客户端本地只填「连哪个服务端 + 身份」（`server` / `client_id` / `token`）；连上之后隧道、连接池等全部在服务端控制台操作，通过 `CONFIG` 帧下发到客户端热生效并自动写回客户端本地的 `client.toml`——客户端连上之后就不用再管了。启动后打开 `http://127.0.0.1:8080`，在「**设置**」里改 `ingress_enabled` / `ingress_http_listen` / `ingress_https_listen` / `gateway_listen` / `tunnel_listen` / `pool_target` / `pool_low` / `pool_max` / `http_idle_per_tunnel` / `port_range` / `heartbeat_sec`（`PUT /api/settings`，写 SQLite 后立刻 `apply` 热生效）；在「隧道 / 客户端 / 证书」页管理对应资源。
> `pierced.toml` 里的同名运行字段（`gateway_listen`、`pool_*` 等）只作为**首次启动的默认值**（settings 表为空时采用），不必手改；也可用 REST 等价操作：`GET/PUT /api/settings`、`POST /api/auth/password`。

`client.toml`（服务端 `CONFIG` 帧优先，这里只是兜底）：

```toml
server    = "127.0.0.1:7000"   # 也可填 "<网关>:8443" + tls = true 走 ALPN pierce/1
client_id = "home"
token     = "…"                 # 控制台创建客户端时只显示一次
tls       = false               # true：TLS 连服务端并声明 ALPN pierce/1
# ca_file = "/path/ca.pem"      # 可选：校验服务端证书（缺省不校验，适配自签）
pool      = 32
pool_max  = 128
[[tunnels]]
name  = "web1"
mode  = "https"                 # http | https | tcp | port
local = "127.0.0.1:8080"
```

隧道（控制台表单等价；REST 如下，全部都要 `Authorization: Bearer <jwt>`）：

```bash
TOKEN=$(curl -s -X POST http://127.0.0.1:8080/api/auth/login \
  -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"admin123"}' \
  | python3 -c 'import sys,json;print(json.load(sys.stdin)["token"])')

# 1) 建客户端，拿一次性 token
curl -s -X POST http://127.0.0.1:8080/api/clients -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' -d '{"name":"home"}'

# 2) 建隧道（mode 缺省 https；port 模式必须带 bind_port）
curl -s -X POST http://127.0.0.1:8080/api/tunnels -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' -d '{
    "name":"web1","client_id":"home","mode":"https",
    "domains":["app.example.com"],"path_prefix":"/",
    "local":"127.0.0.1:8080","enabled":true}'

curl -s -X POST http://127.0.0.1:8080/api/tunnels -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' -d '{
    "name":"nas-ssh","client_id":"home","mode":"port","bind_port":2222,
    "local":"127.0.0.1:22","enabled":true}'
```

# 3) 改运行参数（等价于控制台「设置」页；保存即写 SQLite 并 apply 热生效）
curl -s -X PUT http://127.0.0.1:8080/api/settings -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' -d '{"pool_target":64,"port_range":"10000-20000"}'

# 4) 改管理员密码
curl -s -X POST http://127.0.0.1:8080/api/auth/password -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' -d '{"old_password":"admin123","new_password":"…"}'

证书：`POST /api/certs {domain, cert_pem, key_pem}`（`mode=https`/`http` 用托管证书；`mode=tcp` 证书留在内网）。没配 `default_cert` 时服务端启动自动生成自签证书，可直接支撑同端口 `pierce/1` 入口。

## 目录与文档

```
rust/      pierce-server / pierce-client：数据面两个独立二进制（pool 连接池、四档模式、控制口）
go/        pierced：控制面（REST+JWT、SQLite、监督 pierce-server、托管 web/dist）
web/       pierce-console：React + Vite + TS 控制台
scripts/   e2e.sh（端到端验收）· bench.sh（数据面基线/优化测量，基线见 docs/spec.md §12）
deploy/    pierced.toml.example · client.toml.example · pierced.docker.toml
构建/发布  Dockerfile.server · Dockerfile.client · docker-compose.yml · .github/workflows/{ci,docker,release}.yml
docs/      contracts.md · spec.md · design.md · protocol.md · frp-analysis.md · e2e.md · shots/
reference/ frp 上游源码（只读参考，不入库）
```

| 文档 | 一句话 |
|---|---|
| `docs/contracts.md` | 接口契约：线协议帧表、pool 生命周期、网关路由、控制口、REST（含 `/api/settings`、`/api/auth/password`）、配置字段（**字段以它为准**） |
| `docs/spec.md` | 需求 → 指标 → 验收：R1–R7、ADR（D1–D8）、P1–P11、v1.1 交付清单（需求与验收的唯一口径） |
| `docs/design.md` | 设计取舍：四档模式、为什么边缘不解析 HTTP、数据面 `open(tunnel)->Conn`、一个 Pool 三态、为什么不做 mux、快路径清单、路线图 |
| `docs/protocol.md` | 线协议细化：帧语义、握手/附着时序、池生命周期、超时、重连退避、错误码、SNI/ALPN/转发头规则 |
| `docs/frp-analysis.md` | frp 源码对照：control/work 连接模型、yamux、vhost、加密，以及 frp 机制 → Pierce 的取舍 |
| `docs/e2e.md` | 端到端验收记录：12 项用例（四档模式/热生效/端口冲突/控制台）、P1–P11 实测与未达项 |
| `docs/shots/` | 控制台截图：登录 / 概览 / 隧道 / 客户端 / 证书（`01-login.png` … `05-certs.png`） |

## 已知限制与路线图

- **不做 mux**：v1.1 删掉了「一条 TCP 多路复用」（队头阻塞、饿死小请求、无法 `splice`）；并发靠多条连接 + 预热池。要多流就换传输层，见下。
- **传输层**：目前只有 TCP。**QUIC（quinn）** 在路线图——原生多流、0-RTT、连接迁移，但国内 UDP 常被限速，需先做可达性探测。
- **加密性能**：TLS 1.3 + session tickets 已有；**kTLS** 未做，所以 `mode=https`/`http` 的加密连接还不能 `splice` 零拷贝（`mode=port`/`tcp` 直通已 `splice`）。
- **证书**：手动上传 + 自签兜底；**ACME 自动签发/续期**（TLS-ALPN-01 与 `pierce/1` 的 ALPN 优先级要定）在路线图。
- **P2P 打洞**（类 frp xtcp）不在 v1 范围；`ConnFactory` 抽象已留插槽。
- 其他待办：`io_uring`（先量后改）、池大小自适应、`mode=http` 的 gzip/brotli。
- 内存/CPU 指标（P5/P6）与 `mode=port` 吞吐（P11）实测见 `docs/e2e.md`，未达项都在那里标了。
