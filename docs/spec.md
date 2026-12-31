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

---

## 12. 通信优化（服务端↔客户端数据面量化设计）

目标：在不改四档模式行为、热生效、控制台 API 的前提下，用实测数据找「网页打开快」的真实瓶颈。
方法：`bash scripts/bench.sh` 一条命令跑完全部指标并写出 `tmp-bench/baseline.json`（本容器实测，构建 `pierce-server` `77e65c7e` / `pierce-client` `e4ca582e`）；本次基线原样存档于 `docs/bench-baseline.json`，后续改动用同脚本对比。

### 12.1 基线（v1.1 / 本容器，2027-01-01）

环境：同机环回、12 核（与其他会话共享）、Linux 容器；**pipe 默认 8192 B 且 `F_SETPIPE_SZ` 返回 EPERM**。
脚本：`scripts/bench.sh`（起后端 + `pierced` + 两个客户端：`direct` 单隧道绑定直连 `mode=port`，`multi` 双隧道 `mode=http` + `mode=https`），
辅助程序：`scripts/bench/{backend,loadgen}.go`、`scripts/bench/{prof,splice_bench}.c`、`scripts/bench/{ctl,profdelta}.py`。
重复性：同一构建连跑 4 次，keep-alive 延迟 p50 0.098–0.109 ms、单流吞吐 2.24–2.50 GB/s、500 并发 RSS ±5%；`burst64` 的失败数 13–32（竞态型，见 C6）。
本节所有数字都是**该容器环回的对比基线**，不是生产绝对性能。

| 指标 | 基线值 | 说明 |
|---|---|---|
| 小请求延迟（`mode=port`，keep-alive，1 连接） | **p50 0.109 ms / p99 0.222 ms**，7.9k rps | 纯转发路径 |
| 小请求延迟（`mode=http` L7，keep-alive） | p50 0.124 ms / p99 0.249 ms，7.0k rps | 多 10–20 µs/请求 |
| 小请求延迟（`mode=https` TLS 终止，keep-alive） | p50 0.109 ms / p99 0.214 ms，8.0k rps | 复用连接时 TLS 几乎零成本 |
| 新连接延迟 p50/p99（`mode=port`，500 次顺序 fresh） | p50 0.245 ms / p99 0.359 ms，**但 468/500 失败（EOF）** | 失败由池饥饿造成（C6） |
| 新连接（`mode=https`，200 次 fresh） | p50 2.46 ms，**92/200 回 502** | 502 是借连接失败（C6） |
| 并发 burst：64 新连接 @ `pool_target=32` | **13–32 个失败**，p99 2.7–48.6 ms | `pool_target=64` 时 0 失败、p99 2.9–10.6 ms |
| 并发连接 100（hold，64 KiB 预热数据） | server 24.4 MB / direct-client 20.6 MB（全进程 72.9 MB） | 100/100 成功 |
| 并发连接 500（hold） | server 61.5 MB / direct-client 56.7 MB（全进程 148.2 MB） | 500/500 成功（需 `pool_target=500,pool_max=600`） |
| 每活跃连接增量内存（100→500） | 合计 **188 KB/连接**（server 92.6 + client 90.2 + 其它） | 2×64 KiB 读缓冲 × 两个进程 ≈ 256 KB 分配，按页触达 ~183 KB |
| 并发 burst 后 RSS（500 关闭后） | server 43.7 MB（比 100 连接时 21.3 MB 多 **22 MB 未归还**） | glibc arena 保留已释放的 64 KiB 缓冲 |
| CPU（conc=32 keep-alive 3s，port） | server **103.7%** / client **103.3%**，45.3k rps，0 错误 | 每请求固定开销占主导 |
| 空闲 CPU / 空闲 RSS | server 0.3%、~19 MB；client 0.0% | |
| 单流吞吐（`mode=port`，256 MiB） | **2.50 GB/s** | 16 流聚合 **3.75 GB/s** |
| 单流吞吐（`mode=http` / `mode=https`，128 MiB） | 2.26 GB/s / 1.17 GB/s | https 加密侧用户态拷贝 |
| 每连接系统调用（1 KB 请求+响应，server / client） | server recv 5.22 + send 3.00 + epoll 5.53；client recv 4.00 + send 2.97 + epoll 4.09 | 含 accept/连接建立/关连接 |
| 每 MiB 系统调用（64 MiB 单流，每个进程） | **recv 16–18.5 + send 16–17.4**（64 KiB/次），epoll_wait 6–15/MiB，splice **0** | 两个进程合计 ~33 recv + 33 send/MiB |
| 每连接内存分配（fresh，server / client） | server **37.6 次 / 138.6 KB**；client **29.3 次 / 134.5 KB** | 主要来自 2×64 KiB 缓冲（占 256 KB 中的 2×64 KiB×2） |
| 内存拷贝（端到端） | **4 次/字节**（每跳 read 内核→用户 + write 用户→内核，共两跳）；splice 路径 0 次 | 本机 splice 被禁用，永远走 copy |
| 微基准 | copy 64 KiB **2.6–3.0 GB/s**；splice 8 KiB pipe **1.1 GB/s**；pipe2+fcntl+2close **4.85 µs**；dup×2+close **0.96 µs**；malloc64K+free 19 ns | 验证代码「pipe < 64 KiB 时禁用 splice」是对的 |
| 池预热（启动 connect 数） | direct 65 次（1 control + 32 work + **32 本地预拨**）；multi 33 次（0 本地预拨） | 绑定直连确实把内网拨号提前到启动期 |
| HTTP 复用命中（`mode=http`） | 200 个请求 / 1 条浏览器连接 → **connect()=1**（199 次复用，99.5%）；50 条新浏览器连接 → **connect()=0**（100% 复用） | 复用池工作正常，无需改 |
| 控制面写系统调用（空闲 6 s） | server：`write` 8 次（每 2 s 一行 stats = 行+`\n` 两次 write → 1.33 次/s）；client 控制帧 `send` 1 次/6 s（另有 28 次非 socket `write`，运行时唤醒） | 控制面写合并上限 ≈ 0.67 次/s |
| 一次 `apply` 的控制面写 | server `write` 6 次（日志行 + CONFIG） | |

