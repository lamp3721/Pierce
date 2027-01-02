# Pierce 性能设计：低延迟与高吞吐（v3.x）

> 设计文档 + 实施规格。本文只谈**性能**，功能契约见 `docs/archive/spec-v3.md` 与 `docs/contracts.md`。
> 状态：设计已定，按 §8 分阶段实施；所有结论以 `scripts/bench.sh` 的可复现数据为准。

## 1. 场景与目标

Pierce 承载两类性质相反的流量，优化取向也不同，**必须分开定目标**：

| 类别 | 典型流量 | 关键指标 | 现状 |
|---|---|---|---|
| **A 交互式** | 浏览器打开站点、API 调用、控制台轮询 | TTFB p50/p99、每请求 CPU、连接建立开销 | 本机 p50 ≈ 6 ms（含冷池）、L7 约 45k rps 时 server ≈ 104% CPU（≈23 µs/请求） |
| **B 大流量** | 静态下载、上传、端口映射（SSH/数据库/视频）、UDP | GB/s、CPU 每 GB、splice 命中率 | 本机 直连 2.9 GB/s、端口映射 2.5 GB/s（83–90%）、Server 端终止 TLS 1.2–1.5 GB/s（41–53%） |

目标是**在自托管单机场景下把两类都推到硬件边界附近**，而不是追求极限压测数字：

- A 类：p50 TTFB ≤ 1.2 ms（本机同机），p99 不出现 > 50 ms 的尖刺；L7 每请求 server CPU ≤ 12 µs。
- B 类：端口映射与透传 ≥ 直连 **92%**；Server 端终止 TLS 大流量 ≥ 直连 **60%**；UDP 端口映射 ≥ 直连 **90%**。

参照物：ProxyDeck 的 Rust（Pingora）数据面在 12 核笔记本上 h1 68–80k qps、h2 38k qps、p99 2–7 ms；frp 的教训是**冷路径每连接一次控制面往返**（`docs/archive/frp-analysis.md` §1.5）。Pierce 的池设计已经针对 frp 这个问题，本设计不再回到 mux 或按需拨号。

## 2. 现状基线（可复现，含环境限制）

| 路径 | 本机 e2e | 说明 |
|---|---|---|
| 直连（无代理） | 2.9 GB/s | 对照基线 |
| 端口映射 `kind=port` | 2.5 GB/s | 走 splice（生产）/ copy（本容器） |
| 站点 `backend=tls` 透传 | ≈ 直连的 90% | Server 端只嗅探 SNI 后 splice |
| 站点 `backend=plain` 终止 | 1.2–1.5 GB/s | rustls 用户态加解密，**无法 splice** |
| L7（`http.paths`） | 45k rps @ 104% CPU | 每请求固定开销为主，不是拷贝 |

> **P0 实测**（2027-01-02，本开发容器）：12 核；pipe 8192 B（`pipe-max-size` 1048576 B，`F_SETPIPE_SZ` 被拒：PermissionError: Operation not permitted）→ `splice_enabled=false`，以下吞吐均为**用户态 copy** 路径；完整数据见 `docs/bench-v3.json`。
>
> **P1 后实测**（2027-01-02，同一容器）：D1 `PrefixedStream` / 各 AsyncWrite 包装层透传 vectored write；D2 rustls 发送缓冲 512 KiB（`set_buffer_limit`，经 `accept_with`/`connect_with`）。`backend=plain` 终止 TLS 大响应 **1.344 → 1.854 GB/s（+38%）**，每 MiB syscall **90.6 → 40.4（−55%）**；端口映射 2.99 → 2.83 GB/s、TLS 透传 1.48 → 1.45 GB/s（均在本机抖动内）；L7 h1（1 KiB）c32 48.7k → 49.7k rps（p99 1.46 → 1.43 ms），c200 55.9k → 56.7k（p99 8.10 → 7.89 ms）；h2 透传前后在噪声内（L7 h2 在 v3 控制面不可达）。详见 `docs/bench-v3.json`（含 P0/P1 两轮）。

