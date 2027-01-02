# Pierce 运维手册（部署 · 更新 · 排障）

> 字段与接口形状以 [`contracts.md`](contracts.md) 为准；隧道/入口模型见 [`model.md`](model.md)；线协议细节见 [`protocol.md`](protocol.md)。本文只写「怎么做、看哪里、怎么查」。

## 1. 部署

### 1.1 两个包、两个镜像

| 产物 | 内容 | 装在哪 |
|---|---|---|
| 服务端包 / 镜像 `ghcr.io/lamp3721/pierce-server` | `pierce-server-init`（常驻启动器，拉起并守护 `pierced`）、`pierced`、`pierce-server`、`web/`、`pierced.toml.example` | 公网服务器 |
| 客户端包 / 镜像 `ghcr.io/lamp3721/pierce-client` | `pierce-client-init`、`pierce-client`、`client.toml.example` | 内网机器（纯出站） |

服务端镜像布局：`/usr/local/bin/{pierce-server-init,pierced,pierce-server}`、`/app/web`、配置 `/etc/pierce/pierced.toml`、数据卷 `/data`。

### 1.2 端口与默认入口

| 端口 | 用途 | 说明 |
|---|---|---|
| `80` / `443` | `public_listen` | 公网入口；每个端口同时接 HTTP 与 HTTPS（首字节嗅探），按 Host/SNI 路由到站点 |
| `5000` | `tunnel_listen` | 只收 Pierce 客户端（明文帧 `0x01` 或 TLS + ALPN `pierce/1`） |
| `8080` | 控制台 + REST/SSE | `pierced` 监听，独立于入口 |
| `8081` | 客户端本地配置 WebUI | 默认只监听 `127.0.0.1`；远程配置用 `ssh -L 8081:127.0.0.1:8081` 或显式 `--webui-listen 0.0.0.0:8081` |
| `bind_port` | 端口映射 | 按隧道独占，按需在防火墙/`-p` 放开 |

`public_listen` / `tunnel_listen` 都是地址数组，可在控制台「设置」里改端口、加地址、删地址（热生效）；`public_listen = []` 即纯隧道服务器。保留端口 = 两个入口列表 + 控制台 `listen`，端口映射不能占用。

### 1.3 启动

```bash
# 服务端（二进制包，解压即用；所有默认路径都锚定解压目录，与 cwd 无关）
./pierce-server-init --config pierced.toml.example   # 控制台 http://<host>:8080，admin / admin123

# 客户端（内网机器）：无配置文件也能起，浏览器打开 http://127.0.0.1:8081 配置，保存即生成 client.toml 并热生效
./pierce-client-init                                  # 启动器拉起 pierce-client
```

```bash
# Docker
docker compose up -d                                  # 服务端
docker compose --profile client up -d pierce-client   # 客户端（可选）
```

- **常驻启动器**：服务端由 `pierce-server-init` 拉起 `pierced`（主体退出码 76 立即重启，其它退出码同码跟退）；客户端由 `pierce-client-init` 拉起 `pierce-client`。systemd 示例见 `deploy/pierce.service`、`deploy/pierce-client.service`（`ExecStart` 指向 `-init`，不要单独把 `pierced` / `pierce-client` 当主进程）。
- **首次启动自动生成配置**：不传 `--config` 会在 `<exeDir>/pierced.toml` 生成带中文注释的默认配置（0600）；**已存在的文件永不覆盖**。
- **路径规则**（发布包自包含，不依赖 cwd）：`--config` 相对路径按 `pierced` 可执行文件目录解析；`data_dir` / `web_dir` / `rust_bin` 相对路径按配置文件所在目录解析；`rust_bin` 绝对路径失效时只在 `pierced` 同目录找同名文件。完整表见 `contracts.md` §5「路径解析规则」。
- **客户端配置**：`--config` 相对路径按 `pierce-client` 可执行文件目录解析（默认 `client.toml`），`update_state.json` 与配置同目录。客户端本地只填接入信息（`server` / `client_id` / `token` / `auth` / `tls` / `ca_file`），隧道与池由服务端 `CONFIG` 帧下发并写回。
- **配置唯一真相**：运行参数在 SQLite `settings` 表，控制台「设置」里改；`pierced.toml` 只留启动最小项（`listen`、`data_dir`、`rust_bin`、`web_dir`、首次启动的 `admin_*`、`[update]`）。改完保存即 `apply` 热生效。
- **本地构建 / 质量门**：`make build` / `make check` / `make e2e` / `make bench` / `make dev`（见 `Makefile` 与根 `README.md`）。

