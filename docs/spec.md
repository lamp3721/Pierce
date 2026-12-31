# Pierce 规格说明（SPEC v1.0）

> 接口字段以 `docs/contracts.md` 为准；线协议细节见 `docs/protocol.md`；设计取舍见 `docs/design.md`；
> frp 对照见 `docs/frp-analysis.md`。本文是**需求 → 指标 → 验收**的权威口径。

## 1. 背景与目标

现状：用 frp 的多线程模式（control 连接 + work 连接池 + yamux 多路复用）做内网穿透。
问题：frp 的 HTTP 代理每个请求取一条 work 连接、由客户端现拨内网（`server/proxy/proxy.go:154`、`server/proxy/http.go:109`），
内网侧无连接复用；多域名站点要额外维护 vhost 与证书；一条 yamux 连接上所有流共享 TCP 拥塞窗口。

目标：**自研 Pierce —— 一个公开端口跑网关，按域名/SNI 把流量路由到内网多个服务，网页打开要快。**

非目标（v1）：UDP、P2P 打洞（类 frp xtcp）、STCP 私密访问、多租户计费、插件体系。

## 2. 需求

| 编号 | 需求 | 验收 |
|---|---|---|
| R1 | **单端口网关**：一个公开端口（默认 :8443）按 SNI/Host 路由到多个内网服务 | 同一端口、同一证书体系下 2 个域名分别落到 2 个内网站点 |
| R2 | **四档隧道模式**：`port`(端口直达，独占端口) / `tcp`(SNI 透传) / `https`(终止后字节直通，默认) / `http`(L7 转发) | 四档各有一条端到端用例 |
| R3 | **网页打开快**：无多余握手、连接复用、零拷贝、流式转发 | 见 §7 指标，全部实测记录在 `docs/e2e.md` |
| R4 | **管理面**：登录、客户端、隧道、证书、实时流量 | React 控制台全流程可用，SSE 2s 刷新 |
| R5 | **部署简单**：服务端 `pierced` 拉起 `pierce-server`；客户端单二进制 `pierce-client` + TOML | 两条命令起全栈 |
| R6 | **安全**：控制面 JWT+bcrypt；隧道 token；TLS 证书可托管在边缘或留在内网 | 未授权访问被拒；私钥可不出内网（`mode=tcp`） |
| R7 | **热生效**：改隧道/客户端/证书不需要重启进程 | 控制台改配置后 1s 内生效 |

## 3. 架构与模块边界

```
React 控制台 (web/)  ──REST+SSE──▶  pierced (go/)  ──unix NDJSON──▶  pierce-server (rust/)
                                                                          ▲  TCP :7000（client 出站）
                                                                   pierce-client (rust/) ──▶ 内网服务
```

| 组件 | 边界 |
|---|---|
| `pierce-server` (Rust) | 只做数据面：嗅探 → 路由 → 借连接 → 搬字节；状态全在内存；配置只来自 `apply` |
| `pierce-client` (Rust) | 只做出站：control + 空闲 work 池；收 `ATTACH` 才 dial local |
| `pierced` (Go) | 只做控制面：SQLite 是唯一真相、JWT、进程监督、统计聚合、托管静态产物 |
| `pierce-console` (React) | 只消费 REST + SSE，无业务逻辑 |

数据面抽象只有一个：**`open(tunnel) -> Conn`**（socket 工厂）+ 借还池（空闲 / 已附着可复用）。
四档模式只是「拿到这条 Conn 之后怎么用」：端口直达、透传、终止后直通、解析后转发。

## 4. 接口

- 线协议：`contracts.md` §1（帧表、pool 生命周期、mux 可选）、`protocol.md`（时序、状态机、错误码、超时）。
- 控制口：`contracts.md` §3（`apply` / `stats` / `ping` / `shutdown`，NDJSON）。
- REST：`contracts.md` §4（`/api/auth/*`、`/api/tunnels`、`/api/clients`、`/api/certs`、`/api/overview`、`/api/events`）。
- 配置：`contracts.md` §5（`pierced.toml`、client TOML）。

