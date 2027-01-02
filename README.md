# Pierce

**一个公开端口跑网关，按域名 / SNI 把流量路由到内网多个服务，网页打开要快。**

服务端：Rust 数据面 `pierce-server` + Go 控制面 `pierced` + React 控制台 `pierce-console`；客户端：`pierce-client`（参考 frps / frpc，**服务端和客户端是两个独立程序、两个独立镜像、两个独立发布包**）。

---

## 特性

- **两类入口，各管一件事**：`tunnel_listen`（默认 `0.0.0.0:5000`）只给 Pierce 客户端接入；`public_listen`（默认 `0.0.0.0:80` 与 `0.0.0.0:443`）只给浏览器/公网访问，每个端口同时接 HTTP 与 HTTPS（按连接首字节嗅探），再按 Host/SNI 把请求转发到对应站点。`public_listen` 可以留空 `[]`（纯隧道服务器）。
- **两类隧道**：**域名站点**（`kind=site`，一条记录同时管明文与 TLS 两个入口块）+ **端口映射**（`kind=port`）。入口不再是写死的 80/443：每块从 `public_listen` 里选端口；出站协议由块里的 `backend` 决定——明文原样转发、`backend=tls` 重新加密到内网、TLS 入口 `plain` 终止 / `tls` 直通，正好是「入口是否加密 × 内网是否加密」的 2×2。
- **连接池零握手**：客户端启动即建满 `pool_target`(32) 条 work 连接；单隧道客户端是**绑定直连**（预拨内网，网关零帧 `splice` 直通），多隧道是**乐观 ATTACH**（不等确认就转发首包）。新连接 0 额外 RTT。
- **网页快**：直通路径双向 `splice(2)` 零拷贝、`TCP_NODELAY`/`TCP_QUICKACK`/`SO_REUSEPORT`/backlog ≥ 4096、TLS 1.3 会话复用、响应流式不整包缓冲；站点配了 `http.paths` 做 L7 时有按隧道的 keep-alive 复用池（下个请求不重拨内网）。
- **管理面**：JWT 登录 + 改密码、客户端 / 隧道 / 证书 / **设置**（`GET/PUT /api/settings`）、SSE 2s 实时流量；**配置的唯一入口是控制台**，保存即写 SQLite 并 `apply` 热生效（不重启、不断在途连接）。
- **端口映射**：独占 `bind_port` 做 1:1 映射（`bind_port` / `proto=tcp|udp` / `upstream`，SSH / 数据库 / RDP / 裸 80、443），不嗅探不解析，最快路径；端口冲突只影响本隧道（`port_errors`）。

## 架构

```
公网侧（一台机器 / pierce-server 镜像：控制台 + 控制面 + 数据面）
  浏览器 ──:80/:443（Host/SNI 路由）───┐
  client  ──:5000（tunnel_listen）─────┤
  任意    ──:bind_port（端口映射）─────┴──▶  pierce-server（Rust 数据面）
                                      │         ▲
                                      │         │ TCP :5000 出站
  pierce-console ──REST/SSE──▶ pierced（Go，:8080）──unix NDJSON──▶ pierce-server
                  SQLite · JWT · 监督 pierce-server · 托管 web/dist

内网侧（每台内网机器只装 pierce-client，纯出站，不装 Go 控制面）
  pierce-client（Rust）──▶ 内网服务
```

## 站点与端口映射

v3 只有两类隧道（`kind`），不再选「边缘模式」——边缘行为由「公网入口协议 × 内网协议」推导：

- **域名站点 `kind=site`**：一条记录同时管 80 与 443，按域名（SNI / Host）路由。两个入口块都可选：
  - `http` 块 = **明文入口**：`upstream` 指内网目标；`backend=plain`（默认）原样转发 / 有 `paths[]` 时 L7 解析；`backend=tls` 则在边缘重新发起 TLS（`tls_verify` 默认校验、`tls_sni` 可覆盖）。`ports` 从 `public_listen` 里选，空 = 全部入口端口。
  - `https` 块 = **TLS 入口**：`backend=plain` 用该域名的托管证书在边缘终止后转明文；`backend=tls` 直接 SNI 直通，证书留在内网。`ports` 从 `public_listen` 里选，空 = 全部入口端口。
  - 该域名只有 `http` 块时，TLS 流量仍可用托管证书（没有则 `default_cert`）终止后按 `Host` 落到 `http` 块（v3.0 行为）。
