# Pierce 数据面深读报告（v3.0.0）

> 目的：把「低延迟/高吞吐」从文档层面的判断，落到**具体行号、具体机制**。
> 方法：逐行读热路径文件；每个结论都给出 `文件:行` 与可验证的后果。
> 与 `docs/archive/perf-v3.md` 的关系：那篇是设计与阶段；本篇是它的**代码依据**，并纠正它三处与代码不符的说法。

## 1. 读了多少

| 文件 | 行数 | 深度 |
|---|---:|---|
| `rust/src/io.rs` | 230 | 逐行 |
| `rust/src/util.rs` | 311 | 逐行 |
| `rust/src/splice.rs` | 278 | 逐行 |
| `rust/src/server/pool.rs` | 683 | 逐行（状态机 + 借还 + 复用池） |
| `rust/src/server/gateway/forward.rs` | 614 | 逐行（L7 每请求路径） |
| `rust/src/server/gateway/tls.rs` | 60 | 逐行 |
| `rust/src/server/mod.rs` | 1135 | 热路径逐行（`apply`/`acquire`/`maybe_replenish`/`snapshot`），测试段跳过 |
| `rust/src/client.rs` | 1892 | 热路径逐行（`work_conn_once`/`dial_local`/补池/`attach_local`），update/webui 段未读 |
| `rust/src/server/routing.rs` | 549 | 逐行 |

**未读**：`client_update.rs`、`client_webui.rs`、`server/control.rs`、`server/admin/*`、UDP 中继细节、`scripts/e2e.sh` 全文。
下列结论只覆盖读过的范围；未读部分不做推断。

## 2. L7 一个请求实际走的路（带行号）

```
public 443/80
  └─ gateway/mod.rs:211  pair.l7 握手（ALPN: h2 + http/1.1）
      └─ forward.rs:417  serve_l7
          ├─ 438  hyper_util auto::Builder::new(TokioExecutor::new())   ← 无 timer、无 http2 配置
          └─ 455  handle_http
              ├─ 455-463  host_header = ...to_string()                  ← 分配 1
              ├─ 461-463  route_host = host.clone()                     ← 分配 2
              ├─ 464      path = req.uri().path().to_string()           ← 分配 3
              ├─ 466      entry.upstream_for(&path) → Option<String>    ← 分配 4（无 paths 也 clone）
              ├─ 477      original_host = host.clone()                  ← 分配 5
              ├─ 482      checkout(...)
              │   ├─ 290  reuse_key = format!("{tunnel}\0{upstream}")    ← 分配 6
              │   ├─ 291  pool.take_reuse(&reuse_key)   命中 → 0 次租借
              │   └─ 301-327 未命中 → 15 ms 轮询借连接（见 §3 L1）
              └─ 488  make_upstream_request → HeaderMap 重建 + 3 次 format!（分配 7-10）
```

结论：**h1 keep-alive 命中复用池时，一个请求仍有 ~10 次堆分配**，全部发生在 `handle_http` 到 `send_request` 之间；这解释了 `bench-baseline` 里「每连接 37 次分配、138 KB」的量级。

## 3. 发现（按收益排）

### L1 借连接是 15 ms 轮询，而且有两份实现

- `server/mod.rs:742-800`（`acquire`）：`pool.borrow` 失败 → `maybe_replenish(force=true)` → `sleep(15ms)` → 重试，上限 `BORROW_WAIT = 2s`（`mod.rs:53`）。
- `gateway/forward.rs:297-327`（`checkout`）：**另一套**同样的循环，常数不同（`ATTACH_WAIT = 2s`，`forward.rs:40`），且绕过了 `acquire` 的统计口径（用 `>1ms` 这种启发式判命中/等待）。
- 对照：客户端侧补池已经是事件驱动 —— `client.rs:1155-1159` 用 `state.work_notify.notified()` + 200 ms 兜底 tick，`client.rs:1169` 在连接空出时 `notify_one()`。**服务端没有对应的通知**：`pool.register_work`（`pool.rs:299`）不给任何等待者发信号。

后果：冷池/突发时，即使新工作连接 1 ms 内就注册好了，请求也要空等满一个 15 ms tick；每个 tick 还各拿两次全局锁、发一次 `NEED_WORK`。2 s 的 deadline 意味着最坏 133 次空转 —— 这是 §2 里「p99 出现 2 s 量级尖刺」的机制来源，不是「池不够大」。