## 5. 数据模型（SQLite）

| 表 | 字段 |
|---|---|
| `users` | id, username(uniq), password_hash(bcrypt), created_at |
| `clients` | id, name, token_hash, created_at |
| `tunnels` | id, name(uniq), client_id, mode, domains(json), path_prefix, local, enabled, created_at, updated_at |
| `certs` | id, domain, cert_path, key_path, not_after, created_at |
| `settings` | key, value（jwt_secret 等） |

运行态（在线、字节数、请求数、空闲连接数）**不入库**，全部来自 Rust 的 `stats` 事件，只保留 60 点 2s 环形序列给趋势图。

## 6. 关键决策（ADR）

| # | 决策 | 理由 |
|---|---|---|
| D1 | 数据面只有 `pool`（用了就补的连接池）；v1.1 起 **mux 已删除** | 无跨连接队头阻塞、大文件不饿死页面请求、1:1 可 `splice` 零拷贝；frp 的 `poolCount` 只在 `tcpMux=false` 生效（`client/connector.go:141-149`） |
| D2 | **边缘默认不解析 HTTP** | 省掉 h2↔h1.1 转换与 hop-by-hop/chunked/Upgrade 的实现与 bug 面；CPU、延迟都更低 |
| D3 | 三档模式 `tcp`/`https`/`http`，默认 `https` | 证书归属与功能按需选择：内网有证书→透传；内网只有 HTTP→终止直通；要 h2/path/XFF→L7 |
| D4 | Rust 数据面 + Go 控制面 + React 控制台 | 转发热点给 Rust（tokio 多线程、零拷贝）；管理面给 Go（生态与开发效率）；控制台独立构建、由 Go 托管 |
| D5 | 单端口兼作隧道入口（TLS ALPN `pierce/1`，v1.1 落地） | 防火墙只开一个口；与浏览器 ALPN 分流，不影响正常 HTTPS |
| D6 | 控制面与数据面用 unix socket NDJSON 解耦 | Go 不碰字节；Rust 不碰持久化；两侧可独立重启 |
| D8 | **`mode=port` 端口直达**：服务端独占绑定 `bind_port`，accept 即借 work 连接搬字节，不嗅探不解析；支持 1:1 映射任意内网端口（80/443/22/3306） | 端口映射类需求不该被迫走网关路由；这是最快路径，也是 frp `tcp` 类型的等价物 |
| D7 | **直连优先，零握手**：单隧道客户端 = 绑定直连（work 连接预拨内网、网关直接 splice、零帧）；多隧道 = 乐观 ATTACH（不等确认就转发首包）；删除 `ATTACH_OK`/`ATTACH_ERR` | 每新建浏览器连接省 1 个 RTT；单客户端单服务时整个系统退化成一个端口转发器 |

## 7. 性能指标与验收（实测记录到 `docs/e2e.md`）

测量环境：本机环回（12 核），`pierce-server` / `pierce-client` release 构建，`mode=https` 与 `mode=http` 各测一遍。

| 编号 | 指标 | 目标 |
|---|---|---|
| P1 | 首字节延迟（1KB 响应，经隧道，已预热） | p50 ≤ 5 ms，p99 ≤ 20 ms |
| P2 | 新浏览器连接的首字节额外开销 | **0 额外 RTT**：绑定直连 = 零帧直通；多隧道 = 乐观 ATTACH（不等确认） |
| P3 | 内网 keep-alive 复用（`mode=http`） | 连续 2 个请求，客户端 `dial` 次数 == 1 |
| P4 | 吞吐（单连接，环回） | ≥ 500 MB/s；16 并发 ≥ 2 GB/s 或到本机上限 |
| P5 | 空闲内存（128 条空闲连接） | RSS ≤ 60 MiB |
| P6 | 空闲 CPU | < 1% |
| P7 | 20 资源 × 100 KB 页面加载（经隧道） | ≤ 300 ms（环回） |
| P8 | 配置热生效 | `apply` 后 ≤ 1 s 生效，不断已有连接 |
| P9 | **多页面并发**：3 个页面（各 6 连接 = 18 并发）+ 1 个大文件下载同时进行 | 页面加载时间相对空载劣化 ≤ 2×；大文件不吃死小请求 |
| P10 | 单流 vs 16 流吞吐（环回） | 16 流 ≥ 8× 单流（证明池能聚合带宽） |
| P11 | **端口直达**（`mode=port`）吞吐 | 与裸 TCP 转发差距 ≤ 5%（v1.0 为 79%，v1.1 用 `splice` 零拷贝补齐） |