- **端口映射 `kind=port`**：独占 `bind_port`，accept 即搬字节（不嗅探、不解析、不路由）；`proto=tcp|udp`，`upstream` 是内网拨号目标（`host:port` 或 `unix:/path`）。

例：`nas.example.com` 一条站点同时搞定 80 与 443：

```json
{"kind":"site","name":"nas","client_id":"home","domains":["nas.example.com"],
 "http":{"upstream":"127.0.0.1:80"},
 "https":{"upstream":"127.0.0.1:443","backend":"tls"}}
```

公网 80 的明文请求转发到内网 80；443 直接透传到内网 443（TLS 在内网终止）。v2 要建 `https` + `tcp` 两条记录才能表达同一件事，v3 不需要。

> **v3.0 是破坏性变更**：v2 的 `mode` / `local` / `path_prefix` 平铺字段不再接受（`POST/PUT /api/tunnels` 返回 400 并指向 `docs/spec-v3.md`）。已有数据库**启动时自动迁移**：`mode=https`/`http` → 站点（http + https/plain）、`mode=tcp` → 站点（https/tls）、`mode=port` → 端口映射；同域 `https` + `tcp` 两条会合并成一条站点，每条迁移都写日志（按 `settings.schema_version` 只跑一次）。

### 公网入口（Ingress）

- **`public_listen`** 是唯一的公网入口列表：默认 `0.0.0.0:80` 与 `0.0.0.0:443`，按 Host/SNI 把请求转发到对应站点；每个端口同时接 HTTP 与 HTTPS（按首字节判定），端口可改可加。
- 把某个地址从列表里删掉就停止监听（热生效）；整个列表留空 = 纯隧道服务器，80/443 可给端口映射。
- 绑定是尽力而为：若 80/443 被其他服务占用，不会阻断其它配置，控制台概览会显示绑定失败原因（`server.entry[].error`）。
- 入口端口（控制台 `listen` + `tunnel_listen` / `public_listen` 的全部地址）保留，端口映射申请会返回 `400 port_reserved`。

### 自动更新（v1.4 / v1.5）

- **双版本号**：服务端版本 = 发布 tag（`v*`，驱动 `pierce-server` 自更新）；客户端版本 = `go/internal/version.ClientVersion`（只有客户端代码变化才 bump，驱动客户端下发指令）。清单为 **schema 2**（`server_version` / `client_version`；解析端兼容 schema 1 仅 `version` 与 schema 1 双字段，便于回滚/读旧清单），两条升级路径各看自己的字段；`/api/version` 的 `current_version` 是服务端版本，`latest_client_version` 是当前可下发的客户端版本。
- **服务端**：`pierce-server-init` 常驻启动器拉起 `pierced`（**生命绑定**：主体退出码 76 → 启动器立即重启；其它退出码含崩溃 → 启动器同码跟退，由 systemd/docker 重拉，启动器自身无崩溃计数/退避），`pierced` 定时检查更新，**优先用 `update_dir` 里的 `pierce-server-<版本>-<target>.tar.gz`（直接读磁盘，离线可用）**，没有才拉 release 的 `manifest.json`；有新版时先替换 `pierce-server`（sha256 校验、保留 `.bak`、重启失败自动回滚），再原子替换同目录的 `pierced`（备份 `pierced.bak-<旧版本>`）并退出码 76 交给 `pierce-server-init` 立即重启；启动器只在“因 76 重启”这条路径上轮询 `/api/health`，新控制面不健康会自动还原 `.bak` 并写 `rolled_back` 标记，健康则记 `updated` 并清理多余备份。目录只读（如只读挂载）时只更新 `pierce-server`，`note` 提示控制面需重建镜像/手动替换。远程下载支持 `Range` 断点续传 + 3 次重试。
- **客户端**：服务端可经 `CONFIG.update` 主动下发客户端更新（客户端页「更新」/「全部更新」），客户端下载 → 校验 sha256 → 原子替换 → 重启存活判定 → 失败回滚，并用 `STATS.update` 回报状态；客户端自检定时兜底。
  传输口径：**清单必须 `https://`**（`update_url` 是信任根）；**发布包可走 `http://` 或 `https://`**——自托管时 `<update_base_url>/update/<包名>` 常是 HTTP（控制台本身也多为 HTTP），客户端同样能下载。放宽 scheme 不降级完整性：下载后仍强制校验清单/指令里的 `sha256`，失败不替换。