### 12.2 条目与判定

| # | 条目 | 判定 | 优先级 |
|---|---|---|---|
| C6 | 池饥饿：借连接同步失败 + `NEED_WORK` 去抖 1 s + 客户端 200 ms 补池 | **必须修**（当前最大瓶颈：93.6% 顺序新连接失败） | **P0** |
| C7 | 就绪池死连接重试（契约 §1.2.A 要求「重试一次」，代码缺失） | **必须修**（本地空闲断连场景 1.3% 请求 EOF） | **P0** |
| C5 | 指标可见（`StatsSnapshot` 增补池命中/等待/splice/复用字段） | 做（让 C6/C7 可证伪） | **P1** |
| C4 | 连接复用与预热 | 复用已达标（99.5%–100%）；预拨有效；**只需修 C6 的补池触发** | P1（并入 C6） |
| C1 | relay 原语 / splice / pipe 池化 | 保持现状（本机 splice 不可用；copy 已 2.5 GB/s；pipe 池化仅省 ~4.85 µs/连接） | P3（仅 splice 主机可做） |
| C3 | 缓冲池化 | **不做**（malloc 19 ns；稳态 RSS 由活跃连接 2×64 KiB 决定，池化不减） | — |
| C2 | 控制连接写合并 | **不做**（控制面合计 ≈ 1.3 次 write/s） | — |

### C6（P0）池饥饿：借连接同步失败 + 补池去抖 1 s + 客户端 200 ms 补池

**现状证据**
- 借连接**没有等待**：`rust/src/server/pool.rs:367` `Pool::borrow` 只做 `pop_ready`/`pop_idle`（`pool.rs:317-362`），空池立即返回 `Err(PierceError::NoIdle)`；`gateway/mod.rs:202` `passthrough()` 与 `ports.rs:92` `handle_conn()` 拿到 `Err` 直接关/回 502，没有 `http` 路径的等待逻辑（对比 `gateway/forward.rs:261` `checkout()`：最多等 `ATTACH_WAIT=2s`、每 15 ms 重试并 `maybe_replenish(force=true)`）。
- 补池触发太晚且被去抖：`server/mod.rs:630` `maybe_replenish` 仅在 `idle < pool_low(8)` 或 `force` 时发 `NEED_WORK`，且受 `pool.rs:460` `allow_need_work(..., 1000 ms)` 限制——**每个客户端最多 1 次/秒**；`count = pool_target - idle`。借出 1 条时 `idle` 从 32 降到 31 仍 ≥8，不会补；跌到 7 才补一次，而补池在 1 s 内只能触发一次。
- 客户端补池是 200 ms 轮询：`client.rs:781` `pool_worker_supervisor` 只在 `work_notify` 或 `sleep(200ms)` 时醒来；`attached` 的 slot 要等它下次轮询才被剔除并补新 worker（`client.rs:798-821`），direct 模式还在每条新 work 连接上重拨 local（`client.rs:948` `direct_relay`）。
- 实测：顺序 500 次新连接 **468 次 EOF**（46.8 次/s 的池消耗超过 ~24–32 条/s 的补池速度，0.5 s 内打空）；64 并发 burst 在 `pool_target=32` 下 **13–32 个失败**、p99 2.7–48.6 ms，`pool_target=64` 时 **0 失败**；`mode=https` 顺序 200 次新连接 **92 次 502**（`passthrough` 的 http_fallback）；`mode=http` 因为 `checkout()` 有等待，40 并发 **0 失败**（p99 2.3 ms）；`hold 64` 在 `pool_target=32` 下 35 成功 / 29 失败。调 `pool_low=24` 不影响失败（32→31 次失败），只把 p99 从波动区间拉到 1.5–8.6 ms——**根因是借连接不等待 + 补池被 1 s 去抖，不是水位线**。