### 7.1 快路径清单（「用尽一切办法加快传输速度」）

| 层 | 手段 |
|---|---|
| 协议 | 零握手（绑定直连 0 帧；乐观 ATTACH 不等确认）；控制面不参与数据面 |
| 拷贝 | **Linux 双向 `splice(2)` 零用户态拷贝（v1.1 硬要求）**；其他平台 `copy_buf` + 64 KiB 复用缓冲 |
| 内核 | `TCP_NODELAY`、`TCP_QUICKACK`、backlog ≥ 4096、`SO_REUSEPORT` 每核 accept loop、内核自动调优 socket 缓冲、建议开启 BBR |
| TLS | TLS 1.3 + session tickets；`mode=https` 只宣告 http/1.1；kTLS 零拷贝（路线图） |
| 调度 | tokio 多线程 runtime；统计原子计数不拿锁；空闲连接不预分配缓冲 |
| 建连 | 客户端启动即建满 `pool_target`(32)；补池与转发并行；单隧道时预拨内网（就绪池） |
| 并发 | **池大小 = 并发连接数**：一个页面（h1.1）约 6 条连接，默认 32 条覆盖 ~5 个页面并发；不够时 `NEED_WORK` 自动补到 `pool_max`(128) |
| 可选 | `mode=http` 可加 gzip/brotli（文本省 70% 字节）；QUIC 传输（UDP 可用时，路线图） |

## 8. 测试计划

| 层 | 内容 |
|---|---|
| Rust 单测 | 帧编解码/非法帧、路由匹配（通配、最长前缀）、池借还、流控 |
| Rust 集成 | (a) `tcp` 透传 (b) `https` 终止直通 (c) `http` L7 + 复用 (d) 控制口 `apply` 热生效 + stats 增长 (e) 池补足 |
| Go 单测 | 登录成功/失败、隧道 CRUD、客户端 token 只返回一次、无 Rust 进程时 overview 仍 200 |
| Web | `npm run build` 成功；dev 下 mock 预览 |
| 端到端 | `scripts/e2e.sh`：起全栈 → 建客户端/隧道/证书 → 两个域名同一端口访问两个内网站点 → 记录 P1–P8 实测值 |

## 9. 里程碑与状态

| 里程碑 | 产出 | 状态 |
|---|---|---|
| M1 分析与设计 | `docs/frp-analysis.md`、`design.md`、`protocol.md`、`contracts.md`、本文件 | 完成 |
| M2 Rust 数据面 | `rust/`（`pierce-server` / `pierce-client` 两个二进制、四档模式、控制口、集成测试） | 进行中 |
| M3 Go 控制面 | `go/pierced`（REST+JWT+SQLite+supervisor+SSE） | 完成（build/test/race 通过） |
| M4 React 控制台 | `web/pierce-console`（登录/概览/客户端/隧道/证书） | 进行中 |
| M5 端到端验收 | `scripts/e2e.sh`、`docs/e2e.md`、P1–P8 实测 | 待 M2/M4 |

## 10. 对 `protocol.md` §13「待确认约定」的裁定