- 完整配置项（`update_*`）、接口、状态机与失败语义以 **`docs/contracts.md` §7** 为准（本文不重复）。

#### 自托管更新包（不依赖 GitHub）

release 的服务端包解压后 `update/` 里**已经带了当前 `client_version` 的客户端包**（`pierce-client-<client_version>-<target>.tar.gz`；服务端版本与客户端版本可以不同），直接 `./pierce-server-init` 就能把客户端更新从本机提供，控制台直接点「更新」即可，完全不碰 GitHub。也可以自己往 `update_dir`（默认 `./update`，相对配置目录）里补包，`pierced` 就自己对外提供清单与文件，境内客户端从本机拉：

```bash
cp pierce-client-v2.2.1-x86_64-unknown-linux-gnu.tar.gz update/   # 发布包已自带，可替换为新版本
curl -s http://127.0.0.1:8080/update/manifest.json | head -c 300   # 实时生成，不落盘
```

- 下发客户端更新时**优先用本地包**（url = `<base>/update/<name>`，sha256/大小本地算），本地没有该 target 才回落 `update_url`；`update_url = ""` 即纯本地。
- `update_base_url` 留空按请求 Host 推导；**客户端在别的机器时请把它设成客户端可达的公网地址**（如 `http://<公网IP或域名>:8080`）并放行该端口。若推导/配置出的是回环地址（`127.0.0.1` / `localhost` / `0.0.0.0` / `::1`），清单与客户端下发会直接返回 409 `update_base_unreachable`，而不是下发一个客户端永远连不上的地址。
- **服务端也能离线自更新（含控制面）**：把新版服务端包原样放进 `update/`（例如 `cp pierce-server-v2.4.0-x86_64-unknown-linux-gnu.tar.gz update/`），`pierced` 会直接从磁盘读取并同时替换 `pierce-server` 与同目录的 `pierced`（`/api/version` 的 `check_url` 显示为 `local:<update_dir>`），全程不联网；`pierced` 换盘后以退出码 76 退出，常驻启动器 `pierce-server-init` 立即重启并做健康检查，失败自动回滚到 `pierced.bak-<旧版本>` 并把 `/api/version` 记为 `rolled_back` + `last_error`。
- **启动链路与一次性迁移**：服务端进程链是 `pierce-server-init → pierced → pierce-server`；`pierced` 只能作为 `pierce-server-init` 的子进程运行。启动器是**生命绑定**的：只负责在 `pierced` 退出码 76（二进制已换好）时立即重启，其它任何退出码都原样跟退，崩溃重拉交给 systemd/docker（`deploy/pierce.service` 的 `Restart=on-failure`）。已有部署把启动命令从 `./pierced --config ...` 改成 `./pierce-server-init --config ...`（容器镜像 ENTRYPOINT 已是 `pierce-server-init`），只需迁移这一次；之后 `pierced` 与 `pierce-server` 都由启动器自动升级/重启/回滚。

### 日志页

控制面与数据面日志收口进同一个环形缓冲（默认最近 2000 行），控制台「日志」页读它：

- `GET /api/logs?limit=&level=&since=`（受保护）→ `{lines:[{ts,level,source,msg}]}`，正序；`level` 是下限过滤（`warn` 只出 warn/error），`since` 是 Unix 秒。
- `GET /api/logs/follow`（受保护）→ SSE `event: log`，先回放最近 200 行再实时推。
- `source` 区分 `pierced`（控制面）与 `rust.stdout` / `rust.stderr`（数据面子进程），排查「数据面起不来」直接看日志页即可。

---

## 快速开始

```bash
make          # 等同于 make help，列出全部目标
make check    # 统一质量门：Go(gofmt/build/vet/test) → Rust(fmt/clippy -D warnings/test) → Web(tsc/build)
make fmt      # 自动格式化 gofmt -w . + cargo fmt（不碰 web）
make build    # 构建 Rust 数据面 + Go 控制面 + 前端产物
make e2e      # 构建后起全栈跑端到端验收（scripts/e2e.sh），退出码 0 = 全过
make bench    # 数据面基线测量（scripts/bench.sh，结果写 tmp-bench/）
make dev      # 开发模式：起 pierced（:8080）+ 前端 vite（:5173，代理 /api）
make clean    # 清理 bin/ 与 tmp-e2e/
```

