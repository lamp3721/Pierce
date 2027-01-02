# frp 代码级研究（commit `ffbcb41`，2026-12-30）

> 目的：为 Pierce 的设计决策提供**代码事实**，不是 frp 使用手册。每条论断都带 `文件:行`；无法从代码确认的写「未确认」，不猜。
> 范围：`reference/frp` 本体 + 两个依赖模块的真实源码（`github.com/fatedier/golib@v0.8.5`、`github.com/fatedier/yamux@v0.4.2`，路径在 `$(go env GOMODCACHE)` 下；下文简写为 `golib/…`、`yamux/…`）。
> 不在范围：frp 文档、dashboard、插件实现细节；UDP / xtcp 只给结论（§2.5）。

---

## 1. 架构与术语（一页）

```
                 ┌─────────────── frps (Go) ───────────────┐
公网用户 ──TCP──► │ proxy listener（每个 tcp 代理一个端口）    │
                 │   accept → goroutine/handleUserTCPConn   │
                 │   → GetWorkConnFromPool()                │
                 │        └─ Control.workConnCh（每客户端一个池）│
                 │   → 写 StartWorkConn → libio.Join(userConn, workConn)
                 └───────────────▲─────────────────────────┘
                                 │ workConn（TCP 或 yamux stream）
                                 │ 帧：NewWorkConn / StartWorkConn / 数据
                 ┌───────────────┴─────────────── frpc (Go) ─┐
                 │ control 连接（长连，收发消息）              │
                 │  收到 ReqWorkConn → Connect() → NewWorkConn│
                 │  收到 StartWorkConn → 查代理 → dial local │
                 │  → libio.Join(localConn, workConn)        │
                 └───────────────────────────────────────────┘
```

| 术语 | 代码里的实体 | 说明 |
|---|---|---|
| **control** | `server.Control` / `client.Control` | 每客户端一条长连接，跑消息分发与心跳；持有 `workConnCh`（`server/control.go:406`、`:471`） |
| **workConn** | `proxy.WorkConn` 包着 `msg.Conn`（`server/proxy/proxy.go:52-58`） | 承载一条用户连接；TCPMux 开时是 yamux stream，否则是独立 TCP（`client/connector.go:142-152`） |
| **proxy** | `server/proxy.Proxy` / `client/proxy.Proxy` | 一条隧道（tcp/http/https/…）；服务端每个 tcp 代理自己 `net.Listen`（`server/proxy/tcp.go:76-90`） |
| **mux** | yamux session（`client/connector.go:112,132-137`） | 默认开启（`pkg/config/v1/client.go:156`），一条 TCP 上多路复用所有 workConn |

---

## 2. 数据面完整时序（公网 accept → 内网 dial → 双向）

以 `type=tcp` 为例（其他代理类型在取到 workConn 之后分叉）。