**已知测量偏差**：本开发容器 pipe 只有 8 KiB 且 `F_SETPIPE_SZ` 被拒 → `splice_enabled=false`，所有数字走用户态 copy。生产机 pipe ≥ 64 KiB 才启用 splice（`splice::MIN_PIPE_CAPACITY`）。**在拿到生产形态基线前，不据此做取舍**（这正是 P0 阶段存在的原因）。

每连接 syscall 与分配（`docs/bench-baseline.json`，32 并发新连接）：server 侧 `accept4 3.34 / epoll_ctl 4.03 / epoll_wait 5.53 / recv 5.22 / send 3.00`，分配 37.6 次、138 KB。

## 3. 瓶颈分析（按层）

| # | 层 | 瓶颈 | 证据 | 可动的杠杆 |
|---|---|---|---|---|
| B1 | 测量 | 开发机无法验证 splice 路径 | pipe 8 KiB / EPERM | 先建可复现 bench（P0） |
| B2 | TLS | Server 端终止走用户态加解密，单流 ~1.2 GB/s 且吃满 1 核，且**终止后的流不是 socket**，无法 splice | e2e 41–53%、docs/archive/spec.md §5.1 | kTLS（需换 TLS 栈，门槛见 §5.2）；或让用户改用 `backend=tls` 透传 |
| B3 | L7 | 每请求固定开销 ≈23 µs：头解析 + 改写 + 重编码 + 分配 | 45k rps 时 104% CPU；37 次分配/连接 | 复用缓冲、零拷贝切片、按需构造头（§5.3） |
| B4 | 客户端 | 多隧道模式下 ATTACH 到达后才 `dial` 本地 → **每个请求多一次本机/LAN RTT** | `client.rs` `attach_local` → `dial_local` | 本地预拨池（§6.1） |
| B5 | 池 | 并发超过池容量时 borrow 要等补池 → p99 尖刺（e2e 见过 2 s 量级） | `pool_target/pool_max`、NEED_WORK | 补池早触发、等待期指数退避上限收紧（§5.5） |
| B6 | 入口 | accept 线程上限固定 4，多核大流量吃不满 | `accept_loops()` clamp(1,4) | 按核数/入口自适应（§5.4） |
| B7 | 统计 | 热路径原子累加存在 cacheline 争用 | `stats.rs` 每连接多次 `fetch_add` | 分线程累加后合并（§5.6） |

## 4. 设计原则

1. **按流量类别分配预算**：A 类可以多一次 syscall 换更低延迟；B 类必须零拷贝。任何优化先声明它服务哪一类。
2. **默认零拷贝、按需解析**（沿用 v3）：能 splice 就不读进用户态；只有需要 L7 语义时才拷贝。
3. **每一次 syscall 都要换来更高价值**：例如 kTLS 只在「连接已传输 > 8 MB 或存活 > 2 s」时启用，避免小请求被 `sendmsg` 拖慢。
4. **先测量后优化**：所有阈值来自 `scripts/bench.sh` 的输出，不以直觉改参数。

## 5. Server 端设计

### 5.1 零拷贝生产化（P1）

- **pipe 容量**：启动时探测并尝试放大到 1 MiB（`F_SETPIPE_SZ`），失败按系统上限回落；`relay.pipe_bytes` 暴露到快照，便于运维判断有没有被容器限制。
- **chunk 自适应**：每次 splice 的块大小 = `min(实际生效 pipe 容量, 1 MiB)`；`new_pipe()` 对每个 pipe 请求 1 MiB 并读回实际值，避免一次只搬 8 KiB。
- **不可 splice 的形态**自动退化到 copy：unix socket 对端、TLS 终止后的流、用户态改写（L7）。
- **命中率可见**：`tunnels[].splice_conns / copy_conns` 已有，bench 里作为断言而不是观察值。

### 5.2 TLS：分档而不是一刀切（P3，有条件）

- **保留 `backend=tls` 透传为「大流量首选」**：证书在内网、Server 端零加解密、天然可 splice。文档与控制台应继续把它作为高吞吐推荐项。
- **`backend=plain` 的加解密**：目前 rustls 不支持 kTLS。要 kTLS 需要换 TLS 栈（OpenSSL/aws-lc-rs + `TLS_TX/TLS_RX`），涉及依赖与安全面，**只在 P0/P2 数据显示加密侧确实是瓶颈时启动**；启动条件是「大流量 TLS ≥ 直连 45% 且 CPU 打满」，否则不做。
- **小请求不做 kTLS**：每写一次多一组 `sendmsg` + 控制消息，小响应会退化。