**改法**
1. `pool.rs:367` `borrow()` 增加可选等待：`pool.rs` 新增 `borrow_wait(client_id, tunnel, mode, timeout)`（`timeout` 默认 2 s，与 `forward.rs:39` 一致）：空池时发 `NEED_WORK`（见 2）并 `sleep(5–15ms)` 重试；`gateway/mod.rs:202`、`ports.rs:92` 改调它（`http` 的 `checkout` 也改用它）。
2. 补池触发改为「每次借出后对账」：`server/mod.rs:630` `maybe_replenish` 的阈值从 `idle < pool_low` 改为 `idle + inflight_refill < pool_target`（即 `diff = pool_target - idle - inflight`，`inflight` 由 server 记录在 `ClientSlot`），去抖窗口从 1000 ms 降到 100 ms（`pool.rs:460` `allow_need_work` 参数或新增字段）；同一个对账结果可以合并发送（`count=diff`），不会造成 NEED_WORK 风暴（每秒最多 10 条 control 帧，见 C2 实测余量）。
3. 客户端补池去轮询化：`client.rs:907`/`1000` 设置 `slot.attached=true` 时 `state.work_notify.notify_waiters()`（`work_conn_loop` 结束也 notify），让 `pool_worker_supervisor` 立即剔除并补 worker；把 `client.rs:839` 的 `sleep(200ms)` 仅留作兜底。
4. 绑定直连预拨保持；`pool_target` 不变（32）；`pool_low` 保留为配置兼容项（`pool_low` 仅作为「提前补池」的附加阈值，不再决定错误率）。

**预期收益（量化）**
- 顺序新连接 500 次：468 失败 → **0 失败**；新连接 p99 0.36 ms → 目标 ≤1.5 ms（多出的等待只发生在池瞬时为空时，正常预拨命中 0 等待）。
- `mode=https` 200 次新连接：92 次 502 → **0**；`mode=http` 40 并发维持 0 失败、p99 ≤2.3 ms。
- 64 并发 burst @ `pool_target=32`：13–32 失败 → **0 失败**（多出的 32 条在 1 次 `NEED_WORK` + HELLO + 预拨后到达，预计 p99 ≤10 ms；若要求硬上限则调 `pool_target`）。
- 失败等待成本：每次补池 = control 帧 1 次 + 客户端 TCP 连接 + HELLO（`client.rs:855` `work_conn_once`）≈ 0.5–1 ms（实测 burst `pool_target=64` p50 2.2–2.5 ms 含 64 条并发建连），可接受。
- 回调侧风险：`pass` 路径的 `StreamGuard`/`active_streams` 计数在等待期间不增加，不污染活跃流指标。

**风险与回滚**
- 等待会占用浏览器连接最多 2 s；下游 `mode=port/https/tcp` 的等待逻辑与 `http` 对齐即可，超时行为与 `http` 现状（502/关连接）一致。
- `NEED_WORK` 频率从 ≤1/s 提到 ≤10/s：控制面每帧 ~60 B，流量 <1 KB/s（C2 实测控制面余量充足）；若担心，用 `inflight` 去重（已有 `allow_need_work` 可保留 100 ms 下限）。
- 回滚：`borrow_wait` 超时设为 0 即退化为现状；对账阈值可用开关（`pool_low` 语义保留）回退。

**验收指标**
- `scripts/bench.sh`：`lat_port_fresh_errors = 0`、`lat_https_fresh_errors = 0`、`burst64_default_errors = 0`、`hold64_default_fail = 0`（或 ≤ 实际池外排队，不得为 EOF/502）；keep-alive p50 不劣化 >5%（≤0.115 ms）；`e2e.sh` 全过。
- 新增 C5 指标：`borrow_waits` 只在池空时增长，稳态 keep-alive 负载下为 0。

### C7（P0）就绪池死连接重试（契约 §1.2.A 未实现）