修法（小而准）：
1. `Pool` 增加 `tokio::sync::Notify`（按 client 或全局均可，注册是低频事件）；`register_work` 末尾 `notify_waiters()`。
2. 等待改成 `select! { _ = notify.notified() => 重试, _ = sleep(剩余deadline) => 超时 }`。
3. 删掉 `checkout` 里的那份循环，统一走 `acquire`/`acquire_live`（否则两份常数会继续各自漂移）。

预期：冷池首包 ≥15 ms → ≈1 ms；突发 p99 跟随客户端补池的真实时延，而不是 tick 粒度。

### L2 每请求的字符串分配可以整体消掉

| 位置 | 现状 | 改法 |
|---|---|---|
| `forward.rs:290` | 每请求 `format!` 出复用键 | `RouteEntry` 在 `apply` 时预算 `reuse_key: Arc<str>`，每请求只 clone Arc |
| `routing.rs:55` `upstream_for` | 返回 `Option<String>`，`self.local.clone()` | 返回 `Option<&str>`；`paths` 在 apply 时按 prefix 长度**降序**排好，取「首个匹配」即可，省掉 `max_by_key` 的 O(n) 与比较 |
| `forward.rs:455-463,477` | host 字符串 `to_string()` + 两次 `clone()` | `HeaderValue` 本身就是零拷贝 clone：`req.headers().get(HOST).cloned()` 保留下来即可，不要再转 `String`；`original_host` 只在需要改写 Host 时构造 |
| `forward.rs:464` | `req.uri().path().to_string()` | `&str` 足够（`upstream_for` 拿 `&str`），生命周期绑在 `parts` 上 |
| `forward.rs:488+` `make_upstream_request` | 逐 header append + 3 次 `format!` | `X-Forwarded-*` 用 `BytesMut` 一次拼好再切分；`X-Forwarded-Host` 只在 host 变化时写 |

预期：h1 每请求分配 10 → 3~4 次，直接在 `bench` 的 h1 c32/c200 组体现（当前 49.6k / 56.6k rps）。

### L3 h2 完全没有调参，而且 **h2 的 L7 是可达的**（纠正之前的结论）

- `forward.rs:438` 只有一个 `auto::Builder::new(...)`，**没有任何 `.http2()` / `.http1()` 配置** → 流/连接窗口、`max_frame_size` 全是 hyper 默认。
- 之前会话报「v3 控制面不下发 `https.paths`，所以 h2 L7 从公开 API 不可达」——**不准确**。`gateway/mod.rs:211` 用 `pair.l7` 完成握手，`l7` profile 宣告 `h2`+`http/1.1`（`server/tls.rs:78`、`gateway/tls.rs:47`）。因此「浏览器 ALPN h2 打 443 → `https.backend=plain`」就进入 `serve_l7` 的 h2 分支；只是该线路是 https 侧、没有 `paths`，所以只有单上游。**bench 可造**：站点只配 `https` 块 + 托管证书，`curl --http2` 打 443。

修法：`.http2().initial_stream_window_size(8 MiB).initial_connection_window_size(32 MiB).max_frame_size(64 KiB).adaptive_window(true)`。
验收：`tc netem delay 20ms` 下大响应吞吐 ≥1.5×；loopback 不计（会低估）。

### L4 L7 没有 header 读超时（健壮性 + 池占用）

`forward.rs:438` 没注入 `Timer`，因此 http1 的 `header_read_timeout` 与 http2 keep-alive 都无法启用。慢速头（slowloris）能无限期占住——而工作连接是**从池里借的**，占一个就少一个，等于把延迟问题转成容量问题。

修法：`auto::Builder::new(TokioExecutor).timer(TokioTimer::new())` + `http1().header_read_timeout(30s)` + `http2().keep_alive_interval(30s)`。

### L5 L7 借到的连接没有活性探测（导致 POST 吃 502）

- 透传/端口路径用 `acquire_live`（`mod.rs:801`）—— 先 `probe_now`（`mod.rs:814`）探一下，死连接丢掉重借一次。
- L7 的 `checkout` 直接 `pool.borrow` 然后 `http1::handshake`，**没有探测**；池里被对端关掉的连接表现为 handshake 失败 → `.ok()?` → `handle_http` 返回 502。
- 兜底只有 `forward.rs:475,508` 的「GET/HEAD 且无 body 时重试一次」。**POST 直接 502**。

后果：客户端重启、空闲连接被对端回收后的第一波请求里，非幂等请求会失败。
修法：`checkout` 改走 `acquire_live`（把 `upstream` 传进去），与 L1 的合并一起做。