### 5.3 L7 热路径（P2）

- 头解析在同一个 `BytesMut` 上切片，不逐字段 `String`；`X-Forwarded-*` 只在目标服务声明需要（或全局开关）时构造。
- 复用请求/响应缓冲（按 worker 线程的 thread-local 池），目标：每请求分配次数从 37 降到 < 10。
- h2：把连接级初始流窗口与最大并发流调到适合「内网快、浏览器多路」的值（默认 256 KiB / 100），避免小响应被窗口卡住。
- 复用池（`http_idle_per_tunnel`）保持不变；L7 的复用是正确性要求，不是优化项。

### 5.4 入口并发（P1）

- `accept_loops` 默认 `min(cores, 8)`，并允许 settings 覆盖（0 = 自动）。
- accept 循环一次就绪尽量多取（每次 epoll 唤醒最多 32 个连接），降低多核下的惊群与唤醒次数。

### 5.5 池与尾延迟（P1）

- 补池触发：borrow 命中 READY 失败后立即 `maybe_replenish(force=true)`（已有），并把等待期的重试间隔从 15 ms 起指数退避到 100 ms 上限，避免长时间满 CPU 空转。
- `pool_target` 预热保持；**不引入自适应池**（易震荡，已有 per-client 覆盖）。

### 5.6 统计（P2）

- 热路径只做 per-thread 计数器（`Relaxed`），每 2 s 汇总到全局快照；避免每条连接多次跨核 `fetch_add`。

## 6. Client 端设计

### 6.1 本地预拨池（P2，最大的一笔延迟收益）

问题：多隧道模式下，服务端 ATTACH 到达后客户端才 `dial` 本地 → 每个请求多一次本机/LAN 握手（本机 ≈30 µs，LAN ≈0.3 ms，跨机房可达数 ms）。

设计：客户端为每个启用隧道维护 `local_prewarm`（默认 2，0 = 关闭）条**已拨通的本地连接**。

- ATTACH 到达优先取预拨连接；取用即补一条（异步）。
- 只预拨「可以被复用」的目标：内网 HTTP/HTTPS（短连接语义）默认预拨；`kind=port`、unix socket、以及早先出现 `dial_errors` 的隧道不预拨（避免对数据库/SSH 之类长连接服务制造额外会话）。
- 预拨连接空闲超过 `pool_idle_sec`（默认 30 s）即丢弃重建，避免对端超时留下半死连接。
- 拨号失败计入 `dial_errors` 并对该隧道退避（1 s → 2 s → 4 s，上限 30 s），不刷屏。

### 6.2 传输对称（P1）

- 客户端与服务器共用同一个 `relay`（已如此），splice 在两侧同时生效；bench 要按「两端都 splice」报告，而不是只看服务端。

### 6.3 拨号参数（P1）

- `TCP_NODELAY` + `TCP_QUICKACK`（已有）；拨号超时 5 s → 3 s（内网目标），避免请求被慢目标拖住。
- 本地拨号耗时直方图（p50/p99）随 STATS 上报，控制台隧道行可见：用于区分「内网慢」还是「链路慢」。

### 6.4 小包上行（P2）

- 上游高频小写（如 h2 控制帧）时合并成一次 `write`（阈值 4 KiB / 1 ms 二者先到），降低 syscall；不改变语义。

## 7. 契约与指标（spec 部分）

### 7.1 新增/调整的设置（`PUT /api/settings` 与 `pierced.toml` 同步）

| 键 | 默认 | 含义 |
|---|---|---|
| `local_prewarm` | `2` | 客户端每个隧道预拨的本地连接数（0 = 关闭；`kind=port` 与 unix socket 不预拨） |
| `pool_idle_sec` | `30` | 客户端预拨连接的空闲回收时间 |
| `accept_loops` | `0` | 入口 accept 线程数，0 = `min(cores, 8)` |
| `splice_pipe_bytes` | `1048576` | 尝试设置的 pipe 容量，失败按系统上限回落 |

### 7.2 快照新增字段（`/api/overview`，SSE 同步）