### 1.4 客户端首次接入

1. 控制台「客户端」页新建客户端，拿到**只显示一次**的 `token`。
2. 在客户端 WebUI 填 `server`（服务端地址 + `tunnel_listen` 端口，默认 `:5000`）、`client_id`、`token`；走 TLS 入口时勾 `tls`（ALPN `pierce/1`），需要校验证书时填 `ca_file`。
3. 保存即写 `client.toml` 并热生效；客户端上线后 `GET /api/clients` 显示 `online:true`、`work_conns` 接近 `pool_target`。

## 2. 更新（控制台上传包，本地安装）

产品**不再从远程清单自动下载**：唯一入口是控制台「更新」页 / `POST /api/update/upload`。发布流水线仍生成 GitHub release 资产，供人工下载后上传。

### 2.1 前置配置

| 项 | 默认 | 说明 |
|---|---|---|
| `[update] dir`（`PIERCE_UPDATE_DIR`） | `./update`（相对配置文件目录） | 更新包目录：上传落盘 + 客户端下载源；**留空 = 关闭更新** |
| `[update] base_url`（`PIERCE_UPDATE_BASE_URL`） | `""` | 客户端可达的基础 URL（如 `http://<公网IP>:8080`）；留空按请求 scheme+Host 推导；回环/未指定时下发会 `409 update_base_unreachable` |
| `[update] keep_backups`（`PIERCE_UPDATE_KEEP_BACKUPS`） | `1` | 保留 `.bak` 个数（0–10） |

### 2.2 服务端更新（上传 server 包）

1. 上传 `kind=server` 的包（`.zip`/`.tar.gz`/`.tgz`/`.tar`，≤256 MiB，包内必须有 `manifest.json`）。
2. 校验顺序：包完整性/版本格式/必需文件 → `kind` 一致 → `target` 等于本机 → 版本门槛（服务端包必须比当前服务端版本**新**；客户端包允许**相等或更新**，只有更旧才拒绝）；任一失败 400（`bad_package` / `wrong_package_kind` / `wrong_target` / `version_not_newer`）；正在安装或已有上传 → 409 `update_in_progress`；超限 → 413 `payload_too_large`。
3. 包转存到 `update_dir`（`pierce-server-<version>-<target>.tar.gz`），随后 `InstallLocal`：
   - 校验 sha256/size → 替换 `pierce-server`（旧文件留 `.bak`）→ 包内有 `web/` 时原子切换控制台静态产物 → 重启数据面；
   - 包内带 `pierced` 时备份旧控制面、原子替换、写 `<data_dir>/update_pending.json` 并以**退出码 76** 退出 → `pierce-server-init` 重启 `pierced` 并做健康检查；
   - 健康通过记 `updated` 并清理备份；失败还原 `pierced` 与 `web` 记 `rolled_back`。
4. 状态看 `GET /api/version` 或 SSE `event: version`：`state` ∈ `idle | installing | updated | failed | rolled_back`，`stage` ∈ `validating | installing | restarting | pushing`（进行中才有，终态清空），带 `current_version` / `latest_version` / `latest_client_version` / `last_error` / `note`。

> 不再有 `POST /api/version/check`；`latest_version` 只来自 `update_dir` 里的本地包。

### 2.3 客户端更新（上传 client 包并下发）

