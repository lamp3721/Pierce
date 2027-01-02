# Pierce 项目再思考：从 frp / ProxyDeck 的代码研究到我们的设计

> 输入：`docs/archive/study-frp.md`、`docs/archive/study-proxydeck.md`、`docs/archive/perf-code-read.md`（都是**代码级**，结论带 `文件:行`）。
> 本文不做研究复述（去那两个文件看），只写**我们的取舍、分层预算与实施顺序**。
> 状态：决策已定，实施按 §5 批次走；每条验收都可测。

## 1. 两条研究最关键的结论

**frp**

- 传输层没有值得抄的优化：内网 dial 发生在 `StartWorkConn` 之后（`client/proxy/proxy.go:264-272`，无预拨）、双向用 32 KiB 用户态拷贝且**显式避开** `ReadFrom`（`golib/io/io.go:56`）、每条用户连接一个 goroutine 无并发上限（`server/proxy/proxy.go:259`）。我们的「预拨 + splice」在它前面。
- 它的两个**反例**值得我们避免：`poolCount+1` 次重试 × 10 s 等待（默认 20 s、`maxPoolCount=5` 时 60 s 的队头阻塞窗口，`server/proxy/proxy.go:157` + `server/control.go:686`）；池是**客户端级共享**、无 per-tunnel 配额、无健康检查（`server/control.go:471`），一条隧道能饿死同客户端其他隧道。
- 可借鉴：失败修复定时器（`1×dial_timeout` 后补一次且只补一次）、可选限流的 nil 短路骨架、PROXY protocol 源地址透传。

**ProxyDeck**

- 传输层参数**很值得抄**：h2 窗口 8 MiB/32 MiB、帧 64 KiB、send buf 4 MiB（`server.rs:417-422`）；监听层 `TCP_DEFER_ACCEPT` + `NODELAY` 由 listener 继承、`SO_REUSEPORT` 分片 1..8（`server.rs:96-137, 148-159`）；统计**本地累加、Drop 时一次 atomic**（`main.rs:577-585`）；小请求体 `BODY_BATCH=64 KiB` + 头体合并一次写（`http1_client.rs:836-856`）。
- 它的**上限设计是我们最薄的地方，且它自己也没做好**：下游 4096/端口信号量**不带 TTL**、h1 keep-alive 与 h2 都没有 idle 超时（注释里的 120 s 从未实现，`server.rs:174-175`）；上游连接**无任何总数上限**，FD 上界 = 下游并发流数（h2 一条连接 200 流 → 理论 81 万并发流）；按窗口常量算下游 h2 的缓冲上界是 ~128 GiB（§4.4）。

**合并起来，我们的判断是：方向没错，缺的是「预算」，不是更细的调参。**

## 2. 哪些保持不变（研究确认我们是对的，不要动）

| 决定 | 依据（代码） |
|---|---|
| 不回退 mux、不做 QUIC | frp 为省 FD 用了 yamux 且把窗口从 256→512 KiB、上限 6 MiB（`pkg/util/net/stream.go:32-33`），说明用户态分帧在长肥管道要额外调参；且 mux 丢 splice（`golib/io/io.go:56`） |
| 单隧道绑定直连：启动即预拨 | frp 的 dial 在 `StartWorkConn` 之后，首字节路径多一次内网握手（`client/control.go:167`） |
| `splice` 零拷贝 + pipe 容量探测 | ProxyDeck L4 是 32 KiB 用户态拷贝，全仓无 splice |
| L7 借出前 `probe_now` 活性探测 | frp 没有健康检查，死连接等到写 `StartWorkConn` 失败才知道（`server/proxy/proxy.go:192-199`） |
| TLS 握手超时 10 s | ProxyDeck **没有** TLS 握手超时（`server.rs:36, 77` 直接 await） |
| 路由表预编译（`upstream_for` 是预排序表） | ProxyDeck 每请求 `Regex::new` 且 `select_location` 跑两次（`router.rs:211-212`） |
| 复用池按 `(tunnel, upstream)` 有界 + 主动清理 | ProxyDeck 的池靠 `take()` 惰性判过期、无 reaper、`Box::leak` 每个 origin（`http1_client.rs:73`） |
| 每隧道复用隔离 | frp 池客户端级共享，一条隧道可饿死其他隧道 |

