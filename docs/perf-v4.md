# Pierce v4 数据面性能基线（domain / port，无 TLS 终止）

> 本机容器实测；完整原始数据见 `docs/bench-v4.json`。
> 测量日：2027-01-02。压测驱动：`scripts/bench/driver.py`（v4 模型）。

## 1. 环境

| 项 | 值 |
|---|---|
| CPU | 12 核（`nproc=12`，cgroup 无 CPU quota） |
| 内核 | 容器内核，`pipe_capacity=8192 B` |
| `splice_enabled` | **false**（`F_SETPIPE_SZ` EPERM）；所有吞吐都是用户态 copy 路径 |
| `public_listen` | `127.0.0.1:18200`（HTTP）、`127.0.0.1:18243`（TLS 直通） |
| 池 | `pool_target=64`、`pool_max=512`、`reuse_max=256` |
| 每隧道上游配额 | 默认 64 |
| profiler | 同一 `LD_PRELOAD` 统计 syscall + malloc；CPU/syscall/分配均为同一次运行 |

`v4` 没有 TLS 终止，因此 **L7 h2 不可达**；h2 只在 domain 的 `tls_upstream`
端到端直通上测量。

## 2. 基线（1 KiB 响应；大响应 1 GiB/stream）

### 2.1 L7 h1（domain 明文 Host 路由）

| 场景 | 并发 | qps | p50 ms | p99 ms | server CPU% | µs/请求* | sys/请求 | alloc/请求 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 直连 Go backend | 32 | 115,391 | 0.19 | 1.25 | — | — | — | — |
| 直连 Go backend | 200 | 133,835 | 0.97 | 6.56 | — | — | — | — |
| Pierce domain | 32 | **49,767** | 0.59 | 1.39 | 266.3 | **53.5** | 4.40 | 29.15 |
| Pierce domain | 200 | **53,765** | 3.41 | 6.88 | 293.7 | **54.6** | 4.19 | 29.05 |
| Pierce fresh conn | 32 | 20,812 | 1.43 | 3.25 | 248.6 | 119.5 | 17.09 | 57.38 |

\* µs/请求 = `server_cpu_pct × 10000 / qps`，是 server 进程的聚合 CPU（多线程），
不是单核墙钟延迟。

结论：

- L7 吞吐是直连的 **37–43%**（49.8k/53.8k vs 115k/134k）。
- 每次请求固定成本约 **54 µs server CPU**、**29 次堆分配**、**4.2–4.4 次 I/O syscall**。
- c32→c200 只提升约 8%，而 p50 从 0.59 ms 升到 3.41 ms：默认每隧道上游配额
  64 是 c200 的直接上限（64 条在飞上游连接）。
- 新连接路径每连接约 **20 次 server syscall**（`conn` 场景），首字节约 0.18 ms。

### 2.2 TLS 直通 / 端口映射（大响应）

| 场景 | GB/s | server CPU% | client CPU% | sys/MiB | CPU s/GB |
|---|---:|---:|---:|---:|---:|
| 直连 plain | 4.474 | — | — | — | — |
| `kind=port` TCP | **2.926** | 95.4 | 106.3 | 46.31 | 0.326 |
| 直连 TLS | 1.457 | — | — | — | — |
| domain `tls_upstream` 直通 | **1.473** | 94.7 | 94.7 | 180.2 | 0.643 |

- 端口映射达到直连 plain 的 **65.4%**；容器只能走 copy 路径，`splice_enabled=false`。
- TLS 直通与直连 TLS 持平（1.473 vs 1.457 GB/s），说明 v4 的“只嗅探 SNI、不解密”
  没有引入明显额外吞吐损失；每 MiB syscall 较高是 TLS record + 用户态 copy 的结构性成本。

### 2.3 UDP 端口映射

| 场景 | 延迟 p50 / p99 ms | stop-and-wait pkt/s | 32 窗口 pkt/s | 窗口 MB/s |
|---|---:|---:|---:|---:|
| 直连 UDP echo | 0.016 / 0.030 | 59,842 | 153,138 | 156.8 |
| `kind=port proto=udp` | 0.069 / 0.131 | 13,744 | 28,958 | 29.7 |