1. 上传 `kind=client` 的包（校验同上）；落盘后**自动对当前在线客户端批量下发一次**，下发期间 `stage=pushing`，完成后清空；响应带 `pushed`（真正下发数）与 `skipped:[{id,reason,message}]`（容器 / target 不一致 / 离线，每项都说明原因）与可选 `warning`。
   - **容器部署的客户端不下发**：容器里替换二进制不会持久，更新方式是拉新镜像并重建容器（`reason=container`）。
   - **target 不一致的客户端不下发**：例如 arm 客户端不能换 x86_64 包（`reason=target_mismatch`，message 点名两侧 target）。
   - 客户端本地 WebUI 的「上传安装包」在容器部署下**默认禁用**并显示原因；只有勾选「仍要临时替换本容器」（force）才允许临时替换，推荐仍走镜像重建。
2. 也可手动：`POST /api/clients/{id}/update`、`POST /api/clients/update`（默认只发在线；显式 `ids` 可离线保存）、`DELETE /api/clients/{id}/update`（取消未开始，已开始 409 `update_in_progress`）。
3. 指令经 `apply` 的 `clients[].update` 下发（`url = <base>/update/<包名>`，sha/size 本地算，`timeout_sec` 基值 600 s、每 MiB +1 s、上限 3600 s）；客户端下载 → sha256 → 备份轮转 → 原子替换 → 重启 → 5 s 存活判定 → 失败回滚，经 `STATS.update` 回报 `updating/updated/failed`，超 15 分钟记 `timeout`。
4. 自托管下载源：`GET /update/manifest.json`（实时生成，无包 404）、`GET /update/<name>`（公开免 JWT，仅 `.tar.gz`/`.json`/`.txt`，拒绝 `..`）。
5. `update_dir` 为空或没有本 target 的客户端包 → `409 update_disabled`；`base_url` 是回环/未指定 → `409 update_base_unreachable`（message 提示设置 `update_base_url`）。
6. 单客户端接口对在线容器 → `409 container_deploy`，target 不匹配 → `400 target_mismatch`（都带可读 message）。

完整字段、响应与失败语义见 `contracts.md` §7。

## 3. 排障

### 3.1 先看哪里

| 看什么 | 接口 | 关键字段 |
|---|---|---|
| 存活探针（免鉴权） | `GET /api/health` | `{ok:true}` |
| 总览 | `GET /api/overview` | `server.entry[]`（`addr`/`role`/`listening`/`error`）、`server.apply.{ok,pending,error,port_errors}`、`server.relay.{splice_mode,splice_enabled,pipe_capacity}`、`server.rejected`、`totals`、`tunnels[]` |
| 隧道 | `GET /api/tunnels` | 每条 `stats.{online,error,errors,busy,active_streams,reuse_hits,reuse_misses,waiters,wait_ms_max,wait_timeouts,starve_events,starved,starve_since_ms}` |
| 客户端 | `GET /api/clients` | `online`、`work_conns`/`idle_conns`/`ready_conns`/`reuse_conns`、`borrow_hits`/`borrow_waits`/`borrow_timeouts`、`wait_ms_avg`/`wait_ms_max`、`version`、`update` |
| 更新 | `GET /api/version` + SSE `event: version` | `state`、`stage`（进行中阶段）、`current_version`、`latest_version`、`last_error` |
| 日志（受保护） | `GET /api/logs?limit=&level=&since=` | `{lines:[{ts,level,source,msg}]}`，正序；`level` 按 ≥ 过滤（debug/info/warn/error）；limit 默认 200、上限 2000 |
| 实时日志 | `GET /api/logs/follow?level=` | SSE `event: log`：先回放最近 200 行，之后实时推，20 s 一次注释心跳 |
| 实时统计 | `GET /api/events` | SSE `event: stats`（Overview，每 2 s）与 `event: version` |
| 数据面自检 | `GET /api/overview` 的 `relay` | `splice_mode`（`auto`/`force`/`off`）、`splice_enabled`、`pipe_capacity`；`splice_enabled=false` 时按 §3.8 看原因 |

**先分三层**：入口没起来（`entry[].listening=false` + `error`）→ 看端口占用/权限/保留端口；数据面没生效（`apply.ok=false` 或 `port_errors` 非空）→ 看配置校验与绑定冲突；链路不通（`online` 正常但请求失败）→ 看客户端 `online`、隧道 `error`/`busy`/`errors` 与日志。

### 3.2 502 Bad Gateway