`make check` 串行、失败即停，每阶段打印一行标题与耗时，最后打印总耗时；本地与 CI（`.github/workflows/ci.yml`）跑的是同一套命令，只在 Makefile 维护一份。

等价的原始命令（没装 `make` 时）：

```bash
# 1) 构建
cd web && npm ci && npm run build && cd ..
cd rust && cargo build --release && cd ..          # → rust/target/release/pierce-server + pierce-client
cd go && go build -o ../bin/pierced ./cmd/pierced && go build -o ../bin/pierce-server-init ./cmd/pierce-server-init && cd ..

# 2) 起控制面（常驻启动器 pierce-server-init 拉起 pierced；旧部署把 ../bin/pierced 换成 ../bin/pierce-server-init 即可）
cd go && ../bin/pierce-server-init --config pierced.toml # 控制台 http://127.0.0.1:8080，admin / admin123
#    打开浏览器进控制台，在「设置 / 隧道 / 客户端 / 证书」里点点点配完即可——不用手改 TOML

# 3) 起客户端：没有配置文件也能启动，打开 http://127.0.0.1:8081 在 WebUI 里填服务器 / 客户端 ID / Token
#    （ID 和 token 在控制台「客户端」页新建后得到）；保存即写入 client.toml 并热生效
#    WebUI 默认只监听 127.0.0.1；要从别的机器配置用 SSH 隧道，或显式加 --webui-listen 0.0.0.0:8081
#    默认 client.toml 放在 pierce-client 可执行文件同目录（与当前工作目录无关）
cd rust && cargo build --release --bin pierce-client-init && cd ..   # 常驻启动器 + pierce-client
./rust/target/release/pierce-client-init

# 4) 端到端验收（自动起全栈、跑完清理）
bash scripts/e2e.sh
```

开发前端：`cd web && npm run dev`（`/api` 已代理到 `http://localhost:8080`）。

## 部署

### Docker（推荐，两个镜像）

| 镜像 | 内容 | 装在哪 |
|---|---|---|
| `ghcr.io/lamp3721/pierce-server:latest` | `pierced`（控制面）+ `pierce-server`（数据面）+ 控制台静态产物 | 公网服务器 |
| `ghcr.io/lamp3721/pierce-client:latest` | `pierce-client` + 常驻启动器 `pierce-client-init` + 本地配置 WebUI | 内网机器（可选，也可以直接跑二进制） |

```bash
# 服务端
docker run -d --name pierce-server \
  -p 80:80 -p 443:443 -p 8080:8080 -p 5000:5000 \
  -v /opt/pierce-server/data:/data \
  -e PIERCE_ADMIN_PASSWORD=change-me \
  ghcr.io/lamp3721/pierce-server:latest
# 或：docker compose up -d   （见 docker-compose.yml）

# 客户端：不需要预先准备配置文件，直接起，然后打开 http://127.0.0.1:8081 在 WebUI 里配置
# （镜像内 CMD 监听 0.0.0.0:8081，但 compose/run 只把端口绑到宿主回环；远程配置用 SSH 隧道，
#   确需局域网访问再自己改成 -p 0.0.0.0:8081:8081，风险自担）
docker run -d --name pierce-client \
  -p 127.0.0.1:8081:8081 \
  -v /opt/pierce-client:/etc/pierce \
  ghcr.io/lamp3721/pierce-client:latest
# 或：docker compose --profile client up -d pierce-client

# 本地构建（Dockerfile.server / Dockerfile.client 各自多阶段构建）
docker build -f Dockerfile.server -t pierce-server:local .
docker build -f Dockerfile.client -t pierce-client:local .
```

> Portainer 里没有 shell 的 `$PWD`，请把 `-v` 左边写成宿主机绝对路径（如 `/opt/pierce-server/data:/data`、`/opt/pierce-client:/etc/pierce`），或改用命名卷。

服务端镜像里：`/usr/local/bin/pierce-server-init`（ENTRYPOINT，拉起并守护 `pierced`）、`/usr/local/bin/pierced`、`/usr/local/bin/pierce-server`、`/app/web`（控制台产物），配置 `/etc/pierce/pierced.toml`，数据卷 `/data`。
端口：`80` + `443` 公网入口（`public_listen`）/ `5000` 客户端接入（tunnel_listen）/ `8080` 控制台 / 客户端 `8081` 本地配置 WebUI（默认只监听 `127.0.0.1`，容器镜像显式 `0.0.0.0`）；端口映射的独占端口按需再映射（如 `-p 2222:2222`）。

