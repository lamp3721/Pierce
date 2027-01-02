# Pierce 端到端验收记录（归档）

- 日期：2027-01-01（v1.2 ingress + v1.3 通信优化 + v1.4 自动更新 + v1.4.1 白屏修复 + v1.4.2 四模式详解 + v1.4.3 手动检查 + v1.4.4 配置自动生成 + v1.5.0 服务端下发客户端更新/居中弹窗复测）
- 环境：本机环回，12 核，Linux 容器；`pierce-server` / `pierce-client` release、`pierced`、`web/dist` 均为当前 HEAD 构建
- 结论：**45/45 断言 PASS**（`scripts/e2e.sh` 当前 45 个 `ok`/`check` 断言；脚本退出码 0）
- 复现：`bash scripts/e2e.sh`（或 `make e2e`，会先 `make build`），退出码 0 = 全过
- 前置条件：`go`、`cargo`（release 二进制不存在时编译）、`npm`（`web/dist` 不存在时构建）、`python3`、`curl`、`openssl`；需空闲端口 `18080`、`18081–18100`、`18091`、`18092`、`18443`、`18444`、`17000`、`19001–19003`
- 截图：`docs/shots/`（Chromium 无头实拍；索引见根 `README.md`）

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

## 2. 验收覆盖（45 个断言）

逐条断言以 `scripts/e2e.sh` 为唯一真相（每次运行都会打印 `PASS/FAIL` 行），这里只保留结论与覆盖面：

- **认证与证书**：登录拿 JWT（admin/admin123，bcrypt + HS256）；上传证书（PEM 校验 + 落盘 + apply）；设置接口与旧密码校验。
- **四档模式**（同一网关端口 18443）：`https` TLS 终止 + 直通 → `WEB1-OK`；`http` 明文 Host 路由 + L7 → `WEB2-OK`；`tcp` SNI 透传（内网 s_server）；`port` 独占 18081 → `WEB1-OK`；未知域名明文 HTTP 回 404。
- **池与统计**：客户端上线 `work_conns=32 idle=32`；2s 事件聚合后 rx/tx/requests 分隧道计数正常；overview 的 `relay{splice_enabled,pipe_capacity,splice_conns,copy_conns}` 字段形状正确且跑流量后 splice/copy 计数 > 0。
- **热生效与端口**：新增 `port` 隧道不重启即通；端口冲突只影响本隧道（`online=false` + `bind_failed`），其它隧道不受影响。
- **同端口隧道入口**：客户端改连 `18443 + TLS + ALPN pierce/1` 后仍上线（32 条 work 连接），https / port 仍通。
- **Ingress**：`ingress_http_listen`（18091 按 Host）与 `ingress_https_listen`（18444 按 SNI）分流；已启用入口端口被 `port` 模式申请时返回 `400 port_reserved`；关闭 `ingress_enabled` 后 overview `enabled=false` 且两入口 `listening=false`、端口释放可被 `port` 申请；重新打开后恢复占用与 `port_reserved`。
- **服务端下发配置**：`PUT /api/clients/{id}` 改 `pool_target=16/pool_max=64` → 客户端热生效并写回 `client.toml`（含 `[[tunnels]]`）；`pool_max < pool_target` 返回 400。
- **控制台与静态资源**：`GET /` 200、SPA 回退 `/tunnels` 200；缺失 `/assets/*.js` 返回 404 且非 `text/html`；`index.html` 与回落响应 `no-cache`，真实 `/assets/` 长缓存；七个页面渲染正常（截图）。
- **首次启动自动生成配置**：不带 `--config` 启动 `pierced` 生成带注释的 `pierced.toml`（0600）并打日志；二次启动文件 sha256 不变、不重复生成；生成后 API 可达。
- **服务端上传更新**：控制台 `POST /api/update/upload` 上传 server 包 → 校验 kind/target/版本 → 落 `update_dir` → `InstallLocal` 替换 `pierce-server`、安装包内 `web/`、原子替换 `pierced` → 启动器重启并健康检查 → `state=updated`、`current_version=v99.0.0`、`.bak` 保留；失败回滚记 `rolled_back`。不再有 `POST /api/version/check` 或远程清单。
- **服务端下发客户端更新**：`POST /api/clients/{id}/update` 从 `update_dir` 的本地 client 包构造指令 202（`version=v77.0.0, requested=1, skipped=[]`）；`/api/clients` 显示 `update.state=requested` 与 `target_version`；`DELETE` 204（已开始 409 `update_in_progress`）；批量 `POST /api/clients/update` 与批量取消；下发失败不写 `skipped_version`。
- **质量门**：`cargo test` 57 单测 + 16 集成 + 4 更新演练全绿；`cargo clippy --all-targets -- -D warnings`、`cargo fmt --check`、`go vet`、`go test -race`、`npx tsc --noEmit` 全绿。