**现状证据**
- 契约 §1.2.A：「失败（对端已关 / 写错）→ 丢弃该连接，取池中下一条重试一次（仅当首包尚未发出）」；`gateway/mod.rs:202` `passthrough()` 与 `ports.rs:92` `handle_conn()` **没有重试**：`relay()` 返回就结束，浏览器连接已被关/对端已收 EOF。
- 客户端预拨的 local 连接在就绪池里等待期间，本地服务可能先关掉空闲连接（Go `http.Server.ReadHeaderTimeout=10s`、nginx `keepalive_timeout 5s` 等都会这样）。实测把后端 `ReadHeaderTimeout` 设为 10 s、池里 500 条预拨连接闲置超过 10 s 后再打 32 并发 keep-alive 负载：**1827/137k 请求 EOF（1.3%）**；去掉后端超时后错误归零（0/150k）。这说明问题真实存在且只在「就绪池连接寿命 > 本地服务空闲超时」时暴露，平时被 C6 的饥饿掩盖。
- `client.rs:948` `direct_relay` 在首字节前只处理 PING；local 被关时 `relay()` 直接结束并关闭 work 连接，server 侧看到 work conn EOF 后只会把浏览器连接关掉。

**改法**
- 在 `gateway/mod.rs:202` / `ports.rs:92` 的 `relay` 前记录「已转发字节数」==0（`relay` 返回 `(a_to_b, b_to_a)`，首包语义=浏览器→隧道方向尚未写出任何字节；对 `mode=port/https/tcp` 即 `a_to_b + prefix 长度 == 0`）：若 `a_to_b == 0` 且未超时，`drop(lease)` 后重新 `borrow` 一次并重放已缓存的浏览器首包（`PrefixedStream` 已经保留 prefix；`relay` 内部把 prefix 写失败/对端关闭时返回 0）。`http` 路径已有一次重试（`forward.rs:404/437` 的 `can_retry`），保持不变。
- 就绪池侧更早发现：`Pool::borrow` 取到 Ready 连接后，可做一次非阻塞健康检查不可靠（TCP 不通知半关）；因此「重试一次」是正解，成本只在罕见失效时多一次 borrow + 首包重放（≤4 KB）。
- `client.rs:948` direct 模式同样对「就绪但本地已关」重拨：`direct_relay` 在首包前读到 EOF 时，向 server 侧发 `GOAWAY`？不需要：server 侧重试已覆盖；客户端只需按现有逻辑关闭并补新连接（C6 的 notify 会立即补）。

**预期收益**
- 本地服务空闲超时场景（10 s）下 500 次新连接：**0 失败**（原来 1.3%–100% 取决于闲置时间）；稳态 p50 不变（多一次 borrow 命中在 Ready/Idle 池里，**0 额外 RTT**）。
- 不会掩盖真正的「内网服务宕机」：重试只发生一次，随后仍按 502/关连接。

**风险与回滚**
- 只对幂等语义安全：`mode=port/https/tcp` 是字节流，首包未到达内网前重试不会重复副作用（与契约一致）；`http` 的 GET/HEAD 重试已有；`mode=tcp` TLS 握手首包被重放，字节级一致。
- 需要谨慎处理 `PrefixedStream` 的 prefix 重放与 `StreamGuard` 计数（重试不重复计 `active_streams`）。
- 回滚：`retry_once` 常量置 0。

**验收指标**
- 新增 bench 场景「后端空闲超时 10 s 后再打 64 并发 fresh」：失败数 = 0（当前为数十个 EOF）。
- 常规 fresh 500 失败数不因重试掩盖 C6 的问题（C6 仍需修：等待超时仍返回 502/EOF，计数 `errors` 不虚降）。

### C4 连接复用与预热（数据支持现状，结论并入 C6）

**现状证据**
- 启动预拨：`client.rs:948` `direct_relay` 在 HELLO_OK 后立即 `dial_local`；实测 direct 启动 connect=**65**（1 control + 32 work + 32 local），multi 启动 connect=**33**（0 local）——绑定直连确实省掉发送首包时的内网握手。
- HTTP 复用池：`pool.rs:432` `take_reuse`（LIFO、60 s、检查 closed）与 `pool.rs:444` `put_reuse`（上限 `http_idle_per_tunnel=32`），由 `forward.rs:261` `checkout()` 优先取用、`PooledBody::drop` 归还。实测 200 个顺序请求 → client `connect()` 仅 **1** 次（99.5% 复用）；50 条**新浏览器连接** → connect **0** 次（100% 复用，连内网 TCP 都不重拨）；`mode=http` keep-alive p50 0.124 ms 与 port 0.109 ms 仅差 15 µs。
- 池参数：`pool_target=32`（池大小=并发连接数，见 §7.1）；`pool_low=8`、`pool_max=128` 已有 per-client 覆盖（`ClientCfg.pool_target/pool_max/direct`，`server/mod.rs:69-88`）。`pool_low=24` 实测只改善 p99（1.5–8.6 ms 波动），**不减少失败**（32→31）。
- 问题在借出/补池（C6），不在复用/预拨；复用池与预拨保持不动。