### L6 `pop_ready` 在全局锁里做 O(|ready|×|works|)

`pool.rs:340-360`：`slot.ready.iter().position(|id| slot.works.iter().find(|w| w.id == *id) ...)`。
`pool_max = 128` 时最坏 ~1.6 万次比较，且在 `inner` 这一个全局 `Mutex` 里；借连接、注册、关闭、统计快照、补池对账全抢同一把锁（`pool.rs:178-182`）。

修法：`ready: VecDeque<(u64, String)>`（入队就带上 tunnel 名，直接匹配，不需要回查 `works`），或 `works: HashMap<u64, WorkEntry>`。这是纯局部改动，不需要换锁结构。

### L7 D1（vectored write）在当前 bench 里测不出收益

`io.rs:108-121` 的透传是对的（单测锁定两段 buf 不被合并），但 bench 的 L7 组是 1 KiB 响应：hyper 本来就把头和短 body 合并成一次写，向量写没有用武之地。它的价值在**多段写**（h2 帧、大 body、chunked）。
要在 bench 里加「16 KiB POST 请求体 + 64 KiB 响应体」组，D1 才有判别力。当前把它算作「正确性已锁定、收益待测」比算作「P1 已完成收益」更诚实。

## 4. 对 `docs/archive/perf-v3.md` 的纠正

| 原文 | 实际 |
|---|---|
| §12 P1-B「`ServerConfig` 上 `set_buffer_limit`」 | rustls 0.23 的 limiter 在 `ConnectionCommon` 上，必须在握手前经 `accept_with`/`connect_with` 设置（代码已如此，文档需同步） |
| §5.1「chunk = min(pipe_capacity, 256 KiB)」 | 实际是 `min(生效容量, 1 MiB)`；且 `new_pipe` 里 `F_SETPIPE_SZ` 的请求值必须来自独立常量（原实现请求值取自系统默认容量 = 空转而一次没放大，已单独派修） |
| §5.3/§12「在 `forward.rs` 的 `http2::Builder` 上调窗口」 | 实际是 `hyper_util auto::Builder` 的 `.http2()`；并需删掉「h2 L7 不可达」的说法（见 L3） |
| 未提及 | L4（无 header 超时 / 无 Timer）、L5（L7 无活性探测 → POST 502）、L6（`pop_ready` 复杂度） |

## 5. 参考项目代码对读（frp / ProxyDeck）

这一轮按「要深读推荐项目」的要求，把两个项目的**代码**读完了，不只是文档。结论按「能直接用」「值得借鉴」「不抄」三档。

### 5.1 ProxyDeck（`/workspace/proxydeck/dataplane/l7`，读 `tuning.rs` 61 行 / `server.rs` 465 / `http1_client.rs` 1101 片段 / `proxy.rs`、`streams.rs`、`tls.rs` 相关点）

**能直接用的（我们没做，且便宜）**

| 他们的代码位置 | 内容 | 我们现状 | 建议 |
|---|---|---|---|
| `server.rs:105-120` `enable_tcp_defer_accept` | listener 上 `TCP_DEFER_ACCEPT`：accept 通知延迟到客户端发数据，省掉**新连接的第一个 read + epoll 往返** | 无 | 加到 `util::bind_listener_socket`（socket2 有对应选项），Linux 专属 |
| `server.rs:93-103` | `TCP_NODELAY` 设在**监听 socket**，Linux 自动继承给 accept 出来的连接，于是省掉每连接一次 `setsockopt` | 我们每连接 `tune_tcp`（`util.rs:164-178`）做 nodelay + quickack + keepalive，**每连接 3 个 setsockopt** | listener 上设 nodelay；keepalive 仍在每连接设（无法继承），quickack 也留在 listener 上试 |
| `server.rs:148-163` `bind_listeners` | 每个分片 `set_reuseaddr + set_reuseport + set_nodelay`，`listen(4096)` | 我们有 reuse_addr/reuse_port，没有 nodelay，也没有 defer_accept | 同上合并 |
| `server.rs:105-115` `listener_shards` = `clamp(cores, 1, 8)` | accept 分片数上限 8 | 我们 `accept_loops`（`server/mod.rs:221-226`）是 `clamp(1, 4)`，**上界更小** | 提到 `min(cores, 8)`（§5.3 已写，这里给到代码位置） |
| `server.rs:139+` `HEADER_READ_TIMEOUT = 15s`、`MAX_HTTP_CONNS = 4096` | http1 header 读超时 | 我们 `forward.rs:438` **无 Timer**，header 超时用不上（见 L4） | 加 `TokioTimer` + `http1().header_read_timeout(15s)`，数值直接抄他们 |
| `server.rs:415-423` | h2 参数：`initial_stream_window_size 8 MiB / initial_connection_window_size 32 MiB / max_frame_size 64 KiB / max_send_buf_size 4 MiB` | 我们 `forward.rs:438` 无任何 http2 配置（L3） | 直接照抄这四个（`auto::Builder.http2()`），理由见 L3 |
| `tls.rs:75`、`tls.rs:386-419` | `set_buffer_limit(512 KiB)` 在握手前经 `into_stream_with` 设；h2 客户端侧同样设窗口 | 我们 D2 已做（`gateway/tls.rs`），但**客户端侧**（连服务端、以及连内网 TLS 上游）只设了 buffer，没设 h2 窗口 | L3 一并覆盖 |
| `http1_client.rs:851` `HEAD_BODY_MERGE_LIMIT = 64 KiB` | 请求头与第一块 body ≤64 KiB 时**一次写**发出 | 我们 `make_upstream_request` 头体分开写 | P2，与 L2 同批 |
| `http1_client.rs:386-395` `BODY_BATCH = 64 KiB` | body 读成批再发（减少小写 syscall） | 我们是逐块转发 | P2 |