| # | 发生什么 | 位置 |
|---|---|---|
| 1 | 服务端为每个 listener 起 accept 循环；**每条用户连接一个 goroutine**，无并发上限 | `server/proxy/proxy.go:244-261`（`go pxy.handleUserTCPConnection(ctx, c)` 在 `:259`） |
| 2 | 用户连接进来后先过服务端插件钩子，可拒绝 | `server/proxy/proxy.go:320-324` |
| 3 | 向池要一条 work 连接：`GetWorkConnFromPool(userConn.RemoteAddr(), userConn.LocalAddr())` | `server/proxy/proxy.go:327` |
| 4 | 取池：最多尝试 `poolCount+1` 次；每次失败（写 StartWorkConn 失败）就关掉这条 workConn 再取下一条 | `server/proxy/proxy.go:157-200` |
| 5 | `Control.GetWorkConn`：`activeWorkConnRequests++`；先非阻塞取 `workConnCh`，取到且池已低于 `poolCount` → 记 `replace=true` 并立刻补发一条 `ReqWorkConn` | `server/control.go:651-672`（`replace` 在 `:667`） |
| 6 | 池空则发 `ReqWorkConn` 并**阻塞等待** `UserConnTimeout`（默认 10 s） | `server/control.go:674-690`；默认值 `pkg/config/v1/server.go:127` |
| 7 | 客户端收到 `ReqWorkConn`（异步 handler，不阻塞 control 循环）：`connectServer()` | `client/control.go:140-143`、`:282`、`:277-279` |
| 8 | `Connector.Connect()`：有 yamux session 就 `OpenStream()`，否则新建 TCP（+可选 TLS/WS/QUIC） | `client/connector.go:142-152` |
| 9 | 客户端写 `NewWorkConn`，然后**阻塞等 `StartWorkConn`** | `client/control.go:148-168` |
| 10 | 服务端 `handleConnection` 按首消息分支到 `NewWorkConn` → `Service.RegisterWorkConn`（插件 + 鉴权） | `server/service.go:665-676`、`:1082-1117` |
| 11 | 入池：`ControlManager.RegisterWorkConn` 非阻塞写 `workConnCh`；**满了直接丢弃并回错误** | `server/control.go:309-340`（`select`/`default` 在 `:334-339`） |
| 12 | 服务端拿到 workConn 后写 `StartWorkConn{ProxyName, SrcAddr/DstAddr…}`，返回连接 | `server/proxy/proxy.go:184-199`、`:60-65` |
| 13 | 客户端读到 `StartWorkConn` → `pm.HandleWorkConn` → wrapper 起 goroutine 调 `InWorkConn` | `client/control.go:167-181`、`client/proxy/proxy_manager.go:103-112`、`client/proxy/proxy_wrapper.go:257-271` |
| 14 | **客户端此刻才 dial 内网**：`libnet.Dial(host:port, WithTimeout(10s))` | `client/proxy/proxy.go:264-272` |
| 15 | 服务端把 workConn 包上加密/压缩/限流/统计，然后 `libio.Join(workConn, userConn)` | `server/proxy/proxy.go:334-351`（wrap `:266-280`，统计 `:282-304`，Join `:371`） |
| 16 | 客户端 `libio.Join(localConn, workConn)`；两侧都是两个 goroutine 对拷 | `client/proxy/proxy.go:286`；`golib/io/io.go:28-52` |

### 2.1 三条关键结论

1. **没有预拨（no pre-dial）**：内网 `dial` 发生在客户端收到 `StartWorkConn` 之后、每条连接一次（`client/control.go:167` → `client/proxy/proxy.go:264`）。服务端在用户连接一进来就把用户 socket 交给 `Join`，所以内网拨号 RTT 完整落在首字节关键路径上（`server/proxy/proxy.go:371`）。
2. **没有 splice / 零拷贝**：中继是用户态循环，固定 32 KiB 缓冲，并且**显式避免** `ReadFrom/WriteTo`（否则 Linux 上会走 `splice`）——注释原文见 `golib/io/io.go:56`。
3. **每条用户连接一个 goroutine，全链路无信号量**：`server/proxy/proxy.go:259`、`client/proxy/proxy_wrapper.go:267`；并发上限只由池与 `UserConnTimeout` 间接决定（§4.6）。

### 2.2 池空时的等待语义

`GetWorkConn` 的等待是「先到先得」：所有等的人排在同一个 channel 上，谁先被投递谁先拿（`server/control.go:681-690`）。没有优先级、没有公平队列、没有「一个用户连接只等一次」的约束——`poolCount+1` 次重试在 `GetWorkConnFromPool` 里（`server/proxy/proxy.go:157`），每次都可能再等 10 s。

### 2.3 半连接与泄漏

- 用户连接：`handleUserTCPConnection` 首行 `defer userConn.Close()`（`server/proxy/proxy.go:309`）；取池失败直接返回，用户连接被关（`:328-330`）。
- workConn：`WorkConn.Start` 写失败 → `pxyWorkConn.Close()`（`server/proxy/proxy.go:192-195`）；`libio.Join` 结束时对两端都 `Close`（`golib/io/io.go:31-34`）。
- 客户端 dial 失败：`defer remote.Close()`（`client/proxy/proxy.go:262`）关掉 workConn → 服务端 `Join` 读到 EOF → 关用户连接。**没有发现「半关闭残留」路径**：两端都是「一关全关」。

