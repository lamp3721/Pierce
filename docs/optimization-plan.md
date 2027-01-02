# 优化清单（基于 `rust-network-docs` 与 v5.3.0 代码）

> 记录时间：v5.3.0 之后。每条都写「证据 / 改法 / 怎么验收」，避免凭感觉优化。
> 知识库：`/workspace/rust-network-docs/`（分类：传输与零拷贝、连接池与预拨、UDP、HTTP L7、统计与观测、TLS、基准与环境、研究）。

## 0. 现有基线（v4 实测，容器内 splice 曾不可用）

| 路径 | 数字 | 说明 |
|---|---|---|
| L7 明文 h1 | 53.8k qps @ c200，p99 6.88 ms，54 µs/请求、29 alloc、4.2 syscall | 直连后端 133.8k qps |
| 端口映射 TCP | 2.93 GB/s（直连 4.47，65%） | copy 路径；splice 需 pipe ≥64 KiB |
| TLS 直通 | 1.47 GB/s（直连 TLS 1.46，持平） | 只嗅探 SNI，不解密 |
| UDP | p50 0.069 ms（直连 0.016），stop-and-wait 28.9k pkt/s（直连 153k） | 客户端发一个必须等回包 |
| 稳定性 | 15 分钟 40.6M 请求，非重启窗口 0 个 502/503 | 重连恢复 74–104 ms |

## 1. 值得做（按收益排序）

### P0-1 UDP 全双工 + 二进制帧（已落地）

- **证据**：知识库 `03-udp/02-stop-and-wait与并发窗口.md`：延迟 4.3×、吞吐 23%；压窗口无效（32 窗口仅 19%），因为客户端 `send` 后同步等回包才读下一帧；数据用 base64/JSON，体积 +33%、两次编解码。
- **改法（已实现，v5.4.0）**：`UDP_DATAGRAM_BIN(0x41)` = `[u16 addr_len][addr][bytes]`，写侧只用新帧、读侧兼容旧 JSON；客户端按 peer 各建 connected socket + 独立读回包 task，收发解耦；peer socket 上限 4096 随会话回收。
- **验收（已测，`docs/bench-udp-v5.json`）**：32 窗口 57,798 pkt/s / 59.2 MB/s（改前 28,958 / 29.7，**2.0×**，直连的 19%→37%）；stop-and-wait p50 0.069→0.063 ms；e2e 105/105。

### P0-2 relay 半关闭（已落地）

- **证据**：`rust/src/util.rs::copy_bidirectional_cancellable` 在任一方向结束时**同时 abort 两个方向**；冒烟里 `shutdown(SHUT_WR)` 后 8 MiB 回包被截到约 4 MB。HTTP `Connection: close`、SSH banner-first 都会踩到。
- **改法（已实现，v5.4.0）**：splice 与 copy 两条路径语义一致：一个方向 EOF 只关对端写端，另一方向继续读到 EOF；`cancel` 才双向中止。
- **验收**：`Connection: close` 不再截断；e2e 105/105。

### P1-1 L7 平台上限：每隧道上游配额 64 太小（已落地）

- **证据**：知识库 `04-http-l7/01-hyper每请求成本与分配.md`：c32→c200 只 +8%，p50 0.59→3.41 ms，直接上限是**每隧道上游配额 64**（`tuning.rs::UPSTREAM_MAX_PER_TUNNEL`），不是 hyper。池已上调到 `pool_target 64 / pool_max 512`，上游配额仍 64。
- **改法（已实现）**：`kind=domain` 增加 `upstream_max` 覆盖，可选 1–1024；缺省仍 64（`PIERCE_UPSTREAM_MAX_PER_TUNNEL`）。字段贯穿 Go 存储 / apply CONFIG / Rust RouteEntry / checkout，控制台隧道抽屉可设置。
- **验收**：对单条高并发隧道设置 128/256，观察 L7 qps/p99、`tunnel.busy`、503 次数、FD/内存上界。

### P1-2 `reuse_max` 32 与池 512 不匹配

- **证据**：知识库 `02-连接池与预拨/01-预拨池与三态模型.md`：L7 复用池每隧道 `reuse_max=32`、60 s、LIFO；池上限已从 128 提到 512。并发 >32 时多出的请求会新建上游连接（本地 connect 也是成本），复用命中率下降。
- **改法**：默认 `reuse_max` 提到 64（或按 `pool_max/8`），保留可调；观察 `reuse_hits/reuse_misses` 比例。
- **验收**：L7 c200 的 `reuse_hits/(hits+misses)` 与 p99；后端 accept 次数。

### P1-3 copy 路径：已 64 KiB + vectored，剩下的是半关闭与批量

- **证据**：`util.rs` copy 缓冲已是 64 KiB；`io.rs`/`forward.rs` 已透传 `is_write_vectored/poll_write_vectored`。因此「调大缓冲」这条已无收益（知识库同结论）。
- **改法**：不做缓冲调整；只做 P0-2 的半关闭，避免 EOF 截断被误当吞吐问题。
- **验收**：不必单列。