**他们的写法，与我们一处**

- `server.rs:375-390` 的注释明确写了「这两个方法（`poll_write_vectored`/`is_write_vectored`）必须实现，否则策略失效」——和我们的 D1 是同一处坑，他们注释在**行内**，说明是踩过之后补的。
- `tuning.rs` 是**每个常量带实测理由**的写法（`STREAM_WINDOW` 注释写明「默认 1–1.25 MiB 把 300ms WAN 上传卡在 3–4 MB/s」）。**我们该照这个写自己的 `tuning.rs`**，把 L3 的四个 h2 值和 D2 的 TLS 值统一收口，避免数字散落（见 §6）。

**不抄的**

- `tls.rs`/`proxy.rs` 的 `LazyConfigAcceptor` 多配置选择（mtls_h2/h1/h1 四种配置）——那是它们的证书体系复杂度，我们的三 profile 够用。
- HTTP/3（h3）相关全部：我们不做 h3。
- XDP/L4 的那层：§9 已排除。

### 5.2 frp（`/workspace/pierce/reference/frp`，读 `pkg/util/net/stream.go`、`client/proxy/proxy.go`、`client/connector.go`、`server/control.go` `GetWorkConn`）

**与我们文档/认知不一致的两点（需要纠正）**

1. **frp 不是「每连接都向控制面要一次」**：它有工作连接池。`server/control.go:461-471` `workConnCh: make(chan *proxy.WorkConn, poolCount + 10)`，`GetWorkConn`（`:638-695`）先非阻塞取，**取到后若 `len(workConnCh) < poolCount` 就立刻补发 `ReqWorkConn`**（预取水位）；池空时发一个请求并等 `UserConnTimeout`。另外 `activeWorkConnRequests` / `finishWorkConnRequest` 负责把「等连接的请求」计数，避免失败的对端把超时一直往后推 —— 这套记账比我们 `Pool::reconcile_refill` 的「2 s 过期丢弃 pending」更精确（我们是粗对账，他们是逐请求记账）。
   → 但 frp 的池是**按控制消息申请**的：每条 work 连接要靠一次 `ReqWorkConn` → 客户端建流的往返，只是被水位预取摊薄。我们 bound-direct 的 `Ready` 连接是**零往返**，这一点上我们更好；**我们缺的是 frp 的「记账精确度」**（`reconcile_refill` 的 pending 会在 2 s 后丢弃，长队列下可能多要一次）。
2. **frp 默认就用 yamux 复用**：`client/connector.go:121-152`，`TCPMux` 默认 `true`（`pkg/config/v1/client.go:156`），`Open()` 建一条 `yamux` 会话，`Connect()` 从 `muxSession.OpenStream()` 取流，窗口 `InitialStreamWindowSize 512 KiB / MaxStreamWindowSize 6 MiB`（`pkg/util/net/stream.go:26-38`）。
   → 所以「frp 没有 mux、我们不该回退 mux」这个表述要改准确：**frp 用了用户态 mux（代价是牺牲 splice 零拷贝），我们没用 mux（代价是 FD 与握手），但我们的连接是预拨好的**。结论不变（我们不需要 mux），但理由要写成「frp 为了减少 FD 和握手付出了用户态分帧、无法 splice 的代价；我们的 pool + 预拨 + bound-direct 在低延迟上已覆盖其目标，同时保住零拷贝」，而不是「frp 没有 mux」。