| 位置 | 字段 | 含义 |
|---|---|---|
| `server.relay` | `pipe_bytes` | 实际生效的 pipe 容量（0 = 未启用 splice） |
| `server.relay` | `splice_conns` / `copy_conns` | 已有，保留 |
| `clients[].stats` | `dial_ms_p50` / `dial_ms_p99` | 本地拨号耗时（仅预拨与 ATTACH 拨号统计） |
| `tunnels[].stats` | `prewarm_hits` / `prewarm_misses` | 预拨池命中率（`kind=port` 恒为 0） |

### 7.3 e2e / bench 断言（新增，不替换现有 96 项）

1. `splice_enabled=false` 的环境（如本容器）必须仍然全绿；`pipe_bytes` 与 `splice_enabled` 自洽。
2. 预拨池开启时，同机 L7 请求的 `dial_ms_p50` 明显低于关闭时；`prewarm_hits` 随请求增长。
3. `kind=port` 与 unix socket 目标的 `prewarm_*` 恒为 0。
4. 大量并发下 p99 不出现「borrow 等待 > 1 s」的尖刺（用 500 并发 × 池 32 的既有场景验证）。

## 8. 实施阶段与验收

| 阶段 | 内容 | 验收 |
|---|---|---|
| **P0 测量**（先做，其它都依赖它） | `scripts/bench.sh`：可复现的 h1/h2 小请求、大响应、端口映射、UDP、并发梯度；输出 JSON（qps、p50/p95/p99、GB/s、每请求 syscall、server/client CPU%）；在当前环境与「pipe ≥ 64 KiB 且可 splice」环境下分别出基线；写 `docs/bench-v3.json` | 两次运行同一环境抖动 < 5%；能明确回答「splice 打开后 port/透传/终止 TLS 各是多少」 |
| **P1 零拷贝与入口** | §5.1、§5.4、§5.5、§6.2、§6.3 | 端口映射 ≥ 直连 92%；透传 ≥ 90%；p99 无 borrow 尖刺 |
| **P2 L7 热路径与预拨** | §5.3、§5.6、§6.1、§6.4 | L7 ≤ 12 µs/请求（或 ≥ 60k rps 单核）；同机 TTFB p50 ≤ 1.2 ms；预拨命中率 > 80% |
| **P3 TLS 分档（条件式）** | §5.2 kTLS 评估；不满足启动条件则只写结论 | 终止 TLS 大流量 ≥ 直连 60%，或明确记录「不做的数据依据」 |

## 9. 明确不做（沿用并补充 `docs/archive/spec.md` §12.4 的结论）

| 方向 | 理由 |
|---|---|
| 回退 mux（一条 TCP 多路复用） | 实测瓶颈是池饥饿不是连接数；mux 需用户态分帧，无法退回 splice，只会更慢 |
| 多连接分片乱序重组 | 破坏零拷贝与首包流式；单流已快于多数真实链路 |
| io_uring / send_zc | 每 MiB syscall 16–18 次已可接受；先看 P1 数据 |
| DPDK / XDP | 我们的场景是自托管单机，内核路径足够；引入需要特权与网卡绑定，部署代价远超收益 |
| 连接池自适应 | 易震荡，已有 per-client 覆盖 |
| 写死 `SO_SNDBUF`/`SO_RCVBUF` | 内核自动调优更好，当前无缓冲区瓶颈证据 |
| 缩小 copy 缓冲省内存 | 每 MiB syscall 翻 4–8 倍，小请求 CPU 已偏高 |
| 协议层压缩/加密隧道 | 纯增 CPU；公网链路需要时由内网服务自己做 TLS |

## 10. 与既有设计的关系

- 本文不改变 v3 的模型与语义（`site` / `port`、`backend=plain|tls`、`paths`）。
- `backend=tls` 透传仍然是**大流量最优路径**，`backend=plain` 是**省内网改造**的路径；性能文档的作用是把「什么时候选哪个」用数字写死，而不是把两者做成同一档。
- 本文的调优项全部是**可选开关 + 默认合理值**，不改变默认行为对外表现（除 p99 与吞吐改善）。

## 11. 代码级发现（本轮读了三个项目的实现，不只是文档）

对照物与读到的位置：