### 2.4 背压

没有任何应用层队列：copy 循环 `Read` 后直接 `Write`（`golib/io/io.go:57-80`），对端慢就把 goroutine 阻塞在 `Write` 上，压力经 TCP/yamux 窗口回传到另一端。唯一的「队列」是 `workConnCh`（容量 `poolCount+10`）和 yamux 的每流窗口（§3）。

### 2.5 UDP / xtcp（只给结论）

- **UDP**：服务端每条 `(proxy, 源地址)` 一个会话，把数据报塞进一条 workConn，客户端用 `UDPProxy.InWorkConn` 收发（`server/proxy/udp.go:109`、`client/proxy/udp.go:81`）；本质是「一会话一条 workConn」，与 Pierce 的 `proto=udp` 同构。
- **xtcp**：走 `nathole` 打洞，成功后两端直连，服务端只做信令（`client/proxy/xtcp.go:105-139`）。

---

## 3. 性能相关常量（值 / 位置 / 注释原话）

| 常量 | 值 | 位置 | 注释里写的原因（原样摘一句） |
|---|---|---|---|
| `InitialStreamWindowSize` | 512 KiB | `pkg/util/net/stream.go:32` | “NewYamuxConfig lets busy streams grow their receive windows up to 6 MiB.”（`:29`） |
| `MaxStreamWindowSize` | 6 MiB | `pkg/util/net/stream.go:33` | 同上（yamux 默认初始窗口是 256 KiB，`yamux/const.go:133`） |
| `KeepAliveInterval` | `tcpMuxKeepaliveInterval` 默认 30 s | `pkg/util/net/stream.go:34`；`pkg/config/v1/client.go:157` | “If TCPMux is true, heartbeat of application layer is unnecessary because it can only rely on heartbeat in TCPMux.”（`client.go:133`） |
| `KeepAliveTimeout` | 仅当 interval < 10 s 时设为 interval | `pkg/util/net/stream.go:36-38` | “Bound probes by the interval without shortening transport write deadlines.”（`:35`） |
| `ConnectionWriteTimeout` | 10 s（yamux 默认，frp 未改） | `yamux/mux.go:82` | “safety valve timeout … suspect a problem with the underlying connection and close it”（`yamux/mux.go:26-30`） |
| `AcceptBacklog` | 256 | `yamux/mux.go:79` | —（无注释） |
| `StreamOpenTimeout` / `StreamCloseTimeout` | 75 s / 5 min | `yamux/mux.go:84-85` | —（无注释） |
| `workConnPoolCapacityOffset` | 10 | `server/control.go:50` | —（**无注释，未确认**为何是 10；只能从用法推断是「吸收迟到连接」的余量，`:733` 的 `min(..., offset)` 支持这个解释） |
| `poolCount`（客户端） | 默认 1 | `pkg/config/v1/client.go:155` | “PoolCount specifies the number of connections the client will make to…”（`:124`） |
| `maxPoolCount`（服务端） | 默认 5 | `pkg/config/v1/server.go:191` | “MaxPoolCount specifies the maximum pool size for each proxy.”（`:174`） |
| `userConnTimeout` | 10 s | `pkg/config/v1/server.go:127` | “UserConnTimeout specifies the maximum time to wait for a work…”（`:88`） |
| `dialServerTimeout` | 10 s | `pkg/config/v1/client.go:152` | — |
| `dialServerKeepAlive` | 7200 s | `pkg/config/v1/client.go:153` | — |
| 应用层心跳（客户端） | mux 开：关（-1/-1）；关：30 s/90 s | `pkg/config/v1/client.go:158-164` | “If TCPMux is enabled, heartbeat of application layer is unnecessary…”（`:159`） |
| 服务端心跳超时 | mux 开：-1（关闭）；关：90 s | `pkg/config/v1/server.go:194-198` | “If TCPMux is enabled, heartbeat of application layer is unnecessary…”（`:193`） |
| 客户端 dial 内网超时 | 10 s | `client/proxy/proxy.go:266` | — |
| 中继缓冲 | 32 KiB（走 `sync.Pool` 分层池） | `golib/io/io.go:36`；池分层 1/2/4/8/16/32/64 KiB `golib/pool/buf.go:22-29` | “Use the supplied buffer even when a TCP connection implements WriteTo or ReadFrom.”（`golib/io/io.go:56`） |
| 客户端 TLS 会话缓存 | 64 | `client/connector.go:174` | — |
| HTTP 转发空闲池 | 60 s / 512 总 / 64 每 host | `pkg/util/vhost/http.go:58-63` | — |
| `workConnCh` 容量 | `poolCount + 10` | `server/control.go:471` | — |