**值得抄的两点**

- `GetWorkConn` 的**水位预取**（取到即看水位补一条）—— 我们的 `checkout` 只在 borrow 失败时才 `maybe_replenish(force=true)`，取到后也补了一次，但**没有水位判断**，等于「每借一条补一条」的激进模式。可以在 `checkout` 成功路径改成 frp 式水位：取到时若 `idle + ready < pool_target` 才补，减少不必要的 `NEED_WORK`。
- `activeWorkConnRequests` 记账 —— 替换 `reconcile_refill` 的 pending 定时丢弃，或至少把 2 s 阈值改成「超过客户端心跳周期才丢弃」。

**不抄的**

- 加密/压缩连接包装（`encryptedConn`/`compressedConn` 每方向一把锁）：我们 v3 没有传输层加密/压缩，等需要时再谈，且那种锁在高并发下是性能负担。
- yamux 本身、KCP、WebSocket 传输：见 §9。

### 5.3 据此更新的动作清单

| # | 项 | 来源 | 收益 | 成本 |
|---|---|---|---|---|
| 1 | **L1** 事件驱动借连接 + 合并两份循环 | 深读自己代码 | 最大 | 中 |
| 2 | **L5** L7 走 `acquire_live` | 同上 | 消除 POST 502 | 小 |
| 3 | **L6** `ready` 队列带 tunnel 名 | 同上 | 锁内工作量 | 小 |
| 4 | **L2** 消每请求分配 | 同上 | h1 rps | 中 |
| 5 | **TCP_DEFER_ACCEPT + listener `NODELAY`** | ProxyDeck `server.rs:93-120,148-163` | 每个新连接省 1 次 read+epoll 往返、省 1-3 次 setsockopt（新建连接路径，正是我们的 A 类延迟） | 小（`util.rs:128-150`） |
| 6 | **`TokioTimer` + header 读超时 15s** | ProxyDeck `server.rs:139+` | 抗 slowloris（L4 同一处代码） | 小 |
| 7 | **h2 四参数**（8 MiB / 32 MiB / 64 KiB / 4 MiB） | ProxyDeck `server.rs:415-423` | 高 RTT 吞吐 | 小（`forward.rs:438`） |
| 8 | **accept 分片上界 4 → min(cores, 8)** | ProxyDeck `server.rs:105-115` | 多核大流量 | 小（`server/mod.rs:221`） |
| 9 | **`tuning.rs` 收口所有常量** | ProxyDeck `tuning.rs` | 防数字漂移（我们已散落在 `splice.rs`/`tls.rs`） | 小 |
| 10 | frp 式水位预取 / 精确记账 | frp `GetWorkConn` | 减少多余 `NEED_WORK`、改善补池精度 | 中（与 L1 同批） |

## 6. 排序后的动作

| # | 项 | 收益 | 成本 | 验收 |
|---|---|---|---|---|
| 1 | **L1** 事件驱动借连接 + 合并两份循环 | p99 尖刺消失，冷池首包 15 ms → ~1 ms | 中（`pool.rs` + 两处调用点） | 「500 并发 × pool 32」不再出现 >1 s 等待；`borrow_waits` 的 `wait_us_max` 降到毫秒级 |
| 2 | **L2** 消掉每请求分配 | h1 rps 与 p50 直接改善 | 中（`routing.rs` 返回 `&str` 会牵动 `RouteEntry` 构造） | 每请求分配 <5；h1 c200 rps ≥ +10% |
| 3 | **L5** L7 走 `acquire_live` | 消除 POST 502 | 小 | 杀客户端后立刻 POST，成功（重借一次） |
| 4 | **L6** `ready` 队列带 tunnel 名 | 借连接锁内工作量线性下降 | 小 | 微基准/压测 p99 改善；`pool_max=128` 下无退化 |
| 5 | **L3** h2 窗口 | 高 RTT 大响应 ≥1.5× | 小 | netem 20 ms 前后对比 |
| 6 | **L4** Timer + header 超时 | 抗 slowloris，防池被占死 | 小 | 半开连接 30 s 内被回收 |