## 3. 四个预算（新增，这是本轮的核心设计）

### 3.1 下游连接预算（我们现在完全没有闸）

现状：`accept` 后直接 `tokio::spawn`（`gateway/mod.rs:62-85`），唯一防线是 `FIRST_BYTE_TIMEOUT=10s`。慢客户端可以无限占用 FD 与 task。

设计：`Semaphore::new(max_public_conns)`（默认 4096，可配）**先 acquire 再 accept**，超限时靠 backlog 反压而不是 `spawn`；**permit 带 TTL**——h1 keep-alive 空闲超限（如 120 s）主动断开并释放 permit，h2 连接同理。**验收**：`ab -k` 跑 5000 空闲连接时，fd 数与 RSS 有上界（接近设定值）而非线性增长；`ulimit -n` 调小后只拒绝新连接、不清退旧连接，控制台可见 `rejected` 计数。

### 3.2 上游并发预算（每隧道 + 全局）

现状：L7 每条流借一条 work 连接、各开一条上游 h1 连接，**无上限**；实际被 `pool_max`（128）间接卡住，浏览器 h2 的 200 并发流直接 502（`forward.rs:469-476`）。

设计（两层）：

- **h2 侧显式限流**：给 `serve_l7` 的 h2 构建设 `max_concurrent_streams`（默认 `pool_max / 2`），让浏览器排队而不是我们 502。**验收**：h2 压测 200 并发流，502 计数 = 0，`borrow_timeouts` 不持续增长。
- **每隧道上游配额**：`Semaphore`（默认 64，可配 `upstream_max_conns_per_tunnel`），借到的配额随连接生命周期持有、归还时释放；超限走**明确的 503 + 排队等待**（等租约而不是失败）。**验收**：单隧道 200 并发、配额 32 时，前 32 条正常、其余在配额释放后成功，全程 502 = 0，`work_conns` 峰值 ≤ `pool_max`。

> 不做「把 `pool_max` 调大」：那是把 FD 压力推给客户端。

### 3.3 内存预算（窗口必须与连接数挂钩）

两篇研究的共同教训：**窗口参数不能裸给**。ProxyDeck 设 32 MiB 连接窗口但没有 per-connection 预算，4096 连接理论峰值 ~128 GiB。

设计：h2 窗口取 8 MiB 流 / 32 MiB 连接（已做，B3）。**不做按预算自适应降窗口**——那是拿吞吐换一个理论最坏值，且会引入抖动。改为三条显式约束：

1. **流数上限**（已做，C1）：`max_concurrent_streams = pool_max/2`，把「每连接最多多少流」钉死。
2. **连接上限**（已做，C2）：`max_public_conns` 钉死下游连接数。
3. **算术可见**：启动日志与快照给出 `理论上界 = 连接上限 × 连接窗口`，超过内存预算（默认 512 MiB 的 2 倍）时**告警**而不是静默降价；运维据此调 `PIERCE_MAX_PUBLIC_CONNS` 或窗口。

理由：窗口是**额度而非预分配**，真实内存只随到达数据增长；把窗口按最坏并发除下去，会在正常流量上直接砍掉带宽（512 MiB / 4096 连接 = 128 KiB，比默认值还小一个量级）。所以我们限制的是**并发结构**（连接数与流数），而不是把窗口除小。

### 3.4 请求预算（每请求成本）

现状（自测）：每请求 ~10 次堆分配、头体分开写、统计每帧一次 atomic。

设计：每请求分配 <5、`write_vectored` 一次出 16 片、小体一次写、统计本地累加 + Drop 一次 atomic、`PIERCE_STATS=0` 闸门（照 ProxyDeck 的 `stats.rs:9-18` 模式，但保留我们的语义）。**验收**：bench h1 c32/c200 qps 提升 ≥10%，`ru_maxrss` 不增；对拍 `stats` 数值不变。