| 触发 | 证据 | 处理 |
|---|---|---|
| 借不到 work 连接（5 s 超时 / 等待者 >256 / `attached+idle >= pool_max`） | 客户端 `borrow_timeouts` 增长、`wait_ms_max` 升高；直通此时可能是**关连接**不是 502 | 调高 `pool_max` / 客户端 `pool_target`；看 `work_conns` 是否接近 `pool_max`；减少并发或给该客户端单独调池 |
| 客户端 `dial local` 失败（上游不可达/超时 5 s）或隧道未知 | 日志 `connect to local` / 隧道 `errors`；`client` 侧日志 | 在客户端机器上验证 `upstream` 可达；`unix:` 路径检查文件与权限；`proto=udp` 只支持 `host:port` |
| 上游响应头 60 s 超时 | 504（不是 502） | 查上游服务本身 |
| 复用池连接已死（内网关了） | 幂等无体重试一次；非幂等 502 | 正常自愈；频繁出现看上游 keep-alive 配置 |

- 明文直通、TLS 直通与端口映射都不重试，直接关连接。
- 502 计入隧道 `errors`（`busy` 只记 503）。

### 3.3 503 Service Unavailable（`upstream busy`）

- **每隧道上游配额**：默认 `128` 条（`PIERCE_UPSTREAM_MAX_PER_TUNNEL`），超过后等 5 s（`PIERCE_UPSTREAM_PERMIT_WAIT_MS`）仍拿不到就回 `503 upstream busy`，计入该隧道 `busy`（不是 `errors`）。
- 触发：单隧道并发持续打满；h2 单连接可能开大量流。缓解：调高 `PIERCE_UPSTREAM_MAX_PER_TUNNEL`、分散域名/路径到多条隧道、降客户端并发；h2 侧服务端按 `pool_max/2` 给每槽流数做上限，避免一条 h2 连接吃光池。
- 与 502 的分界：**借不到 work 连接是 502，拿到 work 连接但上游并发配额满了是 503**。

### 3.4 域名路由、TLS 直通与 404

| 现象 | 原因 | 处理 |
|---|---|---|
| 访问返回 404 HTML 页「没有匹配的站点」 | 明文 Host 没有对应 domain 记录，或客户端离线 | 核对域名拼写（忽略大小写、去端口）、客户端是否 `online`；页面提示控制台在 `pierced` 的 `:8080`，不是公网入口 |
| 该域名浏览器能开明文，但 HTTPS 直接断开 | 该 domain 没有配 `tls_upstream`（按设计不支持 TLS） | 内网服务本身有证书时把它的端口填进 `tls_upstream`；否则改用端口映射暴露 443 |
| TLS 直通后浏览器证书告警 | 证书来自内网服务，Pierce 不解密也不签发 | 在内网服务上换正式证书；客户端/浏览器信任该证书即可（`ca_file` 只用于客户端↔服务端隧道传输层） |
| 同域创建/修改报 `409 conflict` | 同一域名只能属于一条 domain 记录 | message 会点名占用者的设备名 + 隧道名；改用不同域名或端口映射 |
| 请求体带 `ports` 报 `400 ports_removed` | 端口过滤已移除 | 删掉 `ports`；domain 在所有 `public_listen` 端口生效 |
| 请求体带 `http`/`https` 块报 `400 invalid_request` | 旧 site 形状已移除 | 改用 `kind=domain` 的 `domains`/`upstream`/`tls_upstream` |
| 请求体带 `paths` 报 `400 paths_removed` | 路径分流已移除 | 域名只整条转发到一个上游；需要不同目标请用不同域名或端口映射 |
| 请求体带 `enabled` | 字段已移除，隧道存在即生效 | 忽略即可；想停止一条隧道请删除它 |

### 3.5 入口与端口

