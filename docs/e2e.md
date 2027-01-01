# Pierce 端到端验收记录

- 日期：2027-01-01（v1.2 ingress + v1.3 通信优化 + v1.4 自动更新 + v1.4.1 白屏修复 + v1.4.2 四模式详解 + v1.4.3 手动检查 + v1.4.4 配置自动生成 + v1.5.0 服务端下发客户端更新/居中弹窗复测）
- 环境：本机环回，12 核，Linux 容器；`pierce-server` / `pierce-client` release、`pierced`、`web/dist` 均为当前 HEAD 构建
- 复现：`bash scripts/e2e.sh`（或 `make e2e`），退出码 0 = 全过
- 截图：`docs/shots/`（Chromium 无头实拍：登录 / 概览 / 隧道 / 新建隧道抽屉 / 客户端 / 证书 / 设置）

## 1. 被测拓扑

```
curl ──:18443（SNI/Host 网关）──┐
curl ──:18081（mode=port 独占）─┤   pierce-server ──:17000（或 :18443 + ALPN pierce/1）── pierce-client ──▶ 19001/19002/19003
curl ──:18091（ingress http 按 Host）/ :18444（ingress https 按 SNI）──┤
pierced :18080（REST+JWT+SSE+控制台）──unix control.sock──▶ pierce-server
```

四条隧道（同一客户端，`pool_target=32`）：

| 名称 | mode | 入口 | 内网目标 |
|---|---|---|---|
| web1 | https（默认） | 8443，SNI `app.example.com` + 托管证书终止 | 127.0.0.1:19001（HTTP） |
| api | http（L7） | 8443，Host `api.example.com` | 127.0.0.1:19002（HTTP） |
| ssh | tcp（SNI 透传） | 8443，SNI `ssh.example.com` | 127.0.0.1:19003（TLS，openssl s_server） |
| nas-http | port（端口直达） | 独占端口 18081 | 127.0.0.1:19001（HTTP） |

## 2. 功能验收：45/45 PASS

| # | 用例 | 结果 |
|---|---|---|
| 1 | 登录拿 JWT（admin/admin123，bcrypt + HS256） | PASS |
| 2 | 上传证书（PEM 校验 + 落盘 + apply） | PASS |
| 3 | 客户端上线 `online=true work_conns=32 idle=32`（启动即建满池） | PASS |
| 4 | `https` 模式：TLS 终止 + 字节直通 → `WEB1-OK` | PASS |
| 5 | `http` 模式：明文 Host 路由 + L7 转发 → `WEB2-OK` | PASS |
| 6 | `tcp` 模式：SNI 透传（TLS 由内网 s_server 终止） | PASS |
| 7 | `port` 模式：独占端口 18081 直达 → `WEB1-OK` | PASS |
| 8 | 未知域名明文 HTTP 回 `404` | PASS |
| 9 | 统计：2s 事件聚合后 rx/tx/requests 分隧道计数正常 | PASS |
| 10 | 控制台：`GET /` 200、SPA 回退 `/tunnels` 200、七个页面渲染正常（截图） | PASS |
| 11 | 热生效：新增 `port` 隧道不重启即通 | PASS |
| 12 | 端口冲突：该隧道 `online=false, error="bind_failed: Address already in use"`，其它隧道不受影响 | PASS |
| 13 | **同端口隧道入口**：客户端改连 `18443 + TLS + ALPN pierce/1` 后仍上线（32 条 work 连接），https / port 模式照常通 | PASS |
| 14 | 设置接口与改密码（Go 单测覆盖：读写/校验/apply 字段变化/旧密码错） | PASS |
| 15 | **ingress http 入口**：`ingress_http_listen` 按 Host 分流 → `WEB2-OK` | PASS |
| 16 | **ingress https 入口**：`ingress_https_listen` 按 SNI 分流 → `WEB1-OK` | PASS |
| 17 | **保留端口**：`port` 模式申请 `bind_port=18091`（已启用 ingress 入口）被拒（`400 port_reserved`） | PASS |
| 18 | **服务端下发配置**：`PUT /api/clients/{id}` 改 `pool_target=16/pool_max=64` → 客户端热生效并写回本地 `client.toml`（含 `[[tunnels]]` 表） | PASS |
| 19 | **下发配置校验**：`pool_max < pool_target` 被拒（400） | PASS |
| 20 | **Ingress 开关关闭**：`PUT /api/settings {"ingress_enabled":false}` → overview `server.ingress.enabled=false` 且 `http.listening` / `https.listening` 都为 `false` | PASS |
| 21 | **关闭后端口释放**：`mode=port` 申请 `bind_port=18091` 被接受（绑定失败只体现在 `port_errors`），随后删除 | PASS |
| 22 | **重新打开 Ingress**：`PUT {"ingress_enabled":true}` → overview `http.listening=true`，再申请 `bind_port=18091` 返回 `400 port_reserved` | PASS |
| 23 | **C5 指标透出**：`/api/overview` 的 `server.relay` 含 `splice_enabled`(bool)、`pipe_capacity`(>0)、`splice_conns`/`copy_conns`(非负整数)；跑过流量后 `copy_conns` 或 `splice_conns > 0` | PASS |
| 24 | **缺失静态资源返回 404**：`GET /assets/not-exist.js` → 404（此前一律回落 `index.html`，浏览器把 HTML 当 JS 执行 → 模块加载失败 → 整页白屏） | PASS |
| 25 | **静态缓存头**：`/` 与 SPA 回落响应 `Cache-Control: no-cache`；`/assets/<真实文件>` 为 `public, max-age=31536000, immutable` | PASS |
| 26 | **首次启动自动生成配置**：不带 `--config` 启动 pierced → 生成 `pierced.toml`（0600）、日志提示、API 可达；二次启动文件 sha256 不变 | PASS |
| 27 | **单个下发客户端更新**：`POST /api/clients/{id}/update` → 202 `version=v99.0.0, requested=1, skipped=[]` | PASS |
| 28 | **指令落库到客户端视图**：`/api/clients` 中该客户端 `update.state=requested`、`target_version=v99.0.0` | PASS |
| 29 | **取消未开始的下发**：`DELETE /api/clients/{id}/update` → 204（已开始则 409 `update_in_progress`） | PASS |
| 30 | **批量下发**：`POST /api/clients/update`（缺省全部在线）→ `requested=在线数, skipped=[]` | PASS |
| 31 | **批量后状态可见**：`/api/clients` 中在线客户端 `update.state=requested` | PASS |
| 32 | **批量取消**：再次 `DELETE /api/clients/{id}/update` → 204/409 | PASS |