## 4. 不做的（附代码事实）

| 不做 | 理由 |
|---|---|
| 上游 h2c / h2 多路复用（一条上游连接承载多流） | ProxyDeck 做得到（`tls.rs:393-423`），但**每 host 无配额**，FD 边界从「每流一条」变成「每 host 一条」，而 `pool_max` 是我们唯一有效的总闸（`docs/archive/study-proxydeck.md` §6-3）。要做必须先有配额设计，不在本轮 |
| thread-per-core 重写（每 worker 一个 runtime + 自己的 listener） | ProxyDeck 的模型（`main.rs:1565-1618`）确实更亲和，但会推翻我们的 `select!`/`CancellationToken` 结构，成本高。**先做池分片**（`Pool.inner` → `[Mutex<..>; N]`，按 `client_id` 哈希），不改线程模型 |
| 限流功能（frp 有、我们无） | 功能缺口，不是性能；要做就照 `limiter==nil` 的零成本骨架，且 burst 必须远小于 1 s（frp 的 burst = 1 秒字节数等于没硬上限） |
| PROXY protocol / mTLS | 功能缺口，不是本轮性能工作 |
| DPDK / XDP、io_uring、自适应池、写死缓冲区 | 沿用 `docs/archive/spec.md` §12.4 的实测否定 |

## 5. 实施批次（验收逐条可测）

| 批 | 内容 | 来源 | 验收 |
|---|---|---|---|
| **A ✅** | 事件驱动借连接、L7 `acquire_live`、`pop_ready` 去 O(n²)、水位预取 | 自测 L1/L2/L5 | 500 并发 `wait_ms_max` 6.6 ms、0 超时；POST 502 消除 |
| **B ✅** | `TCP_DEFER_ACCEPT` + listener `NODELAY`、`TokioTimer` + header 超时 15 s、h2 四参数、accept 分片 8、`tuning.rs` 收口 | ProxyDeck `server.rs:96-137, 417-422` | h2 集成测试协商到 HTTP/2；新连接 syscall 下降 |
| **C ✅** | h2 `max_concurrent_streams`；下游连接 permit + TTL；每隧道上游配额（3.1/3.2） | 研究 §4/§5-P4/P10 | 200 并发流 502 = 0；空闲连接 fd 有上界 |
| **D ✅** | 请求预算：每请求分配 <5、小体一次写、统计本地累加 + 开关（3.4） | 研究 P6/P9 + 自测 L2 | h1 qps ≥ +10%；stats 对拍一致 |
| **E（文档化，不写代码）** | 内存上界显式化：连接上限 × 连接窗口的算术进启动日志与快照，超预算告警（不自动降窗口） | 研究 §4.4 警示 | 启动日志与快照能算出理论最坏值；压测 `ru_maxrss` 不随连接数线性增长 |
| **F ✅** | 复用池定时回收（保留我们的有界语义，补主动 reaper）；frp 式失败修复定时器 | 研究 P5 + frp `control.go:693-744` | 空闲 61 s 后 `reuse_count=0`；丢 workConn 后 2×timeout 内回 target |

## 6. 与既有文档的关系

- `docs/archive/perf-v3.md`：性能设计与阶段。本文 §3 的四个预算是它的**补强**（原文只讲「按流量类别分预算」，这里把**连接数、并发、内存**也变成显式预算）。
- `docs/archive/perf-code-read.md`：我们自己代码的逐行问题（L1–L7）。A/B 批已覆盖其 L1、L5、L6、L3、L4，D 批覆盖 L2。
- 两份研究文档不在此重复，作为事实来源引用。

## 7. 风险与边界

- 配额默认值必须**宽松**：`max_public_conns=4096`、`upstream_max_conns_per_tunnel=64`、`max_concurrent_streams=pool_max/2`，超限行为是「排队 + 可见计数」，不能变成「新用户连不上」。
- 下游 permit 的 TTL 只能按 **keep-alive 空闲**计，不能按连接存活计，否则长连接被误杀。
- 内存预算自适应只降窗口，**不砍连接**，避免可用性回归。