**改法**
- 不改复用池与预拨逻辑；C6 的「借出后对账」顺带保证缺货时提前补；如需要，`pool_low` 默认值可提升到 `max(8, pool_target/4)`（32→8 不变，64→16；纯配置默认值，无代码逻辑变化）。

**预期收益 / 风险 / 验收**
- 见 C6；C4 不单独引入风险；验收：`prof_reuse_multi_connect` 仍 ≤1/200 请求、`prof_reuse_fresh50_multi_connect = 0`、`prof_startup_connect_direct_client = 65±2`（预拨不被破坏）。

### C5（P1）指标可见：`StatsSnapshot` 增补字段

**现状证据**
- `stats.rs:10-34` 每隧道只有 `rx_bytes/tx_bytes/requests/errors/active_streams/dial_errors`；`pool.rs:513-528` 客户端只有 `work_conns/idle_conns`（`ready` 与 `reuse` 都不单列，`reuse` 甚至不进 snapshot）；`relay.rs` 的 splice/copy 分支没有计数；`pool.rs:367` 的借出路径/等待（C6 后会新增）没有计数。现在无法从 API 证明 C6/C7 是否生效（只能靠 bench 的 LD_PRELOAD 数 connect/recv/send，见 §12.1）。

**改法（精确 JSON，全部服务端可观测，无需改 §1 帧协议）**
新增字段只做**加法**，Go 的 `supervisor.StatsSnapshot`（`go/internal/supervisor/types.go:52`）同名字段镜像、`api/dto.go` 透传到 `/api/overview`；控制台在「客户端」「隧道」页展示命中率/等待，在概览显示 relay 模式：

```json
{
  "ts": 1767225600,
  "uptime_sec": 1234,
  "gateway_listen": "0.0.0.0:8443",
  "tunnel_listen": "0.0.0.0:7000",
  "active_streams": 3,
  "relay": {
    "splice_enabled": false,
    "pipe_capacity": 8192,
    "splice_conns": 0,
    "copy_conns": 1234
  },
  "clients": {
    "home": {
      "online": true, "remote_addr": "1.2.3.4:5555", "connected_at": 1767225000,
      "work_conns": 32, "idle_conns": 31,
      "ready_conns": 0, "reuse_conns": 2,
      "borrow_hits": 1280, "borrow_waits": 3, "borrow_timeouts": 0,
      "wait_ms_avg": 0.8, "wait_ms_max": 4.2
    }
  },
  "tunnels": {
    "web1": {
      "rx_bytes": 1024, "tx_bytes": 2048, "requests": 12, "errors": 0,
      "active_streams": 1, "online": true, "error": "",
      "reuse_hits": 199, "reuse_misses": 1,
      "splice_conns": 0, "copy_conns": 12
    }
  }
}
```

字段口径（计数器位置）：
- `relay.splice_enabled` / `pipe_capacity`：启动时读 `splice::usable()` / `splice::pipe_capacity()` 写一次（`server/mod.rs:226-230` 已有日志，顺带暴露）；`splice_conns` / `copy_conns`：`relay.rs:59` 分支处按 `mode` 与 tunnel 累加（`StatsStore` 里加 `AtomicU64`）；`clients` 无隧道维度的全局值放 `relay`。
- `clients[x].ready_conns` / `reuse_conns`：`Pool::snapshot`（`pool.rs:513`）从 `slot.ready.len()` 与 `reuse` map 里取；`reuse_conns` 可按 client 聚合其隧道复用池。
- `clients[x].borrow_hits`：`Pool::borrow` 中直接命中 Ready/Idle/Reuse（不等待）的计数；`borrow_waits`：空池进入等待的次数（C6 后）；`borrow_timeouts`：等待超时次数；`wait_ms_avg`/`wait_ms_max`：等待时长（毫秒，用 `AtomicU64` 存微秒和/最大值，snapshot 时换算）。
- `tunnels[t].reuse_hits`：`Pool::take_reuse` 命中有效条目；`reuse_misses`：`checkout` 未命中而去借 work 连接（`take_reuse` 返回 None 且最终 borrow 成功）；`tunnels[t].splice_conns/copy_conns` 同 tunnel。
- 均为 relaxed 原子计数，热路径无锁；`stats` 2s 快照只是读自增变量。