### P2-1 补池口径收口（优雅，不是性能）

- **证据**：知识库 `02-连接池与预拨/03-补池与饥饿观测.md`：服务端算「补多少」、客户端也算一次，靠 `pending_refill` 去重；等待队列项只有 `{tunnel, proto}`，交接规则是「同隧道且非 UDP / 整体队首」两分支。
- **改法**：服务端只报「需求数（等待者数）」，客户端用唯一公式算拨号；等待者登记 `want: bound|generic|udp`，交接变纯类型匹配。
- **验收**：FIFO/公平/超时用例不变；`pending_refill` 双计窗口消失（不出现多余 idle）。

### P3-1 frp 同机 A/B（证据，不是优化）

- **证据**：知识库 `07-基准与环境/01-压测驱动与基线数字.md` + `90-研究/01-frp代码研究.md`；跨环境数字不可直接比。
- **改法**：同机、同负载（端口映射大响应、小请求 TTFB、UDP），frp 官方二进制 vs Pierce。
- **验收**：`docs/perf-frp-ab.md`，一张表说清超没超。

## 2. 明确不做

| 项 | 原因 |
|---|---|
| thread-per-core 重写 | 推翻现有 Tokio 结构；低带宽入口下瓶颈在链路（知识库 `04-http-l7/01` 结论） |
| 追 L7 54 µs → 12 µs | HeaderMap 复用、小体内联都试过无收益；再降要换掉 hyper h1 两端 |
| 上游 h2 多路复用 / mux | 已论证的过度设计；每 host 无配额问题更大 |
| 自适应窗口 / io_uring / XDP | 跨环境收益不稳、成本高 |
| 调大 copy 缓冲 | 已是 64 KiB，wrappers 已透传 vectored，无收益 |

## 3. 文档需要修正的过时点

- 知识库 `02-连接池与预拨/01-预拨池与三态模型.md`：`pool_target 32 / pool_max 128` → 64 / 512；`pool_low` 已删（文中已注明，但参数表仍旧值）。
- 知识库 `06-tls与加密/01-SNI直通与隧道传输TLS.md`：`default_cert` 已从 v4 删除，隧道传输 TLS 用启动自签证书；ALPN `h2/http1.1` 只与隧道传输无关的业务侧已去。
- 知识库 `01-传输与零拷贝/01-splice与pipe探测.md`：基线「splice_enabled=false」是 v4 容器结论；v5.3 起 auto 会实测（本机 1 MiB pipe → enabled=true）。
- 项目 `docs/model.md` / `docs/ops.md`：确认池默认值与 `reuse_max` 说明同步到 64/512。

---

## 2027-01-03 复盘（逐篇重读 rust-network-docs 后的剩余清单）

> 上一轮 P0/P1 已落地并发版：UDP 全双工二进制帧（v5.4.0）、relay 半关闭、上游配额 128、reuse_max 64、池 FIFO 防饥饿。
> 本轮重读 17 篇知识 + 6 篇研究后的**剩余清单**（按收益排序）：

### 已完成（对照文档确认，不再列为待办）
- L1 事件驱动借连接、L2 分配收口、L5 acquire_live、L6 ready 带隧道名（A 批）
- L3 h2 参数、L4 Timer/header 超时、defer_accept、listener NODELAY、accept 分片 8（B 批）
- L7 每请求分配 39→29（D 批，剩余为 hyper 管线本身）
- 统计零干扰（D1）、rustls 缓冲 512 KiB + vectored 透传（D1/P1）、水位预取（A4）
- splice 实测选路（v5.3）、池 FIFO 防饥饿与饥饿观测（v5.3）
- 客户端 deploy/target 上报与下发预校验、zip 上传、musl 静态发布（v5.2–v5.4）

### 剩余可做
| # | 项 | 依据（知识库） | 收益 | 成本 | 状态 |
|---|---|---|---|---|---|
| 1 | frp 同机 A/B | 07-基准与环境/01；90-研究/01 | ✅ 已完成（docs/perf-frp-ab.md，v5.5.0）：三类负载 Pierce 全部领先，TCP 吞吐 10× | — | 已完成 |
| 2 | 补池记账精确化（frp `activeWorkConnRequests` 式逐请求记账，替换 pending 超时丢弃） | 90-研究/01 §5.2 | 多余 NEED_WORK 减少；客户端慢拨号时不会多要 | 中 | 待做 |
| 3 | stats 历史留存 | 05-统计与观测/02 | ✅ 已完成（v5.5.0）：60s 落盘、30 天、小时桶 API + 控制台历史视图 | — | 已完成 |
| 4 | UDP 协议级吞吐（并发在途/无序语义） | 03-udp/02 | 只有高吞吐 UDP 需求时才值得；协议级改动 | 大 | 待定 |

### 不做（维持结论）
- thread-per-core 重写、追 L7 54 µs→12 µs、上游 h2 复用、io_uring/XDP、调大 copy 缓冲（已 64 KiB + vectored）。