## 3. 更新要点

- **服务端**：控制台上传 server 包落 `update_dir`，`InstallLocal` 安装：校验 sha256 → 替换 `pierce-server`（旧文件留 `.bak`）→ 安装包内 `web/` → 原子替换 `pierced` → 由 `pierce-server-init` 重启/健康检查 → 通过记 `updated`，失败回滚记 `rolled_back`。`GET /api/version` + SSE `version` 事件。产品不再读取远程清单。
- **客户端**：更新只来自服务端下发的 `CONFIG.update`（`GET /api/update` + `/api/status` 内嵌 `update`，状态落盘 `update_state.json`，重启继承）；客户端不再自检远程清单。
- **服务端下发**：`POST /api/clients/{id}/update` 与批量接口从 `update_dir` 的本地 client 包构造指令，随 `apply` 的 `clients[].update` 下发；客户端收到 `CONFIG.update` 先版本门控，再走下载 → sha256 → 备份轮转 → fsync+rename 原子替换 → 重启 → 5s 存活判定 → 失败回滚；状态经 `STATS.update` 回报（`updating/updated/failed`），服务端版本对上即清指令，超 15 分钟记 `timeout`。没有远程回落。
- **工作流**：`docker.yml` 镜像推送成功后 POST Portainer stack webhook（`vars.DEPLOY_WEBHOOK`）；`release.yml` 生成 `dist/manifest.json` 随 Release 资产发布。

## 4. 通信优化与性能基线（`scripts/bench.sh`，基线见 `docs/bench-baseline.json`）

基线（v1.1，本容器 2027-01-01；pipe 默认 8192 B 且 `F_SETPIPE_SZ` 返回 EPERM）与修复后：

| 指标 | 基线（v1.1） | 修复后 | 结论 |
|---|---|---|---|
| 顺序新连接失败（`mode=port`，500 次 fresh） | 468/500（93.6%） | **0/500** | 池饥饿已修（C6） |
| https 新连接 502（200 次 fresh） | 92/200 | **0** | 借连接等待生效 |
| 64 并发突发失败 | 13–32 | **0** | 借出即对账 + notify_one |
| 64 并发 hold 失败 | 29 | **0** | 同上 |
| keep-alive p50 / p99（port） | 0.109 / 0.222 ms | 0.099 / 0.224 ms | 不退化 |
| 单流吞吐（port，1s / 16s） | 2495 / 3748 MB/s | 2474 / 3718 MB/s | 不劣化（±1%） |
| http 单流吞吐 | 2260 MB/s | 2494 MB/s | 略升 |