**预期收益**
- 让 §12 的验收从「跑 2.5 分钟 bench 数 syscall」变成**读 API 即可**：`borrow_waits`/`wait_ms_max` 直接暴露 C6 的修复效果；`reuse_hits/(hits+misses)` 证明 HTTP 复用；`relay.splice_enabled`+`splice_conns` 证明 splice 是否生效（本机 false，生产 64 KiB pipe 主机 true）。
- 不改变任何转发路径行为；控制台无需新接口，仅 `/api/overview` 与 SSE 数据变宽（每 2 s 一帧，+~300 B）。

**风险与回滚**
- 字段只增不改；旧控制台忽略新字段；Go 侧无字段时 Rust 用 `#[serde(default)]` 兼容。回滚仅删字段（或置 0），无行为影响。
- 计数粒度代价：每连接 2–4 次 relaxed `fetch_add`（≈5 ns），相对 0.1 ms 延迟可忽略（<0.01%）。

**验收指标**
- `/api/overview` 返回上述字段；空载与压测下数值自洽（`splice_conns + copy_conns ≈ 建连数`、`borrow_hits + borrow_waits ≥ 请求数`）；`docs/e2e.md` 增补一次读取截图/断言。
- 控制台「隧道」列可显示 `复用命中`、`splice/copy`；「客户端」列显示 `空闲/总数` 与 `等待次数`。

### C1 relay 原语 / splice / pipe 池化（判定：保持现状，低优先）

**现状证据**
- `relay.rs:26-88`：`splice` 仅在 `splice::usable()`（`splice.rs:230`：Linux 且 `pipe_capacity() >= 64 KiB`）且两侧 `raw_fd()` 均为 `Some` 时启用；否则回退 `copy_bidirectional_cancellable`（`util.rs:182-210`）。
- 本容器实测：`pipe_default_bytes=8192`，`F_SETPIPE_SZ(65536)` 返回 EPERM → **splice 全程未启用**（`prof_*_splice=0`），所有转发走 userspace copy。微基准：`copy 64 KiB = 2.6–3.0 GB/s`，`splice(8 KiB pipe) = 1.1 GB/s`（慢 2.6×），证明阈值 64 KiB 的判定正确。端到端实测 `mode=port` 单流 **2.50 GB/s**、16 流 **3.75 GB/s**；`mode=https` 1.17 GB/s（加密侧无法 splice）。
- copy 路径成本：每连接 2 个 `tokio::spawn`（`util.rs:196-197`，两端共 4 个任务/连接）+ `tokio::io::split`（`util.rs:191-192`）+ 每方向 `vec![0u8; 64*1024]`（`util.rs:161`）= **2×64 KiB 堆缓冲/relay**，实测每连接分配 273 KB（server 138.6 KB / client 134.5 KB，66.9 次）；每 MiB 每个进程 recv 16–18.5 + send 16–17.4 + epoll 6–15 次（64 KiB/次 syscall，约 4 次内存拷贝/字节端到端）。
- splice 路径如果在一个 `pipe >= 64 KiB` 的普通 Linux 主机上启用：`splice.rs:57-69` 每个方向在 `splice_one_way` 内部 `new_pipe()` → 每连接 **2 个 pipe（4 fd）+ 2 次 `F_SETPIPE_SZ` fcntl + 2 次 `dup`（`splice.rs:46-55`）+ 2 次 `AsyncFd` 注册**；微基准 pipe2+fcntl+2close = **4.85 µs**、dup×2+close = **0.96 µs** → 每连接约 **12 µs** 固定开销。对 ≥1 ms 的连接可忽略（≤1.2%），对 0.1 ms 级短连接约 10%。

**改法（可选，仅当有 splice 主机且短连接占比高）**
- 本机**不改**（splice 被禁用，改 relay 无收益；copy 已 2.5 GB/s，远高于需求）。
- 若要在 64 KiB pipe 主机上省这 12 µs/连接：把「两个方向各自建 pipe」改为连接级 pipe 池（`splice.rs` 增加 `PipePairPool`：借出 `(r,w)` 对，`Drop` 归还，池上限 `2*pool_max`，`pipe2` + `F_SETPIPE_SZ` 只在池增长时发生）；同时把 `splice_one_way` 的 pipe 参数从函数内创建改为传入。预计每连接省 ~9.7 µs（2×(4.85−?) 估算至上限 2×4.85 µs）+ fd 抖动；本机无法测 splice 吞吐，**收益测不出**，仅按微基准估算 ≤0.01 ms/连接。
- 不建议「强开 8 KiB splice」或「把缓冲改成 16 KiB」：8 KiB splice 实测慢 2.6×；改小缓冲会把 syscall 翻倍（32–64 次/MiB/进程），在 45k rps 小请求下 server 已 103.7% CPU（每请求固定开销占主导），得不偿失。
- 不建议重写为「单任务双工 copy」来去掉 2 次 spawn：每连接 spawn 成本没有单独测出，但分配实测仅 37+29 次/连接且 malloc 19 ns；当下瓶颈在 C6（93.6% 失败），不在每连接 2 次 spawn。