### 二进制发布版（两个包）

打 `v*` 标签自动出两个包 + `SHA256SUMS.txt`（**linux amd64 + arm64**）：

| 包 | 内含 | 给谁 |
|---|---|---|
| `pierce-server-<version>-{x86_64,aarch64}-unknown-linux-gnu.tar.gz` | `pierce-server-init`、`pierced`、`pierce-server`、`web/`、`pierced.toml.example`、`README.md` | 公网服务器 |
| `pierce-client-<version>-{x86_64,aarch64}-unknown-linux-gnu.tar.gz` | `pierce-client-init`、`pierce-client`、`client.toml.example`、`README.md` | 内网机器 |

```bash
# 服务端（常驻启动器 pierce-server-init 拉起 pierced；旧部署把 ./pierced 换成 ./pierce-server-init 迁移一次）
tar xzf pierce-server-v1.1.0-x86_64-unknown-linux-gnu.tar.gz && cd pierce-server-v1.1.0-x86_64-unknown-linux-gnu
./pierce-server-init --config pierced.toml.example   # 控制台 http://127.0.0.1:8080

# 客户端（内网机器）：无配置也能起，浏览器打开 http://127.0.0.1:8081 配置（远程用 SSH 隧道），保存即生成 client.toml 并热生效
# 默认 client.toml 生成在 pierce-client 同目录（解压目录内），与当前工作目录无关
tar xzf pierce-client-v1.1.0-x86_64-unknown-linux-gnu.tar.gz && cd pierce-client-v1.1.0-x86_64-unknown-linux-gnu
./pierce-client-init                          # 启动器 → pierce-client；默认 WebUI 监听 127.0.0.1:8081
# 从别的机器配置：ssh -L 8081:127.0.0.1:8081 user@host，或显式 --webui-listen 0.0.0.0:8081
# 一次性迁移：旧的 ./pierce-client 直接启动方式改成 ./pierce-client-init（同目录自动找 pierce-client）。
# 启动链路 pierce-client-init → pierce-client：客户端自更新时替换二进制、写<config 目录>/client_update.json
# 的 pending 标记并退出码 76；启动器立即重启新客户端并轮询 /api/status（250ms、30s），健康则记 healthy、
# 清理旧 .bak；不健康则还原 pierce-client.bak0（marker 记 rolled_back）再起旧客户端。客户端退出其它任何码
# 时启动器以相同码退出（不重拉、不退避），整个单元交给 systemd Restart= / docker restart: 决定。
# systemd 示例见 deploy/pierce-client.service（ExecStart 指向 pierce-client-init，KillMode=mixed）。
```

### 工作流

| 工作流 | 触发 | 做什么 |
|---|---|---|
| `.github/workflows/ci.yml` | push main / PR | 只调 `make check`：Go（gofmt + build + vet + test）、Rust（fmt --check + clippy -D warnings + test）、Web（tsc + build），与本地完全同一套命令 |
| `.github/workflows/docker.yml` | push main / tag / 改到相关路径 | 构建并推两个镜像：`ghcr.io/lamp3721/pierce-server`、`ghcr.io/lamp3721/pierce-client`（`latest`、`main`、`sha-xxxx`、版本 tag） |
| `.github/workflows/release.yml` | 推 `v*` 标签 | 编译 `pierce-server` / `pierce-client` / `pierced` / `pierce-server-init`，打服务端包 + 客户端包 + SHA256SUMS |

## 最小配置

**`pierced.toml` 只留启动最小项**（控制面；字段也支持 `PIERCE_*` 环境变量）：

> **不传 `--config` 也能启动**：首次启动会在默认路径（`./pierced.toml`，或 `PIERCE_CONFIG` 指定的路径）自动生成一份带中文注释的默认配置，内容与 `Default()` 叠加 `PIERCE_*` 后的值一致。**已存在的文件永远不会被覆盖**（Docker 镜像里的 `/etc/pierce/pierced.toml` 也保持不变），生成后可直接编辑或用控制台设置。