---

## 4. 池与复用的精确语义

### 4.1 组成

- **每个客户端一个池**：`workConnCh` 挂在 `Control` 上（`server/control.go:471`），容量 `poolCount+10`。
- `poolCount` = `min(登录消息 PoolCount, 服务端 maxPoolCount)`（`server/control.go:460-468`）；登录消息里的值来自客户端配置（`client/control_session.go:116` ← `pkg/config/v1/client.go:126,155`）。
- 所有代理共享这一个池：`proxy.Options.PoolCount = ctl.poolCount`、`GetWorkConnFn = ctl.GetWorkConn`（`server/control.go:975-980`）。**没有 per-proxy / per-tunnel 配额**。

### 4.2 状态机

```
                 worker 启动
                     │ requestWorkConns(poolCount)        server/control.go:819-822
                     ▼
   EMPTY ──ReqWorkConn──► REQUESTING ──NewWorkConn──► QUEUED(workConnCh)
     ▲                        │                          │
     │                        │ UserConnTimeout(10s)     │ GetWorkConn 取出
     │                        ▼                          ▼
     │                     TIMEOUT ────────────────►  ACTIVE（Join，1:1）
     │                        │                          │
     │                        │ finishWorkConnRequest    │ 任一端 EOF/错误
     │                        │  refillAfter=now+10s     ▼
     └──── repair(≤10) ◄──────┘                        CLOSED（不回池）
                              checkWorkConnPool          server/control.go:717-744
```

### 4.3 借出 / 补货 / 修复（三条独立路径）

1. **消费即补**：取到一条且 `len(workConnCh) < poolCount` → 立即发一条 `ReqWorkConn`（`server/control.go:664-671`）。注意是「取走一条补一条」，不是水位线触发。
2. **未命中即请求**：池空 → 发 `ReqWorkConn` 再等 10 s（`:674-690`）；注释明确说「A miss already requests its own connection. Asking again on success would create one extra spare per concurrent miss.」（`:675-676`）——避免每个并发 miss 多要一条。
3. **失败修复**：`finishWorkConnRequest(expectReply)` 在「本次请求预期有回包但失败」或首次记账时，把 `refillAfter` 设为 `now + UserConnTimeout`；`checkWorkConnPool` 到点后补 `min(poolCount-len, 10)` 条（`:696-744`）。注释：「A failed client dial has no reply. Check the idle reserve once after allowing userConnTimeout for startup, replacements or late replies.」（`:693-695`）——客户端 dial 失败时服务端收不到任何回包，只能靠定时器兜底。

### 4.4 记账语义

- `activeWorkConnRequests`：正在等待/正在发请求的数量（`:651` 增、`:699` 减，字段在 `:409`）；`checkWorkConnPool` 只在它为 0 时补货，避免和活跃请求打架（`:718-722`）。
- `finishWorkConnRequest` 的 `expectReply` = `replace || err != nil`（`:654`）：只有「本该有回包却没拿到」才推后修复期限；成功 miss 不推后，避免把期限无限延后（`:697-699` 注释）。
- 池满时新 workConn 被丢弃并回错误（`server/control.go:334-339`），不是排队。

### 4.5 复用

- **TCP/HTTPS 代理不复用**：一条 workConn 只服务一条用户连接，`Join` 结束即关（`server/proxy/proxy.go:351-353`）。
- **HTTP 代理复用**：靠标准库 `http.Transport` 的空闲池（60 s、512/64，`pkg/util/vhost/http.go:58-63`），每次 `DialContext` 才向池要 workConn（`server/proxy/http.go:117`）；复用判定完全交给 `net/http`，frp 自己不记账。