| 项目 | 读了什么 | 关键结论 |
|---|---|---|
| **ProxyDeck**（`/workspace/proxydeck/dataplane/l7`） | `tuning.rs`（全部窗口/缓冲常量及其**实测理由**）、`proxy.rs`（IO 包装的 vectored write 透传）、`http1_client.rs`（按线程分片的连接+缓冲池、body 批量合并写）、`server.rs`（`SO_REUSEPORT` accept 分片、`TCP_NODELAY`） | 他们的每个常量都带「不这么设会怎样」的实测注记，可直接借用 |
| **frp**（`server/proxy/tcp.go` 等） | 端口映射就是 `net.Listen` + `acquire`，无 reuseport、无 socket 选项、每连接向控制面要 work conn；双向转发是 Go `io.Copy`（32 KiB 用户态缓冲） | 传输层没有值得抄的优化；我们的池 + splice 已经在它前面 |
| **Pingora / Linkerd2 / Sozu**（经 `proxydeck/docs/DATAPLANE-RUST-GAPS.md` 的源码对照记录） | h2 窗口（8 MiB 流 / 1 MiB~32 MiB 连接）、`max_frame_size` 64 KiB、vectored write 必须透传到 rustls 才能按 16 KiB 合并成 TLS record | 「包装层不透传 vectored write」是一个真实踩过的回归 |

### 11.1 我们自己的三处硬伤（代码位置已确认）

| # | 发现 | 证据 | 影响 | 动作 |
|---|---|---|---|---|
| **D1** | `PrefixedStream` 只实现了 `poll_write/flush/shutdown`，**没有 `poll_write_vectored` / `is_write_vectored`** | `rust/src/io.rs:98-123` | hyper 看到 `is_write_vectored=false` 就走 flatten：每个响应写入先拷进一个新缓冲再写，h2 每帧多一次拷贝 | 实现并透传 vectored write（含 TLS 包装层），这是 ProxyDeck v1.26.0 修过的同一处回归 |
| **D2** | rustls 没有设置 `BufferLimit`（默认 64 KiB） | 全仓无 `set_buffer_limit`/`BufferLimit` | 大流量 TLS 每 64 KiB 就一次 syscall 并等缓冲排空，吞吐被 `64 KiB / RTT` 卡住 | 按连接类型设 512 KiB（ProxyDeck `TLS_BUF_LIMIT`），大响应明显受益 |
| **D3** | HTTP/2 没有设置流/连接窗口与帧大小，吃 hyper 默认（流约 1 MiB） | 全仓无 `initial_stream_window_size`/`max_frame_size` | 高 RTT 链路吞吐被 `window / RTT` 限制；默认 16 KiB 帧让上传体多 4 倍帧开销 | 流 8 MiB / 连接 32 MiB / 帧 64 KiB（仅 L7 的 `http` 站点，透传路径不涉及） |

### 11.2 值得抄的两个手法

- **按线程分片的连接+缓冲池**（ProxyDeck `http1_client.rs:70-110`）：连接与 `BytesMut` 成对借还，且只在本线程分片内复用，**跨线程不复用连接**。我们已有按隧道分键的复用池，但缓冲是每请求新建 —— 加一层 thread-local 缓冲池即可，配合 D1 把每请求分配从 37 次压到 <10。
- **头与首包合并写**（`HEAD_BODY_MERGE_LIMIT = 64 KiB`）：POST 小体时把请求头和第一块 body 拼进同一次写，省一次 syscall 与一条 TLS record。对我们 L7 转发的典型请求（JSON API）很划算。

### 11.3 不抄的

- **h2/h3 之外的协议栈替换**：ProxyDeck 换 Pingora 是为了 HTTP/3 与完整 L7 功能；我们的 L7 只需要 h1/h2 转发，hyper 够用，换栈收益不足以抵消风险。
- **XDP/DPDK**：见 §9，自托管单机场景不成立。
- **frp 的每连接向控制面请求 work conn**：正是我们池设计要解决的问题，回退等于自废武功。

### 11.4 阶段调整（相对 §8）