UDP 映射延迟约为直连的 **4.3×**，窗口吞吐约为直连的 **19%**。原因是当时实现
每个公网 peer 一条 work 连接，客户端 `udp_relay` 发一个 datagram 后等本地回复
再读下一帧，属于 stop-and-wait；窗口只能压到服务端/客户端的队列，无法并行化。

### 2.4 h2

`v4` 没有 TLS 终止，L7 只能 HTTP/1.1；h2 只能通过 `tls_upstream` 端到端直通：

| 场景 | 并发 | qps | p50 ms | p99 ms | server CPU% | µs/请求 |
|---|---:|---:|---:|---:|---:|---:|
| h2 直通（Go TLS backend） | 32 | 37,690 | 0.82 | 1.43 | 88.4 | 23.5 |
| h2 直通（Go TLS backend） | 200 | 41,098 | 4.53 | 7.96 | 90.6 | 22.0 |

这是**直通**路径（Server 不解密），不是 L7 h2；ProxyDeck 的 h2 数字（38k）只能
作为量级对照，不能直接等同于 Pierce L7 h2。

## 3. 本轮优化尝试与取舍

| 候选 | 改前 | 改后 | 结论 |
|---|---:|---:|---|
| HeaderMap 复用（clone+retain 替代 empty+append） | h1 c32 49,129 qps | 49,129 qps | **无可测收益，已回退** |
| P7 小响应内联（≤8 KiB，读完即归还上游连接） | h1 c32 ~49.6k / c200 ~56.4k | ~44.5k / ~53.1k（同轮直连也从 117k 降到 109k，环境漂移） | **无可测收益，已回退** |
| 池分片（`Pool.inner` 按 client_id 哈希） | 单客户端基线 | 未保留 | 单客户端只有一片，无法证明收益；多客户端场景未建立前不引入结构复杂度 |
| UDP 批量/并发 | 见 2.3 | 未改 | 需要改客户端 UDP 会话并发/协议；当前 stop-and-wait 是结构性上限，先记录 |
| thread-per-core | — | 不做 | 与前次结论一致，属于大改 |

保留的 v4 行为变化（非性能优化）：删除 L7 `paths` 分流、删除隧道 `enabled`
字段；两者都简化热路径/配置，不改变上述基线量级。

## 4. 剩余瓶颈（按收益排序）

1. **L7 每请求固定成本**：29 次分配、约 54 µs server CPU。hyper h1 client 的
   请求/响应对象与 HeaderMap 是主要来源；要显著下降需要像 ProxyDeck 那样手写
   h1 upstream 客户端并复用请求缓冲（大改，本轮不做）。
2. **每隧道上游配额 64**：c200 的吞吐平台由它直接决定。提高默认值会同时放大
   FD/内存上界，应作为显式预算而不是单纯调参。
3. **thread-per-core + 每线程上游池**：当前 12 个 runtime worker 均匀忙碌但总
   CPU 只有约 2.6–3 核；这是单客户端/单连接池的调度结构，不是 CPU 打满。
4. **UDP 会话 stop-and-wait**：要把 29% 提升到接近直连，需要客户端对同一 peer
   并发多个 datagram（有序/无序语义要定义），属于协议级改动。
5. **splice 不可用**：本容器 pipe 8 KiB、`F_SETPIPE_SZ` EPERM，端口映射/TLS
   直通只能 copy；生产机 pipe ≥64 KiB 才能验证零拷贝收益。

## 5. 与 ProxyDeck 公开数字对照

- ProxyDeck（12 核笔记本）：h1 **68–80k qps**，h2 **38k qps**，p99 2–7 ms。
- Pierce v4 本容器：L7 h1 **49.8k/53.8k qps**（p99 1.4/6.9 ms），h2 直通
  **37.7k/41.1k qps**；L7 h2 不可达。
- 差距主要是结构性的：ProxyDeck 是 thread-per-core + 手写 h1 客户端 + 每线程
  上游池；Pierce 保留 shared runtime + hyper client + 全局复用池，换取更小的
  实现面和现有连接池/配额语义。v4 的 TLS 直通已与直连 TLS 持平，端口映射在
  copy 路径下约 65% 直连，UDP 仍是明显短板。

## 6. v5.4.0 更新：UDP 全双工二进制帧