| # | 裁定 |
|---|---|
| 1 | `flags` 保留置 0；未知 `type` 记 warn 并忽略该帧；**错模式帧**（pool 模式收到 OPEN/DATA/WINDOW/CLOSE）判协议错误，`GOAWAY` 后断连 |
| 2 | JSON 帧 ≤ 65536 字节；`WINDOW` 必须 4 字节、`PING/PONG` 必须 8 字节、`DATA` ≤ 32768；违反即协议错误 |
| 3 | `ATTACH` 后必须等 `ATTACH_OK` 才发裸字节（不流水线）；该连接此后不再有帧，也不再有 PING |
| 4 | 55s/90s 空闲保活**只适用于未附着连接**；已附着连接无心跳（由两端 TCP 语义决定） |
| 5 | 超时：握手 5s、写 10s、上游响应头 60s、嗅探 5s、`STATS` 5s |
| 6 | control 判死 45s（3×`heartbeat_sec`）、重连退避 1s→30s：**回填契约 §1** |
| 7 | `NEED_WORK.count = pool_target - idle`；去抖 ≤ 1 次/秒；`idle + inflight ≤ pool_max` |
| 8 | `GOAWAY.reason` / `CLOSE.reason` 取值表按 protocol.md；`ATTACH_ERR` 映射 HTTP `502` |
| 9 | 同 `client_id` 新 control 登录**抢占**旧的（旧连接收 `GOAWAY{reason:"replaced"}`）；超过 `pool_max` 回 `HELLO_ERR{code:"too_many"}` |
| 10 | 通配域名只匹配左侧单标签；`path_prefix` 按路径段边界匹配；仅 `mode=http` 生效 |
| 11 | 转发保留原始 `Host`；`Via` 追加 `1.1 pierce`；ALPN 偏好：`pierce/1` > `h2` > `http/1.1`；`mode=https` 只宣告 `http/1.1` |
| 12 | `pierce/1` 入口用 `default_cert`（无则自签）；客户端默认不校验证书链，可选指纹固定 |
| 13 | `CONFIG` 帧字段改为 `mode`（`http`/`https`/`tcp`，缺省 `https`），client TOML 同步改 `mode`（**已更新契约**） |
| 14 | `HELLO_OK` 增加 `stream_window`（仅 mux 用），客户端不再需要本地配置（**已更新契约**） |
| 15 | §2 措辞修正：pool 模式「取空闲连接」；mux 模式才按「在飞流最少」（**已更新契约**） |
| 16 | 每隧道复用池上限以 `http_idle_per_tunnel=32` 为准；`pool_max=128` 是单客户端 work 连接总数上限（**已更新契约**） |
| 17 | 内存预算：**空闲未附着连接不预分配读写缓冲**，附着后按需分配；默认 32 条池 → 稳态 < 5 MiB/客户端 |

## 11. v1.1「优化 + 优雅」清单（本轮目标）

| 项 | 内容 | 验收 |
|---|---|---|
| O1 | 直通路径（port/https/tcp）双向 `splice(2)` 零拷贝 | P11：port 吞吐与直连差距 ≤ 5% |
| O2 | 同端口隧道入口：网关 TLS ALPN `pierce/1`；未配 `default_cert` 时启动自动生成自签证书；client `tls = true` | e2e 新增用例：只用 18443 一个端口完成客户端接入 + 四档模式 |
| O3 | **删除 mux**：`mux.rs`、`transport` / `stream_window` 字段、相关分支 | 代码量下降；`grep -r transport rust/ go/` 为空 |
| O4 | 结构优雅：`gateway.rs`（40KB）拆成 sniff / tls / router / forward；池收敛为一个 `Pool` 结构（就绪/空闲/复用三态） | `cargo clippy -- -D warnings`、`cargo fmt --check`、`go vet`、`tsc --noEmit` 全绿 |
| O5 | 热路径无 `unwrap()`/`panic!`；错误统一 `PierceError` 枚举 | clippy 断言 + 抽查 |
| O6 | 文档：根 `README.md`（一页讲清 + 快速开始 + 架构图 + 目录索引）；`Makefile`（build / e2e / dev） | 新人按 README 三条命令起得来 |
| O7 | 补齐验收：P5 内存、P6 CPU、P3 复用断言 | `docs/e2e.md` 更新实测 |