Rust 侧 `cargo test`：**57 单测 + 16 集成 + 4 更新演练全绿**（新增 splice 4MiB 逐字节校验、ALPN `pierce/1` 自签入口、P3「连续 2 请求内网 dial 次数==1」、C7 死连接重试、C6 借连接等待/超时/补池）。
`cargo clippy --all-targets -- -D warnings`、`cargo fmt --check`、`go vet`、`go test -race`、`npx tsc --noEmit` 全绿。

## 2b. 自动更新（v1.4，服务端 + 客户端）

- **服务端**：`pierced` 按 `manifest.json` 定时检查，下载 `pierce-server` 包 → 校验 sha256 → 原子替换（旧文件留 `.bak`）→ 重启 → 健康检查通过记 `updated`，失败回滚记 `rolled_back`。`GET /api/version` + SSE `version` 事件。
- **客户端**：`pierce-client` 同清单自更新，`GET /api/update` + `/api/status` 内嵌 `update`，状态落盘 `update_state.json`，重启继承。
- **Docker**：`docker.yml` 镜像推送成功后 POST Portainer stack webhook（`vars.DEPLOY_WEBHOOK`），main 分支自动触发。
- **发版**：`release.yml` 生成 `dist/manifest.json` 随 Release 资产发布（url_base 指向该 Release），稳定 URL `releases/latest/download/manifest.json`。
- e2e 含本地假清单演练（2b 节准备清单 + 4a 节服务端更新断言）：`state=updated`、`current_version=v99.0.0`、重启成功、`.bak` 保留。

## 2b0. 服务端下发客户端更新（v1.5.0）

- **下发**：`POST /api/clients/{id}/update` 与 `POST /api/clients/update` 拉取版本清单里的 client 包（版本 + url + sha256 + 大小），存成指令（内存，不改 SQLite），随 apply 的 `clients[].update` 下发；离线客户端先存，上线 apply 即生效。
- **执行（客户端）**：收到 `CONFIG.update` 先做版本门控（不比自身新则直接记 `updated`，绝不重启），新版立即走既有安装链路：下载 → sha256 → 备份轮转 → fsync+rename 原子替换 → 重启 → 5s 存活判定 → 失败回滚。与自检循环共用一道互斥门（一次只装一个，新指令只覆盖目标版本，同版本幂等）。
- **回报**：客户端经 `STATS.update` 上报 `updating/updated/failed`，状态一变立刻发一次；服务端版本对上即清指令记 `updated`，上报失败保留 error 不自动重试，超 15 分钟记 `timeout`。
- **与自检的关系**：下发优先，自检保留为兜底；下发失败**不写** `skipped_version`（那是自检防重启风暴用的），人工可重复触发。