### 4.6 已知边界（代码事实，不是猜测）

- **等池可叠加**：`poolCount+1` 次重试（`server/proxy/proxy.go:157`）× `userConnTimeout` 10 s = 默认 20 s、`maxPoolCount=5` 时 60 s；这期间用户连接一直开着。
- **并发无上限**：每条用户连接一个 goroutine（`server/proxy/proxy.go:259`），池空时全部阻塞在 `GetWorkConn`；慢客户端 + 高并发会同时占 FD 与 goroutine。
- **池是客户端级共享**：一条隧道打满 `poolCount` 会挤占同一客户端其他隧道的 workConn（`server/control.go:471` + `:975-980`）。
- **无健康检查**：池里的 workConn 是否已死只在取用时通过「写 StartWorkConn 失败」发现（`server/proxy/proxy.go:192-199`）；空闲连接死掉不会被主动摘除。

---

## 5. 与 Pierce v3 的逐条对照

> 「我们」指 `docs/archive/design.md`（v2.2.0/v3）描述的当前实现：`tunnel_listen :5000` / `public_listen :80/:443`、Ready/Idle/Reusable 三态池、`pool_target 32`、`splice`、`proto=udp`、`local=unix:`。

| # | 主题 | frp 怎么做 | Pierce 怎么做 | 谁更好 | 可借鉴 / 可验收建议 |
|---|---|---|---|---|---|
| 1 | 内网 dial 时机 | 收到 `StartWorkConn` 后每条连接现拨，10 s 超时（`client/control.go:167`、`client/proxy/proxy.go:264-272`） | 单隧道绑定直连：启动即预拨 local 进 Ready 池，网关零帧取用 | **我们**：把拨号移出首字节路径 | 保持；用 P2「0 额外 RTT」守住，并加一条断言：单隧道首连接不产生内网 dial（dial 次数 == 池大小，不是 池大小+1） |
| 2 | 池的归属 | 每客户端一个池，所有代理共享（`server/control.go:471`、`:975-980`） | 每客户端 Idle/Ready + 每 `mode=http` 隧道 Reusable | **我们**（per-tunnel 复用隔离更好）；共享 Idle 两边一样 | 给「一个隧道打满不影响另一隧道」加一条并发用例：A 隧道 64 并发时 B 隧道 p99 不超过基线 2× |
| 3 | 补池触发 | 消费即补 + 失败后定时修复（`server/control.go:664-671`、`:696-744`） | borrow 后按 `pool_target-(ready+idle+inflight)` 对账，100 ms 去抖 | **我们**（按差额补齐，抗突发） | 借 frp 的「失败修复」思路：workConn 迟迟不到时，在 `1×dial_timeout` 后主动补一次且只补一次；验收：杀掉客户端 1 s 再恢复，池在 2×timeout 内回到 target |
| 4 | 借空等待 | 每次 `GetWorkConn` 最多等 10 s，且 `poolCount+1` 次重试（`server/control.go:686`、`server/proxy/proxy.go:157`） | 2 s 预算、15 ms 重试、失败即回 502 | **我们**（尾延迟可控） | 不借；补一条回归：并发 2×target 时 99 分位等待 ≤ 2 s，无 20 s 长尾 |
| 5 | 中继拷贝 | 32 KiB 用户态缓冲，显式避开 `ReadFrom/WriteTo`（`golib/io/io.go:36,56`） | Linux `splice(2)` 双向零拷贝，非 Linux 64 KiB 循环 | **我们**（syscall 与拷贝都更少） | 不借；把 frp 的「显式禁用 splice」写进对照材料，说明这是他们的保守选择而非最优 |
| 6 | 连接复用 | TCP/HTTPS 不复用；HTTP 交给 `http.Transport` 空闲池（60 s/512/64，`pkg/util/vhost/http.go:58-63`） | 显式 Reusable 池：`http_idle_per_tunnel` 32、60 s、LIFO、借还记账 | **我们**（可观测、可限流、按隧道隔离） | 借他们的「键含 route+endpoint」教训：确认我们的复用键是隧道而不是 host，避免换域名穿透复用；验收：同一隧道改域名后旧连接不复用 |
| 7 | 限流 | 每代理 `rate.Limiter`，**burst = 1 秒的字节数**，每个读写块 `WaitN`（`pkg/util/limit/limiter.go:31`、`conn.go:45-75`） | 目前无限流 | **frp 有、我们无**（功能缺口） | 可选借鉴，但必须收小 burst：`burst = min(64 KiB, rate/10)`；验收：限 1 MiB/s 时实测 ≤1.05 MiB/s，未配置时限流包装为 nil、bench 不退化 >2%（`conn.go:26-29` 的 nil 短路可照抄） |
| 8 | 真实源地址 | `StartWorkConn` 带 src/dst，可选 PROXY protocol 头（`server/proxy/proxy.go:184-191`、`client/proxy/proxy.go:247-256`） | 只有 `mode=http` 的 XFF；`port/tcp/https` 内网看不到真实 IP | **frp 有、我们无** | 借鉴：`mode=port/tcp/https` 增加可选 PROXY v1/v2，由服务端在 workConn 前缀写一次；验收：开启后后端 `RemoteAddr` 为公网地址，关闭时字节数不变 |
| 9 | 多流方案 | yamux 默认开（`pkg/config/v1/client.go:156`），窗口 512 KiB→6 MiB（`pkg/util/net/stream.go:32-33`） | 不做 mux，靠 32 条独立 TCP 聚合 | **我们**（无跨流队头阻塞、可 splice） | 不借；但可借他们的窗口参数意识：若未来上 QUIC，初始流窗口不应低于 512 KiB（`stream.go:32`） |
| 10 | 心跳 | mux 开时关应用层心跳、靠 yamux keepalive 30 s（`client.go:158-164`）；否则 30/90 | control PING 15 s、45 s 判死；未附着 work 55/90 | **我们**（显式、可观测、分层） | 不借；保留 yamux 那套「ping 失败即判会话死」的简单语义作为对照（`yamux/session.go:548-560`） |
| 11 | 失败回报 | 用 `StartWorkConn.Error` 字符串回错误（`server/service.go:674-676`） | 失败即关 workConn → 网关 EOF（无错误帧） | **我们**（无字符串契约） | 不借字符串错误；若要可观测，用 `error_code` 字段（我们审计里已有这条） |