```toml
listen          = "0.0.0.0:8080"   # 控制台 + REST API
data_dir        = "./data"          # SQLite、证书、控制口 socket
rust_bin        = "./pierce-server"  # 相对路径按 pierced 所在目录解析，不是当前工作目录
web_dir         = "./web"
admin_user      = "admin"           # 仅首次启动写入 SQLite（bcrypt）；改密码走 POST /api/auth/password
admin_password  = "admin123"

# 公网入口：同一端口 http/https 都接（按首字节判定）
public_listen = ["0.0.0.0:80", "0.0.0.0:443"]

# 是否继续接受 v1 明文 token HELLO（旧客户端兼容，默认 true）；
# 全部客户端升级到 HMAC 挑战应答后可设为 false，旧客户端（auth=token）将无法上线。
allow_plain_token = true

# 更新配置（专用 [update] 表；旧平铺 update_* 键仍向后兼容，[update] 优先）
[update]
url               = "https://github.com/lamp3721/Pierce/releases/latest/download/manifest.json"
dir               = "./update"
base_url          = ""
interval_sec      = 3600
timeout_sec       = 300
stall_timeout_sec = 60
keep_backups      = 1
insecure          = false
```

> **发布包自包含，路径与 cwd 无关**：不传 `--config` 时配置写到 `<pierced 所在目录>/pierced.toml`；配置里的 `data_dir` / `web_dir` / `rust_bin` 相对路径都按**配置文件所在目录**解析（默认 `./data`、`./web`、`./pierce-server`），所以解压到任意目录、在里面或从任何 cwd 启动，配置/数据/web/数据面二进制都留在解压目录内。绝对路径原样使用；`rust_bin` 写了绝对路径但不存在时，只会去 `pierced` 同目录找同名文件（并 warn），找不到就启动失败并提示放同目录或改 `rust_bin`。

> **配置的唯一入口是服务端控制台**：客户端本地只填「连哪个服务端 + 身份」（`server` / `client_id` / `token`）；连上之后隧道、连接池等全部在服务端控制台操作，通过 `CONFIG` 帧下发到客户端热生效并自动写回客户端本地的 `client.toml`——客户端连上之后就不用再管了。启动后打开 `http://127.0.0.1:8080`，在「**设置**」里改 `tunnel_listen` / `public_listen` / `pool_target` / `pool_low` / `pool_max` / `http_idle_per_tunnel` / `port_range` / `heartbeat_sec`（`PUT /api/settings`，写 SQLite 后立刻 `apply` 热生效）；在「隧道 / 客户端 / 证书」页管理对应资源。
> `pierced.toml` 里的同名运行字段（`tunnel_listen`、`public_listen`、`pool_*` 等）只作为**首次启动的默认值**（settings 表为空时采用），不必手改；也可用 REST 等价操作：`GET/PUT /api/settings`、`POST /api/auth/password`。

`client.toml`（服务端 `CONFIG` 帧优先，这里只是兜底）：

```toml
server    = "127.0.0.1:5000"   # 服务端 tunnel_listen 端口；tls = true 时走 TLS + ALPN pierce/1
client_id = "home"
token     = "…"                 # 控制台创建客户端时只显示一次
tls       = false               # true：TLS 连服务端并声明 ALPN pierce/1
# ca_file = "/path/ca.pem"      # 可选：校验服务端证书（缺省不校验，适配自签）
pool      = 32
pool_max  = 128
[[tunnels]]
name  = "nas"
local = "127.0.0.1:80"          # 客户端只认「名字 + 待拨地址」；host:port 或 unix:/path
# 线路由条目由服务端下发：站点会展开成 nas（http 侧）与 nas#https（TLS 侧）；
# UDP 端口映射会额外带 proto = "udp"。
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

# 2) 建隧道：域名站点（一条记录管 80 与 443）
curl -s -X POST http://127.0.0.1:8080/api/tunnels -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' -d '{
    "kind":"site","name":"nas","client_id":"home",
    "domains":["app.example.com"],
    "http":{"upstream":"127.0.0.1:8080"},
    "https":{"upstream":"127.0.0.1:8443","backend":"plain"},
    "enabled":true}'

# 端口映射：bind_port 必填；proto 可选（tcp|udp，默认 tcp）；upstream 也可写 unix:/path
curl -s -X POST http://127.0.0.1:8080/api/tunnels -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' -d '{
    "kind":"port","name":"nas-ssh","client_id":"home","bind_port":2222,
    "upstream":"127.0.0.1:22","enabled":true}'

# 3) 改运行参数（等价于控制台「设置」页；保存即写 SQLite 并 apply 热生效）
curl -s -X PUT http://127.0.0.1:8080/api/settings -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' -d '{"pool_target":64,"port_range":"10000-20000"}'

# 4) 改管理员密码
curl -s -X POST http://127.0.0.1:8080/api/auth/password -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' -d '{"old_password":"admin123","new_password":"…"}'
```