**预期收益 / 风险 / 回滚 / 验收**
- 预期（仅 splice 主机）：每连接 −~10 µs；本机 0；吞吐不变（微基准显示 copy 与 splice 都 >1 GB/s，瓶颈在内存带宽/CPU）。
- 风险：pipe 池需保证归还前排空、避免跨连接数据残留（`splice_one_way` 已「排空后再取」）；池上限防 fd 泄漏。
- 回滚：池开关关闭即回到 per-connection `new_pipe()`。
- 验收：splice 主机上 `P11`（与裸转发差距 ≤5%）；本机只需保持 `splice_enabled=false` 且 `copy_conns` 增长。

### C3 缓冲池化（判定：不做）

**现状证据**
- 每连接 2×64 KiB 缓冲（`util.rs:161`），实测分配 273 KB/连接（66.9 次）；但微基准 `malloc(64K)+free` = **19 ns/次** → 每连接缓冲分配 CPU ≈ 2×2×19 ns ≈ 76 ns（相对 0.1 ms 延迟 0.08%），可忽略。
- 稳态内存由活跃连接的缓冲占用决定，不因池化减少：100→500 活跃连接，server RSS +37.0 MB、client +36.1 MB（**约 183 KB/连接**，其中 128 KB 是 2×64 KiB 缓冲的触达页）；池化后这 128 KB 只是从「每次 malloc」变成「长期留在池里」，活跃时一样占，空闲时反而**多占**（池不缩容时）。
- 仅观察到 glibc 释放后保留：500 连接关闭 1.2 s 后 server RSS 43.7 MB vs 100 连接时 21.3 MB（+22 MB 保留，未归还 OS）。若想降这部分，正确做法是控制池峰值或 `malloc_trim`，而非全局缓冲池；且该内存只在突刺后短暂存在。
- 现有「空闲/就绪连接不预分配读写缓冲」（`client.rs`/`pool.rs` 设计 + spec §10.17）已把空闲态压到 ~19 MB/进程。

**结论**：不做全局缓冲池；保留按需分配。若要优化峰值 RSS，可考虑把 `copy_dir` 的 64 KiB 改为 32 KiB（每连接 −64 KB，RSS −~20%，但每 MiB syscall 翻倍：+16 recv +16 send/进程/MiB；小请求路径不受影响因为只读实际字节数，实测小请求 1 KB 只触发 1 次 recv 4K/64K 缓冲不改变拷贝量）——**待压测吞吐后再决定，当前不改**。

### C2 控制连接写合并（判定：不做）

**现状证据**
- 控制连接有两段：
  1. `pierce-server ↔ pierce-client`：`tunnel.rs:150` `run_control` 用 `mpsc<Frame>` + `write_frame`（`proto.rs:549` 一次 `encode_frame` 后 `write_all` 整帧，1 次 `write` syscall；`flush` 对 TcpStream 无 syscall）；帧来源：PING `heartbeat_sec=15s`（`tunnel.rs:182`）、CONFIG/NEED_WORK（按需，NEED_WORK 去抖 1 s）、客户端 STATS 每 5 s（`client.rs:695`）、PONG 回显。
  2. `pierce-server ↔ pierced`（unix socket）：`control.rs:39-51` 写线程每条 line 做 `write_all(line)` + `write_all("\n")` + `flush` = **2 次 write/行**；stats 每 2 s 一行（`server/mod.rs:737`）。
- 实测（空闲 6 s）：server `write` 8 次（≈4 条行 × 2 写，含 stats/PING）→ **1.33 次/s**；client 控制帧 `send` 1 次/6 s；一次 `apply`：server `write` 6 次（日志行 + 2 条 CONFIG）。全机控制面写系统调用 < 2 次/s；转发路径是 16–18 次 recv + 16–17 次 send **每 MiB**（单流 2.5 GB/s 下 ≈ 4×10⁴ 次/s 量级）。
- 合批能省的上限：把 `control.rs` 的「行 + `\n`」合成一次 `write` → 0.67 次/s；把帧队列按块合并（满 4 KiB 或 1 ms flush）→ 再省 ≤1 次/s。相对数据面 10⁴–10⁵ 次/s，占比 <0.01%，**对网页延迟/吞吐无可测影响**。