### 5.1 最值得采纳的 3 条（结论）

1. **失败修复定时器**（#3）：workConn 请求发出后若在 `1×dial_timeout` 内没回来，补一次且只补一次——解决「客户端 dial 失败时服务端永远不知道」的静默缺口（frp 用 `refillAfter` 处理，`server/control.go:693-744`）。验收：丢一条 workConn 后池在 2×timeout 内回到 target。
2. **真实源地址 / PROXY protocol**（#8）：`port/tcp/https` 目前内网只能看到客户端地址，frp 用 `StartWorkConn` 的 src/dst + 可选头解决（`server/proxy/proxy.go:184-191`）。验收：开启后后端看到公网 IP，关闭时 0 字节开销。
3. **可选限流的实现骨架**（#7）：`limiter == nil` 时 `NewConn` 直接返回原 conn（`pkg/util/limit/conn.go:28-30`），零成本；有配置时才包一层。验收：未配置时 bench 不退化，配置 1 MiB/s 时误差 ≤5%。

### 5.2 最该警惕的 2 条

1. **`poolCount+1` 次重试 × 10 s 等待**（#4）：默认就有 20 s 的头阻塞窗口，`maxPoolCount=5` 时 60 s（`server/proxy/proxy.go:157` + `server/control.go:686`）。任何「重试 + 长超时」组合都会把故障放大成延迟长尾。
2. **池是客户端级共享、无 per-tunnel 配额**（#2）：一条隧道打满 `poolCount` 会饿死同客户端其他隧道（`server/control.go:471`、`:975-980`），而且没有健康检查，死连接要等到「写 StartWorkConn 失败」才被发现（`server/proxy/proxy.go:192-199`）。

