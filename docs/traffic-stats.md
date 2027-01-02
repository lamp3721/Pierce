# 在 Rust 里做「零干扰」的流量统计

> 目标：**在不影响速度、延迟、吞吐的前提下**，拿到可信的每隧道 / 每客户端收发字节、请求数、错误数、复用与排队指标。
> 本文以 Pierce 数据面的实现为参照（`rust/src/server/stats.rs`、`gateway/forward.rs`、`relay.rs`、`tuning.rs`），结论可以直接套到其他 Rust 网关 / 代理上。

## 0. 一句话

**统计不进每包热路径**：连接内用本地累加，只在边界（响应结束、连接关闭、定时器）写一次共享计数器；读侧只读快照，不在请求路径上聚合。

## 1. 六条原则

1. **每包零共享**：热路径上（`read`/`write` 返回后）不做共享原子写、不拿锁、不分配、不格式化。
2. **在边界结算**：一次请求/一条连接的字节数在「结束」时一次性累加；长连接按响应边界 flush。
3. **读侧无锁**：对外只暴露快照（定时生成），查询者不触碰热路径的数据结构。
4. **低频写共享**：跨连接共享的计数器只在 flush 时写一次，且用 `Relaxed`。
5. **可关闭**：有运行期（或编译期）开关；关闭时连包装都不做，成本为零，而不是「少做一点」。
6. **不读系统**：不要每请求读 `/proc`、`/sys`、`getrusage`；系统级指标放低频采样（≥ 30 s）。

## 2. 分层

```
连接内（每请求）      每连接计数器（普通 u64 / 本地原子）
      │  flush（响应结束 / 连接关闭）
      ▼
每隧道（跨连接）      TunnelStats（AtomicU64, Relaxed）
      │  每 2 s 打包一次
      ▼
快照（跨进程）        StatsSnapshot（JSON → 控制面）
      │
      ▼
控制台 / 告警        只读快照，不参与转发
```

三层各有明确职责：连接内只累加，隧道层只做低频合并，快照层只读。

## 3. 代码骨架

### 3.1 每连接计数器（无共享）

一条连接的读方向和写方向各自只有一个任务在跑，所以**不需要原子**也能安全累加：

```rust
struct ConnCounters {
    rx: u64,   // 公网 → 内网
    tx: u64,   // 内网 → 公网
}

impl ConnCounters {
    #[inline]
    fn add_rx(&mut self, n: usize) { self.rx += n as u64; }
    #[inline]
    fn add_tx(&mut self, n: usize) { self.tx += n as u64; }
}
```

如果读/写被拆成两个任务、必须共享，再用 `AtomicU64` —— 但仍然是**每连接一个**，不是每隧道一个：

```rust
struct SharedCounters { rx: AtomicU64, tx: AtomicU64 }
```

关键点：**每连接**的原子只被这一条连接访问，不会跨核争用。

### 3.2 包装流，只负责累加

把计数放进 `AsyncRead/AsyncWrite` 的包装里，和业务代码解耦：

```rust
struct CountingStream<S> {
    inner: S,
    counters: Arc<ConnCounters>,   // 或本地 &mut
    enabled: bool,                 // 连接建立时读一次开关
}

impl<S: AsyncRead + Unpin> AsyncRead for CountingStream<S> {
    fn poll_read(...) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.inner).poll_read(cx, buf);
        if self.enabled {
            if let Poll::Ready(Ok(())) = &r {
                let n = buf.filled().len() - before;
                self.counters.add_rx(n);   // 一次加法，不进共享缓存行
            }
        }
        r
    }
}
```

`enabled` 在连接建立时读一次（`AtomicBool` 的 `Relaxed` load），热路径上就是一个分支预测友好的 bool，而不是每包一次原子读。

### 3.3 在边界 flush

```rust
impl ConnCounters {
    /// 响应结束或连接关闭时调用一次。
    fn flush(&self, stats: &TunnelStats) {
        let rx = self.rx.swap(0, Ordering::Relaxed);
        let tx = self.tx.swap(0, Ordering::Relaxed);
        if rx > 0 { stats.rx_bytes.fetch_add(rx, Ordering::Relaxed); }
        if tx > 0 { stats.tx_bytes.fetch_add(tx, Ordering::Relaxed); }
    }
}
```

`Drop` 里再 flush 一次作为兜底，保证取消 / 错误路径也不丢账（`swap(0)` 保证不会重复计）。

### 3.4 隧道级计数器

```rust
struct TunnelStats {
    rx_bytes: AtomicU64,
    tx_bytes: AtomicU64,
    requests: AtomicU64,
    errors: AtomicU64,
    active_streams: AtomicI64,
}
```

- 这些字段只被「flush」和「快照」访问，写频率是每请求/每连接一次，不是每字节一次。
- 全部 `Relaxed`：统计不需要 happens-before，只要最终一致。
- 需要「当前并发」这类瞬时值时用 `AtomicI64` + RAII guard（`StreamGuard`），guard 在 `Drop` 里 `-1`。