**改法**：不做合批。可选顺手改 1 行（低风险、非优化项）：`control.rs:39-51` 把 `line` 与 `\n` 拼成一个 `Vec/VecDeque` 再 `write_all`，每行 2 次 write → 1 次；不改协议、不改语义。
**风险与回滚**：若做顺手改，注意保持 `flush` 语义；其余无。
**验收**：空闲 6 s server `write` 从 8 → 4（若采纳顺手改）；控制面 CPU 占比仍 <0.1%。

### 12.3 优先级排序（建议先做的三条）

1. **C6 池饥饿**（P0）：借连接等待 + 借出即对账/去抖 100 ms + 客户端 notify 立即补池。收益最大且证据最硬：顺序新连接 468/500 失败 → 0；https fresh 92/200 502 → 0；burst64 失败 → 0；`e2e` 与 keep-alive 延迟不受影响。
2. **C7 就绪池死连接重试一次**（P0）：补齐契约 §1.2.A；本地服务空闲超时场景 1.3% EOF → 0；只在首包未发出时重试一次，无副作用。
3. **C5 指标可见**（P1）：`StatsSnapshot` 增补 `relay`/`borrow_*`/`reuse_*`/`wait_ms_*`，Go 镜像 + 控制台展示；让 C6/C7 的效果可以直接从 API/控制台验证，不用每次跑 bench。
4. 其次：C4 的 `pool_low` 默认值微调（并入 C6 触发逻辑）；C1 的 pipe 池化只在确认有 64 KiB pipe 的主机且短连接多时再做。

### 12.4 明确不建议做（含理由）

| 方向 | 理由（带数据） |
|---|---|
| **回退 mux**（一条 TCP 多路复用） | ① 实测瓶颈是池饥饿（468/500 失败）不是连接数不够（`pool_max=600`、500 并发 hold 全成功）；② 本机 splice 本就不可用，但 copy 路径单流已 2.5 GB/s、16 流 3.75 GB/s，mux 要用户态分帧（+帧头/拷贝，无法退回 splice）只会更慢；③ 修好 C6 后 64 并发 @ pool 32 无失败，无需用队头阻塞换 FD；④ 真要「一条连接多流」应换 QUIC（无 TCP 队头阻塞），而不是在 TCP 上造 mux——已在 §11 路线图。 |
| **多连接分片乱序**（一个请求切条跨多条 work 连接、接收端重排） | ① 增加序号/重组缓冲/乱序等待，破坏零拷贝与首包流式；② 单流 2.5 GB/s 已快于多数真实链路，`mode=http` 2.26 GB/s，瓶颈在每请求固定开销（45k rps 时 server 104% CPU）而非单流带宽；③ 乱序会造成队头阻塞与额外内存（每请求 × 分片数），与 C3 的省内存方向相反。 |
| **kTLS** | ① 本容器 splice 被禁用（pipe 8 KiB / EPERM），kTLS 无对象；② 在 64 KiB pipe 主机上 kTLS 只让 `mode=https` 的加密侧可 splice，而 `mode=https` 单流已 1.17 GB/s、延迟 0.109 ms（keep-alive），小请求瓶颈是每请求 103% CPU 的固定开销，不是拷贝；③ 需内核 ≥4.13 + rustls 不支持 kTLS（要换 TLS 栈），风险大收益仅高带宽长连接；留在 §11 路线图。 |
| **io_uring / send_zc** | 本机无证据：每 MiB syscall 16–18 次已可接受，copy 路径 2.5 GB/s 受内存带宽/CPU 而非 syscall 阻塞；先做 C6/C7 再看。 |
| **连接池自适应** | 先修 C6 的触发逻辑；自适应容易震荡，且 `pool_target` 已有 per-client 覆盖与热生效。 |
| **写死 `SO_SNDBUF`/`SO_RCVBUF`** | 内核自动调优更好；当前实测无缓冲区瓶颈。 |
| **缩短 stats 2 s 间隔 / 事件推送合批** | 控制面 <2 次写/s，缩短只会增加控制面负载；C5 已让指标可通过 2 s 快照读取。 |
| **把 64 KiB copy 缓冲改成 8/16 KiB 省内存** | 每 MiB syscall 翻 4–8 倍（16→64–128 recv+send/进程），小请求 CPU 已 104%；RSS 收益（每连接 ~90 KB/进程）换不来吞吐回归。 |