- `server.entry[]` 每个地址一条 `{addr, role:"tunnel"|"public", listening, error}`：绑定失败只影响该地址（`error` 形如 `bind_failed: address in use`），不阻断 `apply`；全部失败也不阻断（控制台仍可改配置）。
- `server.apply.{ok,pending,error,port_errors}` 是最近一次 `apply` 的结果：`ok:false` 时旧配置继续生效；`port_errors` 非空表示部分端口映射没绑上（`bind_failed` / `port_not_allowed` / `port_reserved`）。
- 端口映射申请保留端口：API 直接 `400 port_reserved`（保留 = `tunnel_listen` ∪ `public_listen` ∪ 控制台 `listen`）；从列表里删掉某地址，它的端口立刻释放。
- 入口地址同址跨列表、列表内重复、撞控制台端口：配置校验直接报错（`apply` 失败，旧配置继续生效）。

### 3.6 重连与认证

- **控制面判死**：`max(2×heartbeat_sec, 20 s)` 没有任何帧即判死（默认 `heartbeat_sec=15` → 30 s）。
- **客户端重连退避**：control 1 s 起、上限 5 s；work 连接 dial 失败 500 ms 起、上限 5 s。
- **同 `client_id` 新登录抢占旧连接**：旧连接收 `GOAWAY{reason:"replaced"}`，客户端日志可见；同一 `client_id` 不要同时在两台机器跑。
- **`HELLO_ERR`**：`auth_failed`（token/`client_id` 不对，或 `allow_plain_token=false` 时 v1 客户端）→ 核对凭据/升级客户端；`bad_request`（`tunnel` 不存在/不属于该 client）→ 客户端自动去掉 `tunnel` 重连一次退回多隧道；`too_many`（work 连接超 `pool_max` 或单 IP 配额）→ 退避 5 s 起。
- **绑定直连**只在客户端只有 1 条隧道（或 `direct=true`）时启用；隧道数量变化会重建池并重新 `HELLO`，日志可见一次重连。

### 3.7 更新失败速查

| 现象 | 原因 / 处理 |
|---|---|
| `409 update_disabled` | `update_dir` 为空/被留空，或目录里没有本 target 的客户端包；先上传包并确认 `[update] dir` |
| `409 update_base_unreachable` | `update_base_url` 为空被推导成回环，或本身是回环地址；设置客户端可达的 `base_url` |
| `409 container_deploy` | 目标客户端是容器部署；不能上传包替换容器内二进制 | 拉新镜像并重建容器；批量接口会在 `skipped` 里给出 `container` + message |
| `400 target_mismatch` | 客户端 target 与上传包 target 不一致 | 上传对应架构的客户端包；批量接口会给出 `target_mismatch` + 两侧 target |
| `400 version_not_newer` | 服务端包不比当前服务端版本新（相等也拒绝）；客户端包比当前客户端版本更旧（相等允许，用于重装/推给旧客户端） |
| `400 wrong_target` / `wrong_package_kind` | 包目标架构/类型不对；用对应平台与 `kind` 的包 |
| `state=rolled_back` | 新控制面/数据面健康检查失败已回滚；看 `last_error` 与 `/api/logs`（含子进程 `source=rust.stderr`） |
| 客户端 `update.state=failed` | 看客户端 `error` 字段（下载/校验/重启存活判定）；15 分钟未完成记 `timeout`，可重新下发 |
| 上传 409 `update_in_progress` | 上一次上传/安装还没结束，等它完成 |
| `stage=validating` 不走 | 上传包正在解包/校验；多半是包损坏或磁盘 IO 慢，看 `/api/logs` 与包大小 |
| `stage=installing` 不走 | 正在替换二进制/web；检查 `update_dir`、二进制目录与 `web_dir` 的写权限和磁盘空间 |
| `stage=restarting` 不走 | 已替换完在等启动器拉起与健康闸门；看 `pierce-server-init` 日志与 `GET /api/health`，超时会回滚为 `rolled_back` |
| `stage=pushing` 不走 | 正在向在线客户端下发；多为数据面 `apply` 卡住或客户端不可达，看 `server.apply` 与 `/api/clients` |
| 更新结束后 `stage` 消失 | 正常：终态（`updated`/`failed`/`rolled_back`/`idle`）会清空 `stage`；以 `state` + `last_error` 判断结果 |

### 3.8 为什么 splice 没启用 / 怎么强制

总览里的 `relay` 同时给出 `splice_mode`、`splice_enabled`、`pipe_capacity`；启动日志 `data plane relay path` 会写 `mode/requested/effective/enabled/reason`。