- **C6 池饥饿**：`ServerState::acquire()` 统一借连接——先试一次，池空则强制补池并 15ms 重试、2 秒预算；借出即 `reconcile_refill`（100ms 去抖）；客户端收 `NEED_WORK` 用 `notify_one()` 立即补池。
- **C7 就绪池死连接重试**：`probe_now()` 提交前非阻塞探测隧道侧；已死就绪连接丢弃、重借一次并重放首包，只重试一次，`errors` 不虚增。
- **C5 指标**：快照新增 `relay{splice_enabled,pipe_capacity,splice_conns,copy_conns}`、`clients[]{ready_conns,reuse_conns,borrow_hits,borrow_waits,borrow_timeouts,wait_ms_avg,wait_ms_max}`、`tunnels[]{reuse_hits,reuse_misses,splice_conns,copy_conns}`；控制台概览/客户端/隧道三页展示。
- 本容器 pipe 8 KiB 且 `F_SETPIPE_SZ` 被拒 → `splice_enabled=false`、走用户态 copy；生产机 pipe ≥64 KiB 时自动切 splice。明确不做：mux 回退、多连接分片、kTLS、io_uring、控制连接写合并、缓冲池化（理由见 `docs/spec.md` §12.4）。

性能实测（环回；机器上有其它负载，逐次波动 ±30%）：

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

- v1.1 直通路径（port/https/tcp）实现了 Linux 双向 `splice(2)`；但本容器 `F_SETPIPE_SZ` 被拒（无 CAP_SYS_RESOURCE），pipe 只有 8 KiB，一次 splice 最多搬 8 KiB → 系统调用受限在 ~1.08 GB/s（实测 1033–1099）。
- 因此加门控：启动探测 pipe 容量，≥64 KiB 才走 splice，否则退回 64 KiB `copy_buf` 循环；启动日志打 `data plane relay path splice=<bool> pipe_capacity=<n>`。
- 门控后 port 模式回到 1867–2578 MB/s；剩余差距来自环回 hop 数（3 跳），同机 2-hop 中继对照也在同一区间 → **P11「与裸转发差距 ≤5%」在环回上不成立，需在带宽受限的真实链路上复测**。
- pipe ≥64 KiB 的常规主机上 `splice=true`，零拷贝生效。

## 5. 与 spec 指标的差距（如实记录）

| spec 指标 | 状态 |
|---|---|
| P1 首字节 p50 ≤5 ms / p99 ≤20 ms | 达成（数据面 0.24/0.76 ms；curl 端到端 5.97/6.65 ms） |
| P2 新连接 0 额外 RTT | 达成（绑定直连零帧；乐观 ATTACH 不等确认） |
| P3 keep-alive 复用 | 达成（`mode=https` 端到端连接级复用；`mode=http` 复用池；集成测试断言 dial==1） |
| P4 单连接吞吐 ≥500 MB/s | 达成（port ~2 GB/s、https ~1.2 GB/s） |
| P5 内存 | 达成：128 空闲连接 9.1/7.3 MiB（目标 ≤60 MiB） |
| P6 空闲 CPU | 达成：0.00% |
| P7 / P9 页面加载 | 数据面自测 3 页 18×100KB：空载 4 ms → 并发大文件 11 ms（2.75×，未达 ≤2×） |
| P8 热生效 ≤1 s | 达成 |
| P10 16 流 ≥8× 单流 | 环回单流已 ~3 GB/s，环回无法验证聚合比 |
| P11 port 与裸转发差距 ≤5% | **环回上不可测**（见上）；splice 已按 pipe 容量门控 |

## 6. 未实现 / 已知问题

1. **kTLS 未做**：`mode=https` 在边缘是 rustls 用户态加解密（~1.2 GB/s，45% 直连）；kTLS 才能让加密连接也走 splice。
2. **ACME 自动证书、QUIC 传输、P2P 打洞**：路线图（`docs/design.md` §12）。
3. **`splice` 依赖 pipe 容量**：容器/受限环境下自动退回 copy 循环（有启动日志可查）。
4. **统计口径**：`requests` 仅 `mode=http` 计数；`https/tcp/port` 只记字节与并发连接。
5. **控制台**：功能与渲染已验证（截图 + DOM 文本），未做浏览器自动化交互回归。