- **D1 + D2 提前到 P1**（各几十行，直接改善 B 类吞吐与 TLS 路径 CPU），验收：终止 TLS 大流量从「直连 41–53%」提升到 ≥ 60%，`copy_conns` 不变但每 GB 的 syscall 数下降（bench 里记录）。
- **D3 放 P2**（需要真实 RTT 才能证明收益；本机 loopback 会低估它）。
- **缓冲池 + 头体合并写放 P2**，与 §5.3 的「每请求分配 <10」同批验收。

## 12. 实施清单（文件 + 函数 + 改动，可直接派工）

### P1-A vectored write 透传（文档 §11.1 D1）

全仓 `impl AsyncWrite` 一共 6 处，**每一处都必须透传**——链路里任一环返回 `false`，hyper 就整条退化成 flatten：

| 文件:行 | 类型 | 改动 |
|---|---|---|
| `rust/src/io.rs:98` | `PrefixedStream` | 补 `poll_write_vectored`（有前缀时先吐前缀再向量写）、`is_write_vectored` |
| `rust/src/util.rs:90` | `PrefixedIo<R,W>` | 同上（共享同一套前缀逻辑） |
| `rust/src/relay.rs:177` | `Counted<S>` | 透传 + 按实际写入字节计数（vectored 也要计数） |
| `rust/src/client.rs:1435` | `LocalCounting<S>` | 同上 |
| `rust/src/server/gateway/forward.rs:78` | `CountingStream<S>` | 同上（L7 每请求统计，注意别重复计数） |
| `rust/src/server/gateway/forward.rs:354` | `CancellableIo<S>` | 仅透传（取消逻辑在 poll 前判断，不涉及写入字节） |

单测：每个包装层一条 `is_write_vectored()==true`（底层为 TcpStream 时）+ 一条「两段 buf 不被合并」的向量写测试。

### P1-B rustls 缓冲上限（文档 §11.1 D2）

| 位置 | 改动 |
|---|---|
| `rust/src/server/gateway/tls.rs`（`accept`） | 所有服务端 TLS 握手用 `TlsAcceptor::accept_with(..., \|conn\| conn.set_buffer_limit(Some(TLS_BUF_LIMIT)))`；`l7` / `h1` / `tunnel` 三个 ALPN 配置共用这一入口 |
| `rust/src/client.rs`（`connect`） | 客户端连 `tls=true` 服务端用 `TlsConnector::connect_with(..., \|conn\| conn.set_buffer_limit(Some(TLS_BUF_LIMIT)))` |

注意：rustls 0.23 的 limiter 在 `ConnectionCommon`（**连接**）上，不在 `ServerConfig` / `ClientConfig` 上；所以必须在握手前通过 `accept_with` / `connect_with` 设置。常量 `TLS_BUF_LIMIT = 512 * 1024` 放在 `rust/src/server/tls.rs`，注释写明默认 64 KiB 会让大块 TLS 写每 64 KiB 一次 syscall 并等排空。

### P2 清单（P1 数据回来后再派）

| 项 | 位置 | 验收 |
|---|---|---|
| h2 窗口/帧（D3） | `forward.rs` 的 `hyper::server::conn::http2::Builder` 与客户端 h2 构建处 | 真实 RTT（≥20 ms）下大响应吞吐 ≥ 当前的 1.5×；loopback 不计 |
| 缓冲池 + 头体合并写 | `forward.rs`、`io.rs` | 每请求分配 < 10 次（bench 用 `/proc/<pid>/status` 的 voluntary ctxt + 现有 alloc 采样） |
| 客户端本地预拨 | `client.rs`（`attach_local` 调用点） | 同机 TTFB p50 ≤ 1.2 ms；`prewarm_hits` > 80% |
| 入口 accept 自适应 | `server/mod.rs:accept_loops` | 8 核以上时 accept 分布均匀（`ss -s` + bench 吞吐） |

### 观测口径（bench 与快照都必须报）

- 吞吐：`gbps`（大响应）与 `qps`（小请求）分开报，**同时报 server/client CPU%**，否则无法判断是否已经吃满。
- 延迟：p50/p95/p99；p99 > 5× p50 时必须给出原因（池等待 / GC 式停顿 / 时钟）。
- 路径：每条结果标注 `splice_enabled`、`pipe_bytes`、`copy_conns vs splice_conns`，否则数字之间不可比。