证书：`POST /api/certs {domain, cert_pem, key_pem}`（站点的 `https` 块 `backend=plain` 用该域名的托管证书在边缘终止 TLS；`backend=tls` 不需要证书，TLS 留在内网）。没配 `default_cert` 时服务端启动自动生成自签证书，可直接支撑同端口 `pierce/1` 入口。

## 目录与文档

```
rust/      pierce-server / pierce-client：数据面两个独立二进制（pool 连接池、站点/端口映射两模型、控制口）
go/        pierced：控制面（REST+JWT、SQLite、监督 pierce-server、托管 web/dist）
web/       pierce-console：React + Vite + TS 控制台
scripts/   e2e.sh（端到端验收）· bench.sh（数据面基线/优化测量，基线见 docs/spec.md §12）
deploy/    pierced.toml.example · client.toml.example · pierced.docker.toml
构建/发布  Dockerfile.server · Dockerfile.client · docker-compose.yml · .github/workflows/{ci,docker,release}.yml
docs/      contracts.md · spec.md · design.md · protocol.md · frp-analysis.md · e2e.md · shots/ · audit/
reference/ frp 上游源码（只读参考，不入库）
```

| 文档 | 一句话 |
|---|---|
| `docs/contracts.md` | 接口契约（**唯一真相**）：线协议帧表与字段、pool 生命周期、网关路由、控制口、REST（含 `/api/settings`、`/api/auth/password`）、配置字段与默认值、版本清单 |
| `docs/spec.md` | 需求 → 指标 → 验收：R1–R7、ADR（D1–D8）、P1–P11、v1.1 交付清单（历史）、通信优化基线（需求与验收的唯一口径） |
| `docs/design.md` | 设计取舍：为什么边缘不解析 HTTP、数据面 `open(tunnel)->Conn`、一个 Pool 三态、为什么不做 mux、快路径清单、路线图 |
| `docs/protocol.md` | 线协议细化：握手/附着时序、池生命周期、超时、重连退避、错误码、SNI/ALPN/转发头规则；§13 是 17 条裁定的唯一记录 |
| `docs/frp-analysis.md` | frp 源码对照（连接模型 / 多路复用 / vhost / 加密）+ frp 机制 → Pierce 的取舍与「抄 / 不抄」审计（原 frp-copy-review 已并入 §7） |
| `docs/e2e.md` | 端到端验收记录（归档）：45/45 断言通过、复现方式、P1–P11 实测与未达项 |
| `docs/shots/` | 控制台截图：`01-login.png` … `14-settings-mock.png`（登录/概览/隧道/抽屉/客户端/证书/设置），另有 `preview-*`、`version-*`、`c5-*`、`boot-*` 为各版本视觉验收留档 |
| `docs/audit/` | 代码与文档契约一致性审计（一次性产物，`code.md` / `docs.md`） |

## 已知限制与路线图

- **不做 mux**：v1.1 删掉了「一条 TCP 多路复用」（队头阻塞、饿死小请求、无法 `splice`）；并发靠多条连接 + 预热池。要多流就换传输层，见下。
- **传输层**：目前只有 TCP。**QUIC（quinn）** 在路线图——原生多流、0-RTT、连接迁移，但国内 UDP 常被限速，需先做可达性探测。
- **加密性能**：TLS 1.3 + session tickets 已有；**kTLS** 未做，所以站点 `https` 块 `backend=plain`（边缘终止）与 L7 转发的加密连接还不能 `splice` 零拷贝（`backend=tls` 直通与端口映射已 `splice`）。
- **证书**：手动上传 + 自签兜底；**ACME 自动签发/续期**（TLS-ALPN-01 与 `pierce/1` 的 ALPN 优先级要定）在路线图。
- **P2P 打洞**（类 frp xtcp）不在 v1 范围；`ConnFactory` 抽象已留插槽。
- 其他待办：`io_uring`（先量后改）、池大小自适应、站点 `http.paths` L7 的 gzip/brotli。
- 内存/CPU 指标（P5/P6）与端口映射吞吐（P11）实测见 `docs/e2e.md`，未达项都在那里标了。

## License

[MIT](LICENSE) © 2027 lamp3721