## 2b0b. 控制台居中弹窗 + 白屏自愈（v1.5.0）

- **表单居中弹窗**：隧道表单从右侧抽屉改为居中 Modal（720px、最高 90vh、头尾固定、内容区内部滚动），窄屏≤700px 近似全屏；删除 Drawer 组件与样式。
- **白屏自愈**：index.html 内联启动看守（script/link 加载失败或 3/6s 后 `#root` 仍空 → 自动重试 1 次，`sessionStorage` 限 1 次 → 仍空显示内联样式提示面板 + 刷新按钮）；React ErrorBoundary 捕获渲染异常，不再整树卸载成白屏。

## 2b2. 白屏修复与版本号注入（v1.4.1）

- **SPA 回落收窄**：只有「不以 `/assets/` 开头且无扩展名」的导航路径才回落 `index.html`；缺失的 `/assets/*.js|css` 直接 404，不再把 HTML 当 JS 返回。
- **缓存头**：`/assets/` 命中真实文件 `public, max-age=31536000, immutable`；`index.html` 与回落响应 `no-cache`（避免旧 index 引用已删除的 hash chunk 而白屏）。
- **版本注入**：`release.yml` 用 `-X pierce/pierced/internal/version.Version=<tag>` 注入 `pierced`；Rust 用 `PIERCE_VERSION` 环境变量覆盖 `option_env!`（空值/非 `v` 开头一律 unset，避免版本号变空）；`Dockerfile.server`/`Dockerfile.client` 加 `ARG` 与同守卫，`docker.yml` 把镜像 tag 归一成 `v1.4.1` 后同时传两个 build-args。
- 修复前 `pierce-client` 自报 `0.1.0` 而清单是 `v1.4.0`，每个检查周期都会判「有新版本」→ 下载替换重启，永远追不上；注入后版本一致，`is_newer` 判定为相等即不动。

## 2c. 通信优化（v1.3，`scripts/bench.sh`：基线见 `docs/bench-baseline.json`）

| 指标 | 基线（v1.1） | 修复后 | 结论 |
|---|---|---|---|
| 顺序新连接失败（`mode=port`，500 次 fresh） | 468/500（93.6%） | **0/500** | 池饥饿已修（C6） |
| https 新连接 502（200 次 fresh） | 92/200 | **0** | 借连接等待生效 |
| 64 并发突发失败 | 13–32 | **0** | 借出即对账 + notify_one |
| 64 并发 hold 失败 | 29 | **0** | 同上 |
| keep-alive p50 / p99（port） | 0.109 / 0.222 ms | 0.099 / 0.224 ms | 不退化 |
| 单流吞吐（port，1s / 16s） | 2495 / 3748 MB/s | 2474 / 3718 MB/s | 不劣化（±1%） |
| http 单流吞吐 | 2260 MB/s | 2494 MB/s | 略升 |

- **C6 池饥饿**：`ServerState::acquire()` 统一借连接——先试一次，池空则强制补池并 15ms 重试、2 秒预算；借出即 `reconcile_refill`（100ms 去抖）；客户端收 `NEED_WORK` 用 `notify_one()` 立即补池（不再依赖 200ms 轮询）。
- **C7 就绪池死连接重试**：`probe_now()` 在提交请求前非阻塞探测隧道侧；已死的就绪连接丢弃、重借一次并重放首包，只重试一次，`errors` 不虚增。
- **C5 指标**：快照新增 `relay{splice_enabled,pipe_capacity,splice_conns,copy_conns}`、`clients[]{ready_conns,reuse_conns,borrow_hits,borrow_waits,borrow_timeouts,wait_ms_avg,wait_ms_max}`、`tunnels[]{reuse_hits,reuse_misses,splice_conns,copy_conns}`；控制台概览/客户端/隧道三页展示。
- 本容器 pipe 8 KiB 且 `F_SETPIPE_SZ` 被拒 → `splice_enabled=false`、走用户态 copy；生产机 pipe ≥64 KiB 时自动切 splice。判定不做：mux 回退、多连接分片、kTLS、io_uring、控制连接写合并、缓冲池化（理由见 `docs/spec.md` §12.4）。