### 3.5 定时快照，查询零成本

```rust
// 每 2 s 一次：读一遍 Relaxed 值，组装 JSON 推给控制面
fn snapshot(&self) -> TunnelSnapshot {
    TunnelSnapshot {
        rx_bytes: self.rx_bytes.load(Ordering::Relaxed),
        // ...
    }
}
```

控制台拿到的是一份普通结构体，后续排序、聚合、画图都在控制面/浏览器里做，不碰数据面热路径。

### 3.6 开关

```rust
static STATS_ENABLED: AtomicBool = AtomicBool::new(true);

// 连接建立时：
let count = if stats_enabled() { Some(ConnCounters::default()) } else { None };
```

关闭时**不包装流、不分配计数器**，热路径与没有统计时完全一致；不要写成「每包判断一次 if」。

## 4. 成本都花在哪（反面清单）

| 做法 | 代价 | 说明 |
|---|---|---|
| 每包对**共享**计数器 `fetch_add` | 缓存行在核间来回弹（cache-line bouncing） | 多核高 PPS 下最贵的错误 |
| 每请求 `Mutex` 锁统计表 | 串行化 + 调度抖动 | 高频写永远不该拿锁 |
| 每请求 `format!` / `tracing::info!` | 分配 + 系统调用（写日志） | 日志是统计的 100 倍成本 |
| 每请求读 `/proc/self/io` | 2 次 syscall + 解析 | 系统级指标放 ≥30 s 采样 |
| 每请求构造 `HashMap` / `Vec` | 分配 + 哈希 | 快照时做，不要每请求做 |
| 统计结构体和热数据共享 cache line | false sharing | 见下一节 |

## 5. false sharing 与对齐

同一个结构体里，**被不同核频繁写的字段**要分到不同 cache line：

```rust
#[repr(align(64))]
struct Padded<T>(T);

struct PerDirection {
    rx: Padded<AtomicU64>,
    tx: Padded<AtomicU64>,
}
```

经验：读方向与写方向各自被不同任务更新时，把它们分开；每连接的计数器天然独占，不需要 padding，但**每隧道**的 `rx`/`tx` 在极端 PPS 下值得对齐。

## 6. 精度：什么时候可以近似

- 字节数：精确（连接内累加，零成本）。
- 请求数：精确（每请求一次加法）。
- 错误/排队：精确（低频）。
- 系统级（CPU、RSS、FD、网卡丢包）：**采样**即可（30–60 s 一次），不要每请求。
- 超大基数（每 IP 计数）：用有界 sketch / 采样，别用无界 HashMap——统计本身会成为内存问题。

## 7. 失败路径与重复计数

- 用 `swap(0)` 而不是 `load + store`，避免竞态下重复计入。
- flush 放在 `Drop` 里兜底：取消、超时、错误返回都会走 `Drop`。
- 不要在两处都 flush（例如请求结束 + 连接关闭都累加同一批字节）：要么只在响应边界，要么只在连接关闭，明确归属。

## 8. 怎么证明「没有影响」

1. **开关对照**：同一负载跑 `PIERCE_STATS=1` 与 `0`，比较 qps / p50 / p99；差异应在噪声内。
   （Pierce 实测：L7 c32 48,424 vs 48,593 qps，p50/p99 基本一致。）
2. **计数对拍**：统计值 vs `tc`/网卡计数/对端计数，误差 < 0.1%。
3. **profile**：`perf stat -e cache-misses` 看开启统计前后是否有显著上升。
4. **系统调用**：`/proc/<pid>/io` 的 `syscr/syscw` 每请求不因统计增加。

## 9. 实测成本（Pierce，v4 基线）

- L7 明文：每请求约 **54 µs** 服务端 CPU、**29 次分配**、**4.2 次 syscall**——统计本身只占其中的加法与最终 flush，可忽略。
- 统计快照：**每 2 秒**一次，JSON 几百字节到几 KB，微秒级。
- 关闭统计（`PIERCE_STATS=0`）：qps 差异在噪声内。

> 结论：统计的成本取决于「放在哪里」，不取决于「统计本身」。把它放在连接边界，成本就是每请求几次加法；把它放进每包/每请求的共享路径，成本会以缓存一致性惩罚的形式放大几十倍。

## 10. 检查清单

- [ ] 热路径上没有任何共享原子写 / 锁 / 分配 / 格式化
- [ ] 每连接计数器独占，flush 只在边界（响应结束、连接关闭）
- [ ] `Drop` 兜底 flush，`swap(0)` 防重复
- [ ] 快照定时生成，查询不触碰热路径
- [ ] 有开关，关闭时零包装、零分配
- [ ] 系统级指标低频采样，不读 `/proc` 热路径
- [ ] 开关对照 + 对拍 + cache-miss 三项验证过