`auto` 先看 pipe 容量：**effective ≥ 64 KiB 直接判定可用，不跑基准**（正常主机完全跳过）。只有容量探针不可信（`F_SETPIPE_SZ`/`F_GETPIPE_SZ` 被拒，effective 明显小于 64 KiB）时，才在启动早期做一次进程内微基准，不进每连接路径：同一个 memfd 源、同样的 AF_UNIX socketpair 出口，各跑 2 次 **256 KiB / 128 KiB 块**的 `splice` 与 64 KiB 用户态 copy，取最小值比较，splice 更快且调用成功才启用。因此 `F_SETPIPE_SZ`/`F_GETPIPE_SZ` 被沙箱拒绝、但 `splice()` 本身可用时，仍以实测为准。

| 现象 | 原因 | 处理 |
|---|---|---|
| `splice_mode=auto`、`splice_enabled=false`、`reason=splice syscall failed: EPERM` | 沙箱拦截了 `splice()`（`EPERM`/`ENOSYS`/`ENODEV`） | 正常，安全退回用户态 copy；换到允许 splice 的内核/权限再试 |
| `splice_mode=auto`、`splice_enabled=false`、`reason=copy measured faster (...)` | 实测 copy 更快（常见于只有 8 KiB pipe 的容器） | 正常，保留 copy；想看强制路径可 `PIERCE_SPLICE=force` |
| `splice_mode=auto`、`splice_enabled=true`、`reason=splice measured faster (...)` | 实测 splice 更快 | 无需处理；括号里是两种路径的最小耗时（µs） |
| `reason` 末尾带 `pipe probe denied; benchmark still picked splice` | `F_SETPIPE_SZ` 被拒但实测 splice 仍更快 | 正常，继续使用 splice |
| `splice_mode=off` | 显式 `PIERCE_SPLICE=off` | 去掉环境变量或设为 `auto` |
| `splice_mode=force`、`splice_enabled=true`、`reason=forced` | 强制使用 splice，chunk = max(effective, 4096) | 仅用于诊断/压测；8 KiB pipe 下 syscall 更多，吞吐可能低于 copy |

`PIERCE_SPLICE` 取值：`auto`（默认，启动微基准选更快的路径）、`force`（pipe2 可用即启用，日志 `reason=forced`）、`off`（永不启用）。三种模式都不改协议与快照形状，只影响本进程的数据面选择。

### 3.9 历史流量怎么查

数据面每 60 s 把**累计计数**追加到 `<data_dir>/stats-history/stats-YYYYMMDD.jsonl`（UTC 日轮转，保留 30 天；`PIERCE_STATS=0` 时不写）。控制面读取这些文件，按小时桶算增量：

```bash
# 最近 24 小时（默认）；hours 只能是 24 / 168 / 720
curl -s "http://127.0.0.1:8080/api/stats/history?hours=24" -H "Authorization: Bearer $TOKEN"
# 只看某条隧道
curl -s "http://127.0.0.1:8080/api/stats/history?hours=168&tunnel=web1" -H "Authorization: Bearer $TOKEN"
```

- 返回 `buckets`（窗口内所有隧道合计）与 `tunnels`（每条隧道一份，长度对齐）；`rx`/`tx`/`requests`/`errors`/`busy` 都是**增量**。
- 计数回落（隧道删除/重建）按重置处理，差值 clamp ≥0；损坏/缺失的文件与行跳过，不报错。
- 文件缺失通常表示数据面未写（`PIERCE_STATS=0`、旧版本）或窗口内无数据；此时桶全为 0。

## 4. 相关文档

- 接口与配置字段：[`contracts.md`](contracts.md)
- 隧道与入口模型：[`model.md`](model.md)
- 线协议与时序：[`protocol.md`](protocol.md)
- 验收脚本与基线：[`e2e.md`](e2e.md)（跑法、性能基线、已知差距）
- 压测报告：[`stability-soak.md`](stability-soak.md)
- 历史/研究/审计文档：[`archive/`](archive/)（索引见 [`docs/README.md`](README.md)）