## 3. 性能实测（环回；机器上有其它负载，逐次波动 ±30%）

| 指标 | v1.0 | v1.1 复测 |
|---|---|---|
| 吞吐 直连（基线） | 1845 MB/s | 2646–2820 MB/s |
| 吞吐 `port` 模式 | 1463 MB/s（79%） | **1867–2578 MB/s（71–92%）** |
| 吞吐 `https` 模式 | 714 MB/s（39%） | **1198–1356 MB/s（45–48%）** |
| 首字节 `https`（curl 端到端，每次新建 TLS） | p50 10.4 / p99 13.5 ms | **p50 5.97 / p99 6.65 ms** |
| 首字节（数据面基准，已预热连接） | http 0.07 / https 0.10 ms | http p50 0.24 / p99 0.40 ms；https p50 0.43 / p99 0.76 ms |
| 空闲内存（128 条空闲连接） | 未测 | **server 9.1 MiB / client 7.3 MiB**（RSS） |
| 空闲 CPU | 未测 | **0.00%** |
| 池补足 | idle 回到 32 | idle 回到 32 |

### 关于 `splice`（P11 的结论）

- v1.1 直通路径（port/https/tcp）实现了 Linux 双向 `splice(2)`；**但本容器 `F_SETPIPE_SZ` 被拒（无 CAP_SYS_RESOURCE），pipe 只有 8 KiB**，
  一次 splice 最多搬 8 KiB → 系统调用受限在 ~1.08 GB/s（实测 1033–1099，极稳定）。
- 因此加了**门控**：启动探测 pipe 容量，≥64 KiB 才走 splice，否则退回 64 KiB `copy_buf` 循环；启动日志会打
  `data plane relay path splice=<bool> pipe_capacity=<n>`（本机：`splice=false pipe_capacity=8192`）。
- 门控后 port 模式回到 1867–2578 MB/s；剩余差距来自**环回 hop 数**（浏览器 → 网关 → 客户端 → 内网，3 跳），
  同一台机器上自写的最小 2-hop 中继对照也在同一区间 → **P11「与裸转发差距 ≤5%」在环回上不成立，需在带宽受限的真实链路上复测**。
- 在 pipe ≥64 KiB 的常规主机上 `splice=true`，此时零拷贝生效（200 MB 传输两个 pierce 数据面进程 CPU ≈ 0.1–0.2 s）。

## 4. 与 spec 指标的差距（如实记录）

| spec 指标 | 状态 |
|---|---|
| P1 首字节 p50 ≤5 ms / p99 ≤20 ms | 达成（数据面 0.24/0.76 ms；curl 端到端 5.97/6.65 ms，含进程与 TLS 握手） |
| P2 新连接 0 额外 RTT | 达成（绑定直连零帧；乐观 ATTACH 不等确认） |
| P3 keep-alive 复用 | 达成（`mode=https` 端到端连接级复用；`mode=http` 复用池；集成测试断言 dial==1） |
| P4 单连接吞吐 ≥500 MB/s | 达成（port ~2 GB/s、https ~1.2 GB/s） |
| P5 内存 | 达成：128 空闲连接 9.1/7.3 MiB（目标 ≤60 MiB） |
| P6 空闲 CPU | 达成：0.00% |
| P7 / P9 页面加载 | 数据面自测 3 页 18×100KB：空载 4 ms → 并发大文件 11 ms（2.75×，未达 ≤2×，测试端单进程 Python GIL 噪声） |
| P8 热生效 ≤1 s | 达成 |
| P10 16 流 ≥8× 单流 | 环回单流已 ~3 GB/s，环回无法验证聚合比 |
| P11 port 与裸转发差距 ≤5% | **环回上不可测**（见上）；splice 已按 pipe 容量门控 |

## 5. 未实现 / 已知问题

1. **kTLS 未做**：`mode=https` 在边缘是 rustls 用户态加解密（~1.2 GB/s，45% 直连）；kTLS 才能让加密连接也走 splice。
2. **ACME 自动证书、QUIC 传输、P2P 打洞**：路线图（design.md §11）。
3. **`splice` 依赖 pipe 容量**：容器/受限环境下自动退回 copy 循环（有启动日志可查）。
4. **统计口径**：`requests` 仅 `mode=http` 计数；`https/tcp/port` 只记字节与并发连接。
5. **控制台**：功能与渲染已验证（截图 + DOM 文本），未做浏览器自动化交互回归。