---

## 6. 明确「不借鉴」清单

| 项 | 代码事实 | 不借鉴的理由 |
|---|---|---|
| yamux / TCPMux 默认开 | 默认 `true`（`pkg/config/v1/client.go:156`）；所有 workConn 是同一 TCP 上的 stream（`client/connector.go:142-149`） | 一条 TCP 上的所有流共享拥塞窗口与写锁；frp 自己要把初始窗口从 256 KiB 抬到 512 KiB、上限 6 MiB（`pkg/util/net/stream.go:32-33`）来缓解窗口爬升，说明默认多流在长肥管道上是要额外调参的。我们要的是可 `splice` 的 1:1 裸字节（`golib/io/io.go:56` 明确放弃 `ReadFrom`），两者目标冲突 |
| 客户端级单一 workConn 池 | `workConnCh` 挂在 `Control` 上（`server/control.go:471`），所有代理共用 `ctl.GetWorkConn`（`:975-980`） | 没有 per-tunnel 隔离，一条隧道可耗尽全客户端池；我们的 Reusable 池按隧道计（`docs/archive/design.md` §4.1）正是为了避免这个 |
| `poolCount+1` 重试 + 10 s/次 | `server/proxy/proxy.go:157`、`server/control.go:686` | 最坏 20–60 s 头阻塞，且每次重试都重新排队；我们的 2 s 预算 + 单次重试是可验收的尾延迟上限 |
| 无并发上限的 accept goroutine | 每条用户连接一个 goroutine（`server/proxy/proxy.go:259`），池空时全部阻塞 | 高并发 + 慢客户端会同时占 FD/goroutine；我们需要在入口做并发/排队上限（否则 `pool_max` 只是间接约束） |
| 限流 burst = 1 秒字节数 | `burst := min(bytes, maxInt)`（`pkg/util/limit/limiter.go:31`）；每块 `WaitN`（`conn.go:45-75`） | 100 MiB/s 的配置允许 100 MiB 瞬时突发，起不到「硬上限」作用；若做，burst 必须远小于 1 s |
| 用字符串回错误 | `StartWorkConn.Error`（`server/service.go:674-676`） | 字符串即契约，改文案就破坏调用方；我们已统一 `PierceError`/错误码 |
| 每连接加密 + 压缩包装 | `pkg/util/net/stream.go:44-59`、`:86-89`，两端各包一层 | 每字节多 1–2 次用户态拷贝，直接抵消 `splice`；我们的机密性放在 TLS/`pierce/1`，数据面保持裸字节 |
| 端口管理 probe-then-bind | `server/ports/ports.go:201-240`：先 `Listen` 探测再关，真正监听在 `server/proxy/tcp.go:76-90` | 两段式存在 TOCTOU；我们一次 `bind` 原子占用，冲突进 `port_errors`（`docs/archive/design.md` §3.7） |
| 无健康检查的空闲池 | 只有写 `StartWorkConn` 失败才发现死连接（`server/proxy/proxy.go:192-199`） | 我们已有借出前 `probe_now`/重借一次（`docs/archive/design.md` §4.4 的 C7），应保留而不是退回 frp 的「用时才发现」 |

---

## 7. 未确认项（不猜）

1. `workConnPoolCapacityOffset = 10` 的取值依据：代码无注释（`server/control.go:50`），只能确认它被用于 channel 容量（`:471`）与修复上限（`:733`），无法确认「10」是否来自实测。
2. frp 自己的端到端性能数字：本次只读代码，未跑 `make bench`/`make e2e`，因此不引用任何 throughput/latency 数值。
3. QUIC connector 的 `MaxIdleTimeout/MaxIncomingStreams/KeepalivePeriod` 默认值：`pkg/config/v1/client.go` 里未见 `QUIC.Complete()` 的默认赋值细节（只有调用点），未逐行确认。
4. `http.Transport` 空闲池的复用是否覆盖「同一 workConn 上多个请求」：从 `pkg/util/vhost/http.go:59-63` 只能确认空闲池参数，具体复用命中率未测量。