上表是 v4 的 stop-and-wait 基线，保留作对照。v5.4.0 重做了 UDP 中继：`UDP_DATAGRAM_BIN(0x41)`
二进制帧（地址头 + 原始字节，读侧兼容旧 JSON）、客户端按公网 peer 各建 connected socket +
独立读回包 task（收发解耦，不再 stop-and-wait）、peer socket 上限 4096。

复测（同容器，`docs/bench-udp-v5.json`）：

| 场景 | v4（stop-and-wait） | v5.4.0（全双工） | 直连 |
|---|---:|---:|---:|
| stop-and-wait p50 | 0.069 ms | 0.063 ms | 0.015 ms |
| 32 窗口吞吐 | 28,958 pkt/s / 29.7 MB/s（直连 19%） | **57,798 pkt/s / 59.2 MB/s（直连 37%）** | 153,138 / 156.8 |

## 7. v5.4.1 全量基线（splice 开启）与发现的 splice 劣化

环境同 §1，本机 1 MiB pipe（`splice_enabled=true`）。完整数据 `docs/bench-v5.json`。

### 7.1 正常路径（单组隔离测量）

| 场景 | copy（splice=off） | splice（auto/force） | 直连 | 结论 |
|---|---:|---:|---:|---|
| 端口映射 TCP 1 GiB | 2.97 GB/s | **4.24–4.37 GB/s** | 4.3–4.6 | splice **+42%**，≈98% 直连，待验证项关闭 |
| TLS 直通 1 GiB | — | 1.455 GB/s | 1.43–1.47 | 与 v4 持平 |
| L7 h1 / h2 / UDP / conn | 与 v4 基线一致 | 同 | — | 无回归 |

### 7.2 回归：L7 负载之后的 splice 中继劣化（待修）

**完整套件跑法**下，h1 组（3.3–4.7 万 qps 的 L7 压测）之后，随后的 splice 大流量中继劣化到 **1.0–1.2 GB/s**（copy 路径不受影响，仍 2.92）。二分定位：

- tcp 单独跑：4.24–4.37 GB/s（正常）
- h1 + tcp：1.07–1.09 GB/s（劣化复现）
- copy 路径 + h1 前置：2.92 GB/s（不受影响）
- 客户端采样：fd ~1099，其中 **512 个 pipe fd（≈256 条 pipe）**被 h1 阶段后的 parked 中继持有

**机理假设**：客户端 L7 work 中继（work socket ↔ 内网）也是 splice relay，每条 parked 连接持有 1 MiB pipe（256 页）；几百条 parked 连接把 per-user `fs.pipe-user-pages-soft`（16384 页）吃满，之后新 relay pipe 的 `F_SETPIPE_SZ` 全部静默失败（代码视为无害）。66 KiB 以上的 pipe 仍可用，但实测劣化到 ~3.8 KiB/syscall，次级效应（为何落到逐页搬运）尚未完全定位，修复不依赖它：见下方修复方向。

**影响**：生产上只要 L7 复用池里 parked 连接够多（≥64 条），所有新起的中继（端口映射、TLS 直通）都会掉到 ~25% 吞吐。

**已修复（v5.5.1，方案 1）**：启动探针曾确认「能扩容」、运行期 `F_SETPIPE_SZ` 却被拒（=per-user pipe 页预算被 live relay 耗尽）时，`new_pipe` 返回可识别的分配错误；`splice_bidirectional` 在派发任务前建好两条 pipe，保证零字节已搬；`relay.rs` 收到分配错误即回退到 copy。启动就不支持扩容的宿主机不受影响（auto 基准选的 64 KiB splice 保持）。

验收（h1 前置污染的复现场景）：

| 场景 | 修复前 | 修复后 |
|---|---:|---:|
| 污染后端口映射 TCP | 1.06–1.09 GB/s（273–291 sys/MiB，逐页搬运） | **3.11 GB/s（45 sys/MiB，copy 保底）** |
| 无污染端口映射 TCP | 4.24–4.37 GB/s | 4.28 GB/s（不变） |
| 客户端 pipe fd | 512（256 条） | 270（135 条，新中继不再持有残缺 pipe） |

剩余优化（后续，不是正确性问题）：parked/idle 中继仍持有各自的 1 MiB pipe（135 条 ≈ 34 条大 pipe），预算吃满时新中继只能走 copy（2.9 保底而非 4.3）。要拿回 splice 全速需让 idle 中继释放 pipe（方案 2）。
