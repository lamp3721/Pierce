# frp 机制分析（对照 Pierce）

范围：`reference/frp`（module `github.com/fatedier/frp`，go 1.26）。**行号均对应本仓库该目录**。
一句话结论：frp = 「control 连接 + 按需 work 连接池 + yamux 多路复用 + vhost 域名分流」。功能全，但**默认 `tcpMux` 把全部流塞进一条 TCP**，且**冷路径上每新建一条后端连接都要走控制面往返 + 客户端现拨内网**——Pierce 只用 pool（用了就补的连接池、1:1 裸转发）正是针对这两点；v1.1 更是把 mux 直接删掉。

---

## 1. 连接模型：control 连接 + work 连接

### 1.1 建链流程

1. 客户端先建 control 连接发 `Login`（带 `PoolCount`：`client/control_session.go:116`），服务端 `ControlManager` 用 runID 做会话代次登记（`server/control.go:82-110`）。
2. 服务端算 `poolCount = min(客户端 PoolCount, 服务端 MaxPoolCount)`（`server/control.go:451-473`），在 control 上连发 `poolCount` 个 `ReqWorkConn`（`server/control.go:821` → `746-752`）。
3. 客户端 `handleReqWorkConn`（`client/control.go:140-182`）：`Connector.Connect()` 建新连接 → 写 `NewWorkConn` → 读 `StartWorkConn`（带 `ProxyName`）→ 交给对应 proxy 的 `InWorkConn` → 拨本地目标（`client/proxy/proxy.go:264`）。
4. 服务端把新 work 连接塞进 control 的 `workConnCh`；**满了直接丢，不阻塞**（`server/control.go:309-338`）。
5. 使用时 `GetWorkConn`（`server/control.go:641-694`）：有货直接取，取走后池子低于 `poolCount` 立刻补发一个 `ReqWorkConn`（`666-670`）；没货就发 `ReqWorkConn` 并等 `UserConnTimeout`（默认 10s，`pkg/config/v1/server.go:127`）。

### 1.2 为什么用池，而不是单连接

- frp 的 work 连接是**一次性消耗品**：一条 work 连接默认只承载一个用户连接（未开 TCPMux 时），所以"并发度 ≈ 预建连接数"。池的作用是把建连成本提前付掉。
- 一次冷建连要付三段：control 往返 `ReqWorkConn` → 客户端 TCP/TLS 建连到服务端 → `NewWorkConn` / `StartWorkConn` 两条消息（`client/control.go:148-181`）。首个请求命中这条慢路径，就是"网页打开慢"的典型来源。
- 池很小：客户端 `poolCount` 默认 1（`pkg/config/v1/client.go:155`），服务端 `MaxPoolCount` 默认 5（`pkg/config/v1/server.go:191`）。并发突增时每次取不到都要重走上面三段；`GetWorkConnFromPool` 还会循环 `poolCount+1` 次重试（`server/proxy/proxy.go:151-201`）。
- 语义对照：frp 的池是「取走即消耗、靠补货维持」，Pierce 的 **pool 模式同样是「用了就补」**（契约 §1.2），区别在规模与预热：`pool_target` 32 / `pool_low` 8 / `pool_max` 128，且低水位由 `NEED_WORK` **主动**补（不等请求）；HTTP 侧另有一层「已附着、内网 keep-alive 有效」的复用池（`http_idle_per_tunnel` 32）。Pierce v1.1 起**不做多路复用**（mux 已删除），并发靠多条连接 + 预热池。

### 1.3 心跳

- 开了 TCPMux 后应用层心跳默认关闭（`pkg/config/v1/client.go:159-161`），靠 yamux keepalive（`TCPMuxKeepaliveInterval` 默认 30s，`client.go:157`）和 TCP keepalive（7200s，`pkg/config/v1/server.go:190`）。
- 不开 TCPMux 时 Ping/Pong 30s 发、90s 判死（`client.go:163-164`）；客户端每秒检查 `lastPong`（`client/control.go:318-326`）；服务端 `handlePing` 校验后回 `Pong`（`server/control.go:905-934`）。

### 1.4 frp 的 poolCount 与 tcpMux 的真实关系

- `Connector.Connect()`（`client/connector.go:141-152`）：`muxSession != nil` 时**直接 `muxSession.OpenStream()`** 返回一条 yamux 流；只有 `tcpMux=false` 才走 `realConnect()` 新拨 TCP（+TLS）。`muxSession` 在启动时建一次（`client/connector.go:122-139`）。
- 所以 `tcpMux=true`（默认，`pkg/config/v1/client.go:155`）时：服务端照样按 `poolCount` 发 `ReqWorkConn`（`server/control.go:821`），客户端也照样逐条处理（`client/control.go:140-182`），但**每条 work 连接不再是 TCP 连接，而是同一条 TCP 上的一条流**。`poolCount` 的「预建 N 条 TCP 连接」语义消失——这就是「`tcpMux` 开着时 `poolCount` 不生效」的准确含义。收益：补一条 work 连接从 1–2 RTT 握手变成 0 RTT 的 `OpenStream`；代价：全部流共享一条 TCP（§2.1）。
- 服务端按连接首条消息分流：`Login` 或 `NewWorkConn`（`server/service.go:665-681`），`NewWorkConn` 走 `RegisterWorkConn`（`server/service.go:1117`）进 `workConnCh`。
- `GetWorkConnFromPool`（`server/proxy/proxy.go:151-201`）：**取用即消耗**（`getWorkConnFn` = `control.GetWorkConn`），取到后立刻写 `StartWorkConn{ProxyName, SrcAddr, DstAddr}`；`poolCount+1` 次重试是给「取到一条已死连接」留的余量。
- `GetRealConn`（`server/proxy/http.go:109-132`）由 `http.Transport.DialContext` 调用（`pkg/util/vhost/http.go:63-69`）→ **每次需要新建后端连接就取一条 work 连接**，即「一个 HTTP 请求」与「一条 work 连接」在**冷路径**上是 1:1。
- 客户端侧：收到 `StartWorkConn` 才 `libnet.Dial(local)`（`client/proxy/proxy.go:264`，超时 10s），再 `libio.Join(localConn, workConn)`（:280）。**内网 TCP 是在服务端已经决定要用这条连接之后才建立的**，这段拨号 RTT 落在响应关键路径上。

**更准确的一句（避免误读）**：顺序请求且间隔 < 60s 时，frp 的 `http.Transport` 会复用空闲连接（`IdleConnTimeout 60s`、`MaxIdleConnsPerHost 64`，`vhost/http.go:58-84`），复用同一条 work 连接 ⇒ 同一条内网 TCP，所以**内网 keep-alive 实际被保留**；「每请求取一条 work 连接」只在「空闲池空 / 空闲超 60s / 并发 > 64」的冷路径上成立。frp 的真问题不是「完全不复用」，而是：① 没有预热池（`poolCount` 在 mux 下退化成流、非 mux 下默认 1），冷路径必然发生；② 复用完全依赖 transport 空闲池，没有按隧道的显式记账与低水位补池；③ 池键是 route+endpoint 拼的 `req.URL.Host`（`http.go:88-128`），换域名/换 path 段就换池。

### 1.5 frp 网页转发「每条请求」的额外开销（冷路径）

| # | 步骤 | 位置 | 代价 |
|---|---|---|---|
| 1 | 路由查找 + 往 ctx 注入 RouteInfo/RouteConfig | `vhost/http.go:297-315` | 每请求：map + 有序切片扫描 + 2 个 context 值 |
| 2 | transport 无空闲连接 → `DialContext` | `vhost/http.go:63-69` | 进入冷路径 |
| 3 | `GetRealConn` → `GetWorkConnFromPool` → `control.GetWorkConn` | `server/proxy/http.go:109-132`、`server/proxy/proxy.go:151-201`、`server/control.go:641-694` | 池空则等 `ReqWorkConn`（上限 `UserConnTimeout` 10s） |
| 4 | control 往返 `ReqWorkConn` → 客户端 `handleReqWorkConn` | `client/control.go:140-182` | **1 RTT** |
| 5 | `Connector.Connect()`：mux 开流 0 RTT / 非 mux 新 TCP+TLS | `client/connector.go:141-152` | **0–2 RTT** |
| 6 | 客户端写 `NewWorkConn` → 服务端校验 → `RegisterWorkConn` | `client/control.go:148-181`、`server/service.go:665-681,1117` | 1 次消息往返 |
| 7 | 服务端写 `StartWorkConn` → 客户端读 → `libnet.Dial(local)` | `server/proxy/proxy.go:172-186`、`client/proxy/proxy.go:264` | **内网拨号 1 RTT 落在响应关键路径** |
| 8 | `wrapWorkConn`：limit.Conn → 加密 → 压缩 | `client/proxy/proxy.go:165-179`、`server/proxy/http.go:123` | 每 Read/Write 一层包装 |
| 9 | 请求头 Rewrite / 头复制 / `X-Forwarded-*` | `vhost/http.go:88-128` | 每请求 |
| 10 | 空闲 60s 或超过 64 条 → 下一个请求重走 2–8 | `vhost/http.go:60-62` | 周期性重复冷路径 |

结论：一条**已复用**的 frp 请求额外开销只有 1、8、9；一旦落到冷路径就是 3–7 的 **2–4 个串行往返**。Pierce 把这两段都压掉：work 连接预建 32 条（`pool_target`）+ `NEED_WORK` 主动补池，HTTP 侧再用「附着 + 内网 keep-alive」复用池（`http_idle_per_tunnel` 32）跳过 `ATTACH` 与内网拨号，命中时**零额外 RTT**。

---

## 2. 多路复用

### 2.1 yamux

- 一条 work 连接一个 yamux session；客户端侧是**共享 session**（`client/connector.go:122-139`），`Connect()` 就是 `muxSession.OpenStream()`（`142-152`）；服务端每个 stream 起一个 goroutine（`server/service.go:901-922`）。
- 参数（`pkg/util/net/stream.go:30-41`）：
  - `InitialStreamWindowSize = 512 KiB`（:32），`MaxStreamWindowSize = 6 MiB`（:33）——默认 yamux 初始窗口是 256 KiB（yamux `const.go:129`），frp 抬了一倍；
  - `KeepAliveInterval = TCPMuxKeepaliveInterval`，`KeepAliveTimeout` 压到 interval（:36-38）；
  - `ConnectionWriteTimeout` 默认 10s（yamux `mux.go:70`）。
- 开销：帧头 12 字节（version1 + type1 + flags2 + stream4 + length4，yamux `const.go:145-150`）；所有流的 DATA 与 WINDOW_UPDATE 共用同一个 session 写锁；**只有每流窗口，没有 session 级窗口**——慢流不会饿死别的流，但共享 TCP 的队头阻塞与拥塞丢包是全流共担的。
- 关键结论：`TCPMux` 默认 true（`pkg/config/v1/client.go:155`），所以一个客户端所有并发流共用**一条 TCP 连接**，这是 frp 延迟抖动最大的来源。Pierce 只有 pool（一条 work 连接只跑一条请求连接、不分帧、无跨连接队头阻塞）；v1.1 删除了 mux，理由见 docs/archive/design.md §7。

### 2.2 传输差异

| 传输 | 实现 | 引用 |
|---|---|---|
| `tcp`（默认） | 裸 TCP；可选 TLS，自定义首字节 `0x17` 用来穿过只认 `0x16` 的中间设备 | `client/connector.go:204-208`、`pkg/util/net/tls.go:24` |
| `tls` | 服务端首字节判定与握手共用同一 deadline | `pkg/util/net/tls.go:29-70`；默认 `InsecureSkipVerify=true`（`pkg/transport/tls.go:201`）；无证书时自签 P256（`tls.go:79-115`）；客户端 session cache 64 条（`client/connector.go:174`） |
| `websocket` / `wss` | HTTP 升级后走 **binary frame**（否则中间设备会按 UTF-8 校验掐断）；wss 先 TLS 再 WS | `pkg/util/net/websocket.go:60-76`、`client/connector.go:191-203` |
| `kcp` | UDP 上的 ARQ：`ListenWithOptions(addr, nil, 10, 3)`（10 数据分片 / 3 校验分片 FEC），4 MiB socket buffer，`SetNoDelay(1,20,2,1)`、MTU 1350、窗口 1024/1024 | `pkg/util/net/kcp.go:35-38,62-64` |
| `quic` | quic-go，`NextProtos=["frp"]`，每个流一个 QUIC stream（不走 yamux），`MaxIdleTimeout`/`MaxIncomingStreams`/`KeepalivePeriod` 可配 | `client/connector.go:335,345-349,398-418` |

---

## 3. 单端口多域名

### 3.1 端口复用

- 服务端在 bind port 上放一个 golib `mux`（`server/service.go:259-264`），按首字节/前缀分发：websocket 前缀（:320）、HTTP vhost `ListenHTTP(1)`（:346）、HTTPS vhost `ListenHTTPS(1)`（:365）、frp TLS 首字节 `0x16`/`0x17`（:386）。http/https vhost 也可各占独立端口（:325-383）。
- 注意：这层只做「同端口多协议」，**不做按域名路由**；域名路由在 vhost 层。

### 3.2 HTTP vhost

- `http.Server{Handler: HTTPReverseProxy}`，**h1 + h2c**（`server/service.go:332-336`），`ReadHeaderTimeout 60s`、`IdleTimeout 120s`。
- 路由：`ServeHTTP` → `injectRequestInfoToCtx` 把 Host/Path/HTTPUser 塞进 ctx（`pkg/util/vhost/http.go:297-315,322-346`）；`Routers` 按 domain 归一化 + 同域按 location 降序排序，实现**最长 path 前缀优先**（`pkg/util/vhost/router.go:47-84`）。
- 转发：`httputil.ReverseProxy`；`Rewrite` 补 `X-Forwarded-*`，并把 route 生成的 `poolKey` 写进 `req.URL.Host` 作为连接池键（`http.go:88-128`）；`ModifyResponse` 加响应头（:129-137）；`BufferPool` 32 KiB（:138）。
- 后端连接：`DialContext` → `RouteConfig.createConnection` → `HTTPProxy.GetRealConn` → `GetWorkConnFromPool`（`http.go:63-69,199-210`；`server/proxy/http.go:109-132`）。
- 另外支持 HTTP CONNECT 隧道（`http.go:233-278`）、Basic 认证（:330-339）、自定义 404 页（:317-320）。

### 3.3 HTTPS / SNI

- **只做 SNI 分流，从不终止 TLS**：`GetHTTPSHostname` 用 `tls.Server(readOnlyConn{...}).Handshake()` 诱捕 ClientHello（`pkg/util/vhost/https.go:52-70`），取 `ServerName` 当 Host（:47-49）；命中后把原始字节流交给 listener，直通内网服务。
- 未命中 SNI：`vhostFailed` 发 `alertUnrecognizedName` 再关闭（:72-76）。
- 首包超时 30s：`Muxer.handle` 一进来就 `SetDeadline(now+timeout)`（`pkg/util/vhost/vhost.go:193`，值见 `server/service.go:67`），拿到 vhost 信息后清掉（`vhost.go:239`）。
- 后果：网关不持证书、不做 ALPN、看不到明文 → ①不能按 path 路由 HTTPS；②不能注入 `X-Forwarded-*`；③不能在网关侧做 TLS 会话复用与证书热更新；④统计只能到连接级（请求数要反代层才有）。

### 3.4 tcpmux

HTTP CONNECT 复用：`TCPMuxHTTPConnectMuxer.Listen`（`server/proxy/tcpmux.go:55-62`），复用同一套 Muxer/vhost 路由，按 CONNECT 里的 host 匹配。

### 3.5 TCP 端口映射（`type=tcp`）——Pierce `mode=port` 的原型

- frp 的 `type=tcp` 是**独占端口**模型：`TCPProxy.Run` 先 `TCPPortManager.Acquire(name, RemotePort)` 申请端口（`server/proxy/tcp.go:67`，实现见 `server/ports/ports.go:120-158`：进程内端口表 + `probeAndAcquireLocked` 实听探测，`isPortAvailable` 在 `:217`），再 `net.Listen(ProxyBindAddr:realBindPort)`（`tcp.go:76`），最后 `startCommonTCPListenersHandler()`（`tcp.go:87`）起 accept 循环。
- accept 到用户连接后 `handleUserTCPConnection`（`server/proxy/proxy.go:307-340`）→ `GetWorkConnFromPool(userConn.RemoteAddr(), userConn.LocalAddr())`（`:327`，见 §1.4 的消耗式池）→ `wrapWorkConn` → 双向 `libio.Join`。**没有嗅探、没有 HTTP 解析、没有分帧**——这是 frp 最快的一条路径。
- 端口冲突只让**该 proxy** 启动失败（`Acquire` 返回错误 → `Run` 返回 err → 上层记该 proxy 失败），不影响其它 proxy；这与 Pierce `mode=port` 的 `port_errors` 语义一致。
- 差别：frp 每条用户连接都要走一次 §1.5 的冷路径（`ReqWorkConn` → 客户端建连 → `NewWorkConn`/`StartWorkConn` → 客户端现拨内网）；Pierce 的 `mode=port` 直接从**预热池**（就绪池零帧 / 空闲池单向 `ATTACH`）取连接，accept 即可 splice。

---

## 4. 认证与加密

- **token**：`Login.PrivilegeKey = md5(token + timestamp)`（`pkg/util/util/util.go:50-56`，`pkg/auth/token.go:49`），服务端常量时间比较（`token.go:62-66`）；Ping / NewWorkConn 可选加签（`AuthScopeHeartBeats` / `AuthScopeNewWorkConns`，`token.go:56-66,69-77`）。**未见时间戳新鲜度校验**，重放防护实际靠传输层 TLS。OIDC 见 `pkg/auth/oidc.go`。
- **加密**：密钥就是 token 原文字节（`pkg/auth/auth.go:74`）；work 连接上叠 golib 的 AEAD 流（`pkg/util/net/stream.go:44-59` → golib `crypto/aead_stream.go`：aes-256-gcm 或 xchacha20-poly1305，帧 = 4B 长度 + 密文，默认 64 KiB 帧）；可选 snappy 压缩且池化复用（`stream.go:86-89`）。
- 每 work 连接包装顺序：`limit.Conn`（限速）→ 加密 → 压缩（`client/proxy/proxy.go:165-179`），**即使不限速也恒定走一层 limit.Conn**。
- 传输层 TLS 可选且默认 `InsecureSkipVerify=true`（`pkg/transport/tls.go:201`）。默认部署（token + 无 TLS + 无 useEncryption）隧道是**明文**的。

---

## 5. 性能要点与短板（对照「网页打开快」）

1. **HTTP 转发是否复用后端连接：是**。全局单个 `http.Transport`（`pkg/util/vhost/http.go:58-84`），池键 = route 前缀 + endpoint（:88-128），`IdleConnTimeout 60s`（:60）、`MaxIdleConnsPerHost 64`（:62）、`MaxIdleConns 512`（:61）。同一条流会继续发下一个请求，local 侧 keep-alive 被保留。→ Pierce 保留复用，但做成**显式的按隧道附着复用池**（`http_idle_per_tunnel` 32、空闲 60s 回收，契约 §1.2.C），而不是只靠 transport 的空闲池。
2. **新建一条后端连接的代价高**：control 往返 + 客户端建连 + 两条消息 + 客户端现拨内网；默认 `poolCount=1`，高并发下频繁走这条慢路径。→ Pierce：pool 模式预建 `pool_target` 32 条空闲 work 连接，低水位 8 触发 `NEED_WORK` **主动**补池；附着过的连接回池后下一个请求连 `ATTACH` 都不用。
3. **yamux 初始窗口 512 KiB / 最大 6 MiB**（`stream.go:32-33`）：窗口涨起来之前吞吐被 BDP 卡住（50 ms RTT 下 512 KiB ≈ 10 MB/s）。→ Pierce 不做 mux（v1.1 删除），没有应用层窗口；大响应靠多条 TCP + 内核流控。
4. **队头阻塞**：TCPMux 默认开 → 所有流共用一条 TCP + 一个 session 写锁，大响应抬高高优先级小请求的延迟。→ Pierce 一条 work 连接只跑一条请求连接，无跨连接队头阻塞；v1.1 直接把 mux 删掉（docs/archive/design.md §7），要多流就换 QUIC。
5. **h2 支持**：明文 vhost 开了 h2c（`server/service.go:336`），但浏览器不对明文用 h2c；HTTPS 是透传，h2 端到端，网关看不到请求边界 → **无法把一条 h2 连接里的并发请求拆开**。→ Pierce 四档：`port` 独占端口（不嗅探）/ `tcp` 透传 / `https`（默认）终止后字节直通（同样不解析，但 h2 也就用不上）/ `http` 才终止 h2 并按请求借 work 连接。默认不解析 HTTP，解析是按需升档。
6. **每请求额外开销**：路由查找（每次 map + 有序切片扫描，`router.go:117-160`）、往 ctx 塞 RouteInfo/RouteConfig（`http.go:311-314`）、`X-Forwarded-*` 生成、ReverseProxy 头复制。小请求（HTML/API）时这些就是主要成本。
7. **缓冲偏小**：golib `io.Join` 用 16 KiB 缓冲（golib `io/io.go:34`），ReverseProxy 32 KiB（`http.go:138`）。→ Pierce 64 KiB 复用。
8. **TCP_NODELAY**：frp 未显式设置（Go 的 `net` 对 TCPConn 默认开）；KCP 自己设（`kcp.go:62`）。→ Pierce 显式全开。
9. **无预热**：池是「补货」语义、取走即无，且默认只有 1 条；冷启动第一个请求常要等 `ReqWorkConn` 往返。→ Pierce 客户端启动即建满 `pool_target`（契约 §1.2.A/§1.2.B）。
10. **响应流式**：ReverseProxy 不整包缓冲（chunked 时逐块 flush），这点 frp 是对的，Pierce 照抄。

---

## 6. frp 机制 → Pierce 的取舍

| 维度 | frp 现状（引用） | Pierce 取舍 |
|---|---|---|
| 连接角色 | control + work，靠 `Login`/`ReqWorkConn`/`NewWorkConn`/`StartWorkConn` 四种消息 | control + work，合并为 `HELLO`/`HELLO_OK` + 单向 `ATTACH` + `NEED_WORK`；单隧道时 HELLO 带 `tunnel` 走绑定直连（连 `ATTACH` 都不要） |
| 传输模式 | 只有 `tcpMux` 一个开关，默认开即全部多路复用（`client.go:155`） | **只有 pool**（1:1 裸转发）；v1.1 删除 mux，`transport`/`stream_window` 字段删除，帧 0x10–0x13 保留不用 |
| work 连接池 | 消耗式池，默认 1、最大 5，用完补货（`server/control.go:451-473,641-694`） | pool 模式同样用了就补，但规模 32 / 低水位 8 / 上限 128，`NEED_WORK` 主动补（契约 §1.2.B） |
| 建立一条转发连接 | 池空 → 控制面往返 + 新建 TCP/TLS（或开流）+ 2 条消息 + 客户端拨内网 | 绑定直连：就绪池取一条**零帧直通**（内网连接已预拨）；多隧道：单向 `ATTACH` 后**不等确认**立即转发；复用池命中 0 RTT |
| 多路复用 | yamux over 单条 TCP（`client/connector.go:122-152`），默认开 → 队头阻塞 | 不做多路复用（v1.1 删除 mux）；并发靠多条连接，要多流用 QUIC |
| 流控 | yamux 每流窗口，初始 512 KiB / 上限 6 MiB | 内核 TCP 流控，无应用层窗口、无 `WINDOW` 帧 |
| 单端口分流 | golib mux 按首字节/前缀（`server/service.go:259-386`）+ 独立 vhost 端口 | 单端口首字节分类：`0x16` → TLS（SNI/ALPN），否则明文 HTTP（契约 §2） |
| 端口映射（frp `type=tcp`） | `TCPProxy.Run` 用 `TCPPortManager.Acquire` 独占端口 + `net.Listen`（`server/proxy/tcp.go:49-88`），accept 后每次 `GetWorkConnFromPool`（`server/proxy/proxy.go:307-340`） | `mode=port`：同样独占 `bind_port`（`bind_addr` 可指定地址、`port_range` 可限制），accept 即从预热池取连接 splice；绑定失败进 `port_errors`，只影响本隧道 |
| HTTPS 处理 | 只做 SNI 透传，不终止 TLS（`pkg/util/vhost/https.go:38-50`） | 四档：`port` 独占端口 / `tcp` 透传 / `https`（默认）终止后字节直通 / `http` L7 转发；证书可托管（`certs[]`）也可留在内网（`tcp`） |
| 证书 | 网关不持证书，全靠内网服务 | `certs[]` + `default_cert`，`apply` 热生效（契约 §3）；`mode=tcp` 时仍不持证书 |
| HTTP 转发池 | 全局 `http.Transport`，键 = route+endpoint，64/host，60s 空闲 | 按隧道附着复用池：`http_idle_per_tunnel` 32、空闲 60s 回收，借/还显式记账（契约 §1.2.C） |
| h2 到浏览器 | 明文 h2c 开了但无用；HTTPS 透传看不到请求 | 仅 `mode=http` 在Server 端终止 h2，逐请求借 work 连接；默认 `https` 不解析（浏览器 6 条并行 h1） |
| 加密 | 可选 AEAD + 可选 TLS，默认全关；密钥 = token | 隧道侧不强制 TLS（契约 §1）；要机密性用 `pierce/1` 入口或 `mode=tcp`；网关侧强制 HTTPS + rustls 会话复用 |
| 认证 | `md5(token+ts)` 常量时间比较，无新鲜度校验 | `HELLO.token` 比对（契约 §1.1），常量时间比较 |
| 心跳 | 开 TCPMux 后靠 yamux keepalive 30s | control `PING` 15s、45s（3×）判死；未附着 work 连接 55s PING、90s 关闭（契约 §1.2.A/§1.2.B） |
| 重连 | 控制会话重试 + 会话代次（runID）防串话 | 指数退避 1s→30s（契约 §1.2.B）；control 断即摘除全部 work 连接与路由，重连后重建池（契约 §1.2.B） |
| 统计 | metrics 插件 + 控制台 | `STATS` 帧 + 控制口 `stats` 事件，2s 一次，按隧道粒度 |
| 实现语言 | Go 单二进制（frpc/frps 各一） | Rust 数据面（server+client 同二进制）+ Go 控制面 + React 控制台 |

---

## 7. 抄袭审计：哪些抄、哪些不抄

> 原 frp-copy-review（已并入本节，独立文件已删除）；本文是 frp 机制与取舍的唯一文档（`docs/archive/design.md` §10 只链接到这里）。
> 范围：`reference/frp`（只读）对照当前 `/workspace/pierce`（含 §12 已落地的 C5/C6/C7：`relay.rs:54` `probe_now`、`server/mod.rs:642/706/739` `acquire`/`acquire_live`/`maybe_replenish`、`pool.rs:520` `reconcile_refill`、`stats.rs:23-28` 的 reuse/splice 计数）。
> 判定三选一：**抄**（值得直接做）/ **值得但不必须** / **不抄**。四条原则：① Server 端只做嗅探-路由-搬字节，默认不解析 HTTP；② 只有 pool（1:1 裸转发），不做 mux；③ 单端口 + 四档 `port/tcp/https/http`；④ 配置只从控制面 `apply` 下发。

### 7.1 主表

| 候选设计 | frp 实现位置（文件:行） | Pierce 现状（代码位置/有无） | 可验证收益 | 与四条原则是否冲突 | 结论 |
|---|---|---|---|---|---|
| 1. 健康检查（tcp/http 探活，失败摘除/重启） | `client/health/health.go:70-110`（默认 interval 10s / timeout 3s / maxFailed 1）、`:131-186`（失败计数+阈值回调）、`:190-235`（tcp dial / http GET，`Proxy=nil` `:35-39`）；配置 `pkg/config/v1/proxy.go:72-100`；接线 `client/proxy/proxy_wrapper.go:123-129`、`:194-239`（Phase 状态机 + `CloseProxy`/`StartProxy` 重注册） | **无**。只有借出时对单条 work 连接做存活探测：`rust/src/relay.rs:54-96` `probe_now`、`rust/src/server/mod.rs:706-737` `acquire_live`（§12 C7）；隧道 online 仅等于客户端在线：`rust/src/server/mod.rs:124-128` `tunnel_online`；客户端上报只有 rx/tx/dial_errors：`rust/src/client.rs:481-495` | 服务宕机后 ≤ `interval×max_failed`（默认 10s）路由摘除，不再把请求送进死隧道（当前要等每请求失败/502 或客户端离线）；探活成本 = 每隧道每 interval 1 条 TCP/HTTP（<0.1 连接/s）；`mode=http` 可在 `StatsSnapshot.tunnels[].healthy/health_error` 直接验证 | 无（参数从 `apply` 下发、探活在客户端、不解析Server 端字节） | **抄**（只抄「客户端探活 + 经现有 `STATS` 上报 + 服务端路由摘除」；不抄 frp 的 proxy 生命周期状态机与 `CloseProxy/StartProxy` 往返） |
| 2. PROXY protocol（v1/v2 发给内网） | `pkg/util/net/proxyprotocol.go:25-44`（`pires/go-proxyproto` 生成头）；服务端把 `userConn` 源/目的塞进 `StartWorkConn`：`server/proxy/proxy.go:184`；客户端在拨通本地后、转发前写头：`client/proxy/proxy.go:248-250,278-283`；配置 `pkg/config/v1/proxy.go:43-46` | **无**。`mode=http` 用 `X-Forwarded-For/Proto/Host/Via`：`rust/src/server/gateway/forward.rs:242-255`；`mode=https/tcp/port` 裸转发，内网只看到 client 的本地地址：`gateway/mod.rs:202-234`、`ports.rs:92-117`；服务端已拿到的对端地址在 `gateway/mod.rs:52/67/146`，`ports.rs:74` 的 `_peer` 被丢弃 | 每连接 1 次 `write`（v1 约 28–100 B）即可让 `port/tcp/https` 内网看到真实源 IP（审计/ACL/日志）；不配置时 0 字节、0 系统调用 | 无（只写前缀字节，不解析；opt-in 配置来自 `apply`） | **值得但不必须**（只在 `port/tcp/https` 且内网服务明确支持 PROXY protocol 时启用；`http` 已有 XFF；可服务端直接写 work 连接前缀，不动帧协议/客户端，零帧直连不受影响） |
| 3a. 自动子域名（subdomain） | `pkg/config/v1/proxy.go:110` `SubDomain`；`server/proxy/proxy.go:226-239` `buildDomains` 拼 `sub.<SubDomainHost>`；`pkg/config/v1/server.go:61-65` `SubDomainHost` | 显式 `domains: Vec<String>`：`rust/src/config.rs:73-74`；通配 `*.example.com` 匹配与证书：`routing.rs:49-58`、`tls.rs:163-193`；控制台可提示生成域名 | 只省一次域名手填（控制台可代劳） | 无 | **不抄**：隐式全局 `SubDomainHost` 命名约定（服务端全局配置 × 客户端本地字段拼域名）带来隐式耦合，且与证书/所有权不绑定；显式 `domains` 更可审计 |
| 3b. 分组负载均衡（group / group_key） | 注册与错误：`server/group/group.go:22-30`；listener 类共享 `acceptCh` 扇出：`server/group/base.go:22-71`；HTTP 类原子游标轮询：`server/group/http.go:73-116,137-158,160-179`；配置 `pkg/config/v1/proxy.go:50-56` | **无**。同域名多条隧道只按 `path_prefix` 长度排序后取第一条匹配（`routing.rs:83-137`，同前缀按配置顺序，第二条被静默遮蔽）；无轮询、无健康回退 | 同域多客户端从「第二条不可用」变成可用；轮询为每请求 1 次原子自增（≈几 ns），不新增连接/系统调用 | 无 | **值得但不必须**（仅当要多客户端同域名 HA/扩容；实现不要抄 frp：group registry + 4 套 controller + `group_key` 鉴权 + stale-ref 重试 + listener 扇出是约千行状态；我们只需 `RouteTable` 对同 `(host,prefix)` 候选加 `AtomicUsize` 轮询 + 跳过 unhealthy（依赖第 1 项），不加 `group/group_key` 字段） |
| 4a. 路径最长前缀 + router 数据结构 | `pkg/util/vhost/router.go:47-84`（同域按 location 降序排序）、`:117-133`（线性扫描 + `strings.HasPrefix`）、`:136-165`（逐级通配 + `"*"` 兜底）、`:167-179`（按 HTTPUser 回退） | **已有等价且更严**：`rust/src/server/routing.rs:62-75` 按路径段边界匹配（`/api` 不匹配 `/apix`）、`:108-114` 按长度降序、`:120-137` 线性 `best()`；通配仅单标签（`routing.rs:49-58`） | 已有；trie 在 <100 条路由时无收益（O(k) 线性扫描 + 无额外分配） | 无 | **不抄**：frp 的 `HasPrefix` 按字符串而非路径段匹配（历史行为），并把通配/`"*"` 兜底/按用户路由叠在同一张表里靠顺序隐式回退；我们已有更严语义，且 trie 是不必要的状态与分配 |
| 4b. `host_header_rewrite`（改写发往内网的 Host） | `pkg/util/vhost/http.go:96-98`（`req.Host = rc.RewriteHost`）、`pkg/util/vhost/vhost.go:281-289`（非 http 路径用 conn 包装重写）；配置 `pkg/config/v1/proxy.go:323` | **无**：`rust/src/server/gateway/forward.rs:211-263` 固定保留原始 Host（`if !headers.contains_key(HOST)` 才补），只加 `X-Forwarded-*` | 后端按 Host 做 vhost 校验时无需改后端；每请求 1 次 `HeaderValue` 写入（O(1)）；未配置时零变化 | 无（仅 `mode=http`） | **抄**（只抄单个 `upstream_host` 字段；见 §2.2） |
| 4c. 自定义请求/响应头改写 | `pkg/util/vhost/http.go:122-124`（请求头 set）、`:129-136`（响应头 set）；配置 `RouteConfig.Headers/ResponseHeaders` | **无**（只有固定转发头，`forward.rs:242-255`；响应侧只删 hop-by-hop `forward.rs:195-210`） | 省去为静态头改后端；每请求 O(配置头数) 次 HeaderMap 操作 | 无（仅 `mode=http`） | **值得但不必须**（加 `request_headers`/`response_headers` map 即可；必须放在 hop-by-hop 过滤之后并校验头名/值，避免注入 `Connection`/`Host`） |
| 4d. `locations` 列表（一个代理多条路径） | `pkg/config/v1/proxy.go:320`；`server/proxy/http.go:62-65,76-103` 按 `locations` 注册多条路由 | 每条隧道单个 `path_prefix`（`config.rs:76`）；多路径 = 多条隧道（显式） | 只省重复写隧道；对路由/性能无影响 | 无 | **不抄**：配置糖——同一 local 多前缀写成多条隧道更显式，`locations []string` 是 frp「一个 proxy 只能一个 local」模型下的补丁，增加一维路由键与校验分支 |
| 5a. HTTP Basic 认证（Server 端） | `pkg/util/vhost/http.go:212-231`（校验 `Authorization`/`Proxy-Authorization`）、`:330-339`（401/407）；配置 `pkg/config/v1/proxy.go:321-322` | **无** | 只对 `mode=http` 生效 | **冲突①**（Server 端多一层解析/鉴权；认证边界分裂：同域名 `https/tcp` 无法用） | **不抄**：在Server 端复制一套明文账号密码 + 401/407 分支，只覆盖 L7 一档；鉴权应留给内网服务或前置网关，Server 端保持只搬字节 |
| 5b. 自定义 404 页 | `pkg/util/vhost/resource.go:86-144`（`NotFoundPage` 加载文件/内嵌资源）、`pkg/util/vhost/http.go:317-320` | 固定纯文本 404：`rust/src/server/gateway/sniff.rs:246-259` | 只改 404 文案 | 无硬冲突，但与「Server 端只搬字节」的极简目标相悖 | **不抄**：把静态资源文件生命周期塞进数据面（读文件/校验/热更新），收益只是换一段文案；不优雅 |
| 5c. HTTP CONNECT 隧道 | `pkg/util/vhost/http.go:233-278`（hijack 后把 CONNECT 转发给后端并 join） | **无**（`gateway/mod.rs:146-167` 明文只按 Host 路由，`forward.rs:403-460` 仅转发普通请求） | 可让浏览器把网关当 HTTP 代理用 | **冲突①③**（引入代理语义/第三套转发形态，与域名 vhost 模型冲突） | **不抄**：`CONNECT` 需要 hijack + 任意目标代理 + 另一套鉴权分支，而裸 TCP 已有 `mode=port/tcp`；Server 端不该变成通用 HTTP 代理 |
| 6. 客户端插件体系（10 个 plugin） | 接口/注册表 `pkg/plugin/client/plugin.go:39-75`；10 个实现：`http2http.go:26`、`http2https.go:26`、`https2http.go:26`、`https2https.go:26`、`http_proxy.go:38`、`socks5.go:30`、`static_file.go:31`、`tls2raw.go:33`、`unix_domain_socket.go:30`、`virtual_net.go:28`；热重载插件接口 `client/proxy/proxy_wrapper.go:273-320`；另有服务端 plugin 体系 | 客户端只有「TCP 拨 local」一种：`rust/src/client.rs:993-1003` `dial_local`；`local: String`（`config.rs:77`） | 不抄：省掉 10 套配置/校验/生命周期 | 无硬冲突，但典型过度设计 | **不抄**：插件注册表 + 每插件配置/校验/生命周期 + `reloadablePlugin` 状态，是为「客户端也要当小服务器」堆出来的框架；我们只需要「本地目标」一种职责。若需 unix socket，直接让 `local` 支持 `unix:/path`（`dial_local` 一处分支），不引入插件接口 |
| 7a. Dashboard/Admin API 的批量操作 | `server/api_router.go:49`（`DELETE /api/proxies`）；`server/http/controller.go:224` `DeleteProxies` | 单条 CRUD：`go/internal/api/api.go:45-68`（tunnels/clients/certs 各 DELETE `{id}`）；无批量 | 控制台多选删除少 N-1 次请求；后端仍 N 次删除 | 无 | **值得但不必须**（加 `POST /api/tunnels/batch-delete {ids}` 或 `DELETE /api/tunnels?ids=`，10 行 Go；当前隧道量少，非瓶颈） |
| 7b. 客户端 `/api/reload`、`/api/config` PUT、`/api/store/*` 文件配置 CRUD | `client/api_router.go:36-54`；`client/http/controller.go:71-88,114-140`；`client/service.go:627-664`；文件 store | **无**；配置唯一入口是控制台 REST → SQLite → `apply`（契约 §4） | 不抄 | **冲突④**（客户端本地文件/本地 API 成为第二真相源） | **不抄**：两套配置面 + 文件存储 CRUD + reload 语义，正是我们收敛掉的复杂度；我们「控制台保存即 apply」更少状态 |
| 7c. 日志流 / 热重载接口 / v1+v2 双 API | **frp 无日志流 API**（dashboard 只有指标/配置，`server/api_router.go:28-69` 无 logs）；双 API：`server/api_router.go:42-60`（v1 与 v2 并存）；弃用警告：`server/service.go:463-471` | 已有 SSE `event: stats` + `event: version`：`go/internal/api/events.go:14-100`；Rust 已推 `event:log`，Go 收到后只写进程日志：`go/internal/supervisor/supervisor.go:681-683` | 控制台实时看隧道/客户端日志（免登机器） | 无 | **值得但不必须**（frp 无现成设计，未覆盖原因：frp 无日志流 API；我们已有数据源，加 64 行环形缓冲 + SSE `event: log` 即可，不涉及数据面/契约） |
| 8a. 热重载：按 diff 停止并重建变更的代理 | `client/service.go:467` `updateAllConfigurerLocked` → `client/proxy/proxy_manager.go:182-222`（`DeepEqual` 不等则 `pxy.Stop()` 后重建）；`client/proxy/proxy.go:158-163` `Close()`、`server/proxy/proxy.go:141-146` 取消在途连接 | `apply` 校验→构建→原子替换快照（`server/mod.rs:274-380`）；在途 relay 持旧连接继续跑；客户端仅在绑定模式（单/多隧道）变化时重置 generation（`client.rs:327-375`） | 不抄：我们已做到变更不断在途连接 | 无（frp 做法与我们原则不冲突，但更差） | **不抄**：`DeepEqual` 变化即 stop→recreate 会**杀掉在途连接**（`BaseProxy.Close` 调 `cancelUserConns`），且 reload 非事务（配置加载成功但逐代理启动失败只异步上报）；全量原子快照更简单可靠 |
| 8b. 优雅退出 `GracefulClose(d)` | `client/control.go:237-269`（关 pm/vm 后等控制 dispatcher 完成，超时 d）；`client/service.go:531-580`；`server/service.go:521-531`（Close 只取消 listener/资源，不等数据面在途） | `pierce-server` 收到 `shutdown`/Ctrl-C 后取消 token 退出（`server/control.rs:65-75`、`bin/pierce-server.rs:82-92`）；`pierce-client` Ctrl-C 退出（`bin/pierce-client.rs:74-80`）；无在途排空 | 不抄：frp 也没有数据面 drain，无可验证收益 | 无 | **不抄**（未覆盖原因：frp 的 `GracefulClose` 只等控制面消息收尾，数据面 `pxy.Close` 直接取消在途连接；没有可抄的数据面 drain 设计。若要 drain，属自研：停 accept → 等 `active_streams` 归零或超时，值得但不必须） |
| 8c. 监听「先开新后关旧」与失败回滚 | **frp 无对应机制**（未覆盖原因：frp 的 reload 是代理级 stop→recreate，listener 生命周期绑在代理对象上，没有「换端口先绑新再关旧」的事务逻辑） | 网关/隧道/ingress 监听：先绑新 listener 再取消旧（`server/mod.rs:583-632`）✓；**`mode=port` 换 `bind_port`：先停旧 accept 再绑新**（`server/mod.rs:437-480`），新端口绑失败时旧端口已关（只剩 `port_errors`） | 换端口失败时旧端口不丢；在途连接已不受影响（spawn 出的 conn task 独立） | 无 | **不抄**（frp 无此设计可抄；这是我们自己的小修：把 `desired_ports` 的新端口先 `bind_port_listener` 成功后再停旧，失败保留旧并回报 `port_errors`） |
| 9. 端口管理（bitset + 实听探测 + 随机端口 + 预留 + allow_ports） | `server/ports/ports.go:73-115`（allow 位图）、`:120-158` `Acquire`（allowed/free 检查）、`:159-199` 随机端口蓄水池采样、`:201-215` `probeAndAcquireLocked`（解锁做探测）、`:217-239` `isPortAvailable`（listen+close）、`:242-252` `Release`；配置 `server.go:85-97`（`allowPorts`/`maxPortsPerClient`）；`server/control.go:1004-1016` 客户端端口配额 | 直接绑定 + `port_range` + 保留端口：`ports.rs:22-52`；`server/mod.rs:350-490`（`port_range`→`port_not_allowed`、与 gateway/ingress 冲突→`port_reserved`、`bind()` 失败→`bind_failed` 进 `port_errors`，`online:false, error`）；`config.rs:310-325` `reserved_ports` | 不抄：单次 `bind` 即真实占用，无 TOCTOU 窗口 | 无 | **不抄**：frp 的「先 listen 探测并 close、稍后再真正 listen」是两段式（`probeAndAcquireLocked` 解锁探测→`TCPProxy.Run` 再 `net.Listen`），有 TOCTOU 且多一套位图/预留/清理 worker 状态；我们一次 `bind` 原子、冲突即 `port_errors`，状态更少 |
| 10a. 每隧道限速 `bandwidth_limit` | 配置 `pkg/config/v1/proxy.go:36-42`；client/server 两侧可选包装：`client/proxy/proxy.go:81-84,166`、`server/proxy/proxy.go:563-566,279`；`limit.NewConn` 在 limiter 为 nil 时原样返回 `pkg/util/limit/conn.go:26-29`，否则每 Read/Write 走共享 `x/time/rate` 的 `WaitN`（`:39-70`）；`pkg/util/limit/limiter.go:25-32` | **无**（`stats.rs` 只有累计字节） | 配置后把单隧道压在目标速率 ±5%；未配置时 0 成本（不包装） | 无（仅配置时热路径多 1 次令牌扣减；建议无锁原子令牌桶而非 frp 的共享互斥 limiter） | **值得但不必须**（有「限制备份/下载隧道」需求再做；落地：`TunnelCfg.bandwidth_limit`（bytes/s，server 侧在 `relay.rs` 每 64 KiB 块扣减，或客户端 `dial_local` 后包装）；未配置不包装；不要照抄 frp 每 Read/Write 共享锁 `WaitN`——45k rps 小请求下每请求 ~4 次锁竞争） |
| 10b. 日流量 `today_traffic_in/out` | `pkg/util/metric/date_counter.go:25-90`（按日环形桶）、`pkg/metrics/mem/types.go:24`（`ReserveDays=7`）、`pkg/metrics/mem/server.go:61-62,162-163`、`server/proxy/proxy.go:293-296`（每 copy 增量喂 metric）、`server/http/controller.go:206-207` | 累计 `rx_bytes/tx_bytes`（`stats.rs:12-16`）；Go 侧 60 点 2s 序列（`overview_handlers.go:118`）；无按日 | 控制台显示今日/近 7 日流量；实现放 Go：从每 2s 累计值差分 + SQLite 存日基线，**零数据面改动** | 无 | **值得但不必须**（不要抄 frp 在数据面为每 proxy 维护 7 天 DateCounter 的做法——数据面只搬字节；Go 侧差分即可，且顺带得到 7 日历史） |
| 11. Prometheus `/metrics` | `server/api_router.go:36`（`/metrics` → `promhttp.Handler`）；指标名 `pkg/metrics/prometheus/server.go:245-278`（`frp_server_client_counts`、`proxy_counts`、`proxy_counts_detailed`、`connection_counts`、`traffic_in`、`traffic_out`）；离线 30min 清理 `:19,86-95`；抽象层 `pkg/metrics/aggregate/server.go:23-33`；配置 `server.go:73-76`，弃用迁移警告 `server/service.go:463-471` | 只有 `/api/overview` JSON + SSE（`go/internal/api/api.go:51`、`events.go:14`）；无 `/metrics` | 接入 Prometheus 抓取（标准运维接口）；纯 Go 适配层读 `supervisor` 快照（`go/internal/supervisor/types.go:52-62`），数据面零改动、延迟 <1ms | 无 | **值得但不必须**（有 Prometheus 才做；不抄 frp 的 `ServerMetrics` 接口 + aggregate + mem/prometheus 双实现 + 30min 清理——那是为了同时喂 dashboard 内存统计和 Prometheus；我们 Go 侧已有单一快照源，直接导出同名指标即可） |
| 12a. 自签证书兜底 + TLS 会话复用 + ALPN 分流 | 自签 P256 `pkg/transport/tls.go:39-78`（无 SAN/CN）；客户端 session cache 64 `client/connector.go:174`；ALPN 仅 QUIC 用 `"frp"`：`client/connector.go:335`、`server/service.go:291` | **已落地且更好**：`rust/src/server/tls.rs:48-64`（`ServerSessionMemoryCache::new(256)` + TLS1.3 ticketer）、`:81-93`（三套 ALPN：`h2+http/1.1` / `http/1.1` / `pierce/1`）、`:99-134`（自签含 `pierce.local/localhost` SAN + SHA-256 指纹日志）；证书选择 exact→wildcard→default `:163-193` | 二次握手命中 session cache（现有）；单端口靠 ALPN 分流；自签零配置起 `pierce/1` 入口 | 无 | **抄**（保持现状——这是 frp 同思路里我们做得更完整的版本；唯一别抄的是 frp 自签无 SAN、以及默认跳过校验，见 12b） |
| 12b. 客户端默认 `InsecureSkipVerify=true` | `pkg/transport/tls.go:195-203`（无 CA 时默认 `InsecureSkipVerify=true`）；配置 `pkg/config/v1/common.go:95-109` | 同样默认跳过：`rust/src/client.rs:538-560` 无 `ca_file` 时走 `NoVerifier`（`:577-590`）；有 `ca_file` 才校验 | 默认不安全：中间人可冒充服务端拿到 `HELLO.token` 与全部流量；自签场景本可用指纹固定 | 无（不涉及四条原则） | **不抄**（这是坑不是设计：默认跳过校验是为了让自签零配置能跑，代价是 token 明文可被中间人截获；改进见 12d） |
| 12c. 客户端证书 mTLS | `pkg/transport/tls.go:131-135`（配置了 CA 时 `RequireAndVerifyClientCert`）；`pkg/config/v1/common.go:95-109`（`certFile/keyFile/trustedCaFile/useSystemCa/serverName`） | 无；隧道入口 `pierce/1` 认证仅靠 `HELLO.token`（`proto.rs`/`tunnel.rs`） | 可给隧道入口加双向 TLS（比 token 更强的身份）；配置后可验证握手失败 | 无 | **值得但不必须**（可选 `client_ca` + 客户端 `client_cert/key`；当前 token 已够，加 mTLS 多一组证书字段与热更新校验，按需） |
| 12d. 自签场景的证书指纹固定（frp 无，12b 的替代） | **frp 无**（未覆盖原因：frp 只有 `trustedCaFile` 或跳过校验，没有指纹 pinning） | 服务端已打印自签指纹（`server/tls.rs:112-121`），但客户端无处配置固定 | 自签零配置 + 防 MITM（客户端校验 SHA-256 指纹，不依赖 CA） | 无 | **值得但不必须**（`pierce-client` 加 `server_fingerprint`，`NoVerifier` 换成比对 SHA-256；不影响现有默认，给愿意加固的用户一条路） |
| 13a. KCP 传输 | `pkg/util/net/kcp.go:35-38`（`ListenWithOptions(addr,nil,10,3)` FEC 10/3、4 MiB socket buffer）、`:62-64`（`NoDelay(1,20,2,1)`、MTU 1350、窗口 1024/1024）；`pkg/config/v1/client.go:104-108` | 只有 TCP（明文 `:7000` / TLS `pierce/1`）：`client.rs:517-536` `connect_tunnel` | 不抄：无收益场景（丢包环境也需调 10+ 参数且用户态 ARQ 吃 CPU） | **冲突③**（要 UDP 端口/防火墙放行，破坏单端口 TCP 模型）+ 复杂度 | **不抄**：UDP 上用户态 ARQ+FEC 是 20+ 调参状态，对端到端延迟/吞吐无稳定优势；frp 保留它是历史产品选择，不优雅 |
| 13b. QUIC 传输 | `client/connector.go:96-98,238-447`（quic-go，`NextProtos=["frp"]` `:335`，`MaxIdleTimeout/MaxIncomingStreams/KeepalivePeriod` `:345-349`）；服务端 `server/service.go:284-306` | 无 | 若未来需要：0-RTT、连接迁移、原生多流 | **冲突②③（当前）**（UDP 端口 + 原生多流=重新引入多流语义，与「只有 pool 1:1」张力） | **不抄（当前）**：pool 1:1 TCP 已 2.5 GB/s、0.11ms；QUIC 引入 quinn、UDP 可达性/限速风险，且会重新带回多流调度复杂度；保留在路线图（§11），仅在明确需要多流/0-RTT/移动切换时单独立项 |
| 13c. WebSocket / WSS 传输 | `client/connector.go:191-203`；`pkg/util/net/websocket.go:60-76`（HTTP 升级后 binary frame，避免中间盒 UTF-8 校验） | 无；隧道入口是同端口 TLS ALPN `pierce/1`（`gateway/mod.rs:75-87`、`gateway/tls.rs:39-44`） | 仅「只能过 HTTP 代理/CDN」场景有用 | 与③的极简入口相悖（多一套 HTTP Upgrade 封装/帧） | **不抄**：为穿 HTTP 中间盒加的一层升级+帧封装，与 `pierce/1` ALPN 入口目标重叠且多一层状态；真遇到必须过 CDN 的客户再单独评估 |
| 13d. TLS 首字节 `0x17` 伪装 | `pkg/util/net/tls.go:24`（`FRPTLSHeadByte=0x17`）、`:29-70` 首字节分流；客户端开关 `pkg/config/v1/client.go:176-187`（v0.50 起默认关闭 `DisableCustomTLSFirstByte=true`） | 网关按 `0x16` 嗅探并解析 SNI/ALPN（`gateway/mod.rs:52-65`、`gateway/sniff.rs:160-206`） | 不抄：仅绕过只认 `0x16` 的中间盒；frp 自己也默认关了 | **冲突③**（非标准首字节会破坏 `0x16` 嗅探与标准 TLS 中间盒/工具） | **不抄**：非标准 TLS 伪装是历史包袱（frp 默认已关），与单端口按标准 `0x16`+ALPN 分流的模型直接冲突 |
| 14a. mux（一条连接多路复用） | yamux session：`client/connector.go:122-152`；服务端每流起 goroutine：`server/service.go:901-922`；帧/流控见 `pkg/util/net/stream.go:30-41` | **已删除**：帧 `0x10–0x13` 保留不用（`docs/contracts.md §1.3`），`rust/src/proto.rs:19` 注明 codec 仍拒绝；池只有 1:1（`pool.rs`、`relay.rs`） | 不抄：删 mux 后省掉流控/公平调度/分帧拷贝，1:1 可 `splice` | **冲突②**（原则明确不做 mux） | **不抄**（确认结论）。重新考虑条件（三者同时成立才评估）：① 常驻连接数触顶（如每客户端 32 条 × 客户端数 > fd/NAT 预算）；② 已采用 QUIC 或必须 0-RTT 建流；③ 能实现按流公平调度与单流故障隔离——否则只是把队头阻塞和饿死请回来 |
| 14b. tcpmux（HTTP CONNECT 多路复用入口） | `server/proxy/tcpmux.go:55-62`（`TCPMuxHTTPConnectMuxer`）；配置 `pkg/config/v1/proxy.go:403-410` | 无；同端口隧道入口用 ALPN `pierce/1`（`gateway/mod.rs:75-87`） | 不抄：与 ALPN 入口重复，且需上游 HTTP 代理支持 CONNECT | **冲突②③**（第二种多路复用协议/第二入口） | **不抄**：HTTP CONNECT 复用需要中间代理配合，又造一套多路复用入口与鉴权路径；我们的 ALPN `pierce/1` 在标准 TLS 内完成同一件事且更干净 |
| 14c. xtcp（P2P 打洞） | `client/visitor/xtcp.go:292-340`（`nathole.Prepare` + `NatHoleVisitor` 消息）；服务端 handler `server/control.go:861-863,936-950`；`client/proxy/xtcp.go:213` | 无（v1 非目标，见 spec §1） | 直连省中转带宽/延迟（大文件/视频场景） | 无直接冲突，但属Server 端之外的旁路模型 | **不抄（v1）**：STUN/NAT 类型/中继回退/保活状态多、成功率不稳，与「单端口网关」核心无关；spec §11 已列为 v2 选项（`ConnFactory` 抽象可承载） |

**分组统计**：**抄 3 项**（1 健康检查、4b `upstream_host`、12a TLS 正确做法——其中 12a 已落地，实际新增 2 项）；**值得但不必须 10 项**（2、3b、4c、7a、7c、10a、10b、11、12c、12d）；**不抄 20 项**（3a、4a、4d、5a、5b、5c、6、7b、8a、8b、8c、9、12b、13a、13b、13c、13d、14a、14b、14c）。

---

### 7.2 「抄」项的落地要点

#### 7.2.1 健康检查（客户端探活 + 现有 `STATS` 上报 + 服务端路由摘除）

**接哪里最优雅**：参数放**隧道配置**（随 `apply` 下发，符合原则④）；探活执行放**客户端**（只有客户端能直连 `local`；服务端经隧道探活会占用 work 连接、破坏 1:1/零帧语义）；结果经**现有 `STATS` 帧**回传（不新增帧、不新增控制消息）。服务端只做一件事：路由时跳过 `healthy=false` 的隧道。**不抄** frp 的 `proxy_wrapper.go:194-239` 生命周期状态机（`CloseProxy`/`StartProxy` 重注册），我们的隧道是静态路由，不需要「注销/重新注册代理」。

- **Rust 数据面**
  - `rust/src/config.rs` `TunnelCfg` 新增：
    ```rust
    pub struct HealthCheckCfg {
        #[serde(rename = "type")] pub kind: String, // "tcp" | "http"
        #[serde(default)] pub path: String,         // http: "/healthz"
        #[serde(default = "default_hc_interval")] pub interval_sec: u64, // 10
        #[serde(default = "default_hc_timeout")]  pub timeout_sec: u64,  // 3
        #[serde(default = "default_hc_max_failed")] pub max_failed: u32, // 1
    }
    // TunnelCfg 增加: pub health_check: Option<HealthCheckCfg>
    ```
  - `rust/src/proto.rs`：`ConfigTunnel`（CONFIG 帧下发客户端）增加 `health_check: Option<HealthCheckCfg>`（`serde(default)` 兼容）；`StatsTunnel`（STATS 帧）增加 `healthy: Option<bool>`、`health_error: Option<String>`（默认不出现，兼容旧客户端）。
  - `rust/src/client.rs`：新增每隧道一个探活 task（仅 `health_check.is_some()` 时启动，配置变更/取消时随 generation 取消）：
    - `tcp`：`TcpStream::connect(local)` + timeout，成功即关；
    - `http`：写一行 `GET <path> HTTP/1.1\r\nHost: <local>\r\nConnection: close\r\n\r\n`，读状态行，`2xx` 为健康（`path` 为空则按 `/`；不引入额外 HTTP 客户端依赖）；
    - 维护 `healthy: AtomicBool`（初始 true）+ `last_error: Mutex<String>`；失败累计达 `max_failed` 置 false，成功一次即恢复；`stats_payload()`（`client.rs:481-495`）带上两字段。
  - `rust/src/server/stats.rs`：`TunnelStats` 增加 `healthy: AtomicBool`（默认 true）+ `health_error: Mutex<String>`（或 `RwLock<String>`）；`snapshot()`（`:31-46`）输出 `healthy`/`health_error`。
  - `rust/src/server/tunnel.rs` `apply_client_stats`（`tunnel.rs` 现有函数）把 `healthy/health_error` 写入 `StatsStore`。
  - `rust/src/server/mod.rs` / `gateway/mod.rs`：在 `handle_tls`（`:89-95` 查找处）、`handle_plain`（`:157`）、`dispatch_by_host`（`:187`）、`forward.rs:handle_http`（`:403` 查找处）拿到 `RouteEntry` 后检查 `state.tunnel_healthy(&entry.tunnel)`：不健康则跳过该隧道（同域多隧道时选下一条）；若无可用隧道：`mode=http/https`（已终止 TLS）回 `503` 纯文本，`mode=tcp`/`port` 关闭连接；`StatsSnapshot.tunnels[].error` 可复用为 `"health_check_failed: ..."`（或新增字段，二者择一，建议新增 `healthy` + `health_error` 不改 `error` 语义）。
- **Go 控制面**：`go/internal/store/tunnels.go` 加 `health_check` JSON 列；`api/dto.go` TunnelDTO + `supervisor/types.go` TunnelStats 镜像 `healthy/health_error`（Rust 侧 `#[serde(default)]` 兼容）；控制台隧道表单加 4 个字段（type/path/interval/max_failed），列表显示健康状态。
- **契约变更**（需 lead 改 `docs/contracts.md`）：§1.1 CONFIG `tunnels[]` 加 `health_check`；§1.2 STATS `tunnels[name]` 加 `healthy`、`health_error`；§3 ServerConfig `tunnels[]` 加 `health_check`、StatsSnapshot `tunnels[]` 加 `healthy`、`health_error`；§4 `Tunnel` 加 `health_check` 与 `stats.healthy/health_error`。
- **验收**：停掉内网服务 → 默认 10s×1 内 `/api/overview` 该隧道 `healthy:false`，`mode=http` 请求返回 503（不再等超时/502），恢复后 ≤10s 自动 `healthy:true`；`e2e.sh` 全过；未配置 `health_check` 的隧道行为与现在逐字节一致（零回归）；探活连接数 = 每配置隧道每 interval 1 条。

#### 7.2.2 `upstream_host`（Host 改写，`mode=http`）

- **Rust**：`config.rs` `TunnelCfg` 加 `upstream_host: Option<String>`（仅 `mode=http` 生效；非 http 模式设了则 `apply` 校验拒绝或忽略并在 stats `error` 提示——建议直接拒绝，配置错误早暴露）；`gateway/forward.rs:make_upstream_request`（`:211-263`）在现有 `if !headers.contains_key(HOST)` 之后（或之前）用 `upstream_host` 覆盖 `Host`，`X-Forwarded-Host` 仍保持原始域名（现有 `:252-254` 已写入原始 `host` 参数）；值用 `HeaderValue::from_str` 校验，非法则忽略（回退原 Host）并计数 `errors`。
- **Go/契约**：`store/tunnels.go` 加列；`api/dto.go` TunnelDTO 加字段；`contracts.md` §3 ServerConfig `tunnels[]` + §4 `Tunnel` 加 `upstream_host`（**不需要**改 CONFIG 帧，服务器侧 L7 自己用）。
- **验收**：设置 `upstream_host="backend.internal"` 后后端收到的 `Host` 为该值，`X-Forwarded-Host` 仍是浏览器原域名；不设置时与原行为一致（零回归）；每请求 O(1) 头写入。

#### 7.2.3 TLS 正确做法（保持现状，已落地）

- 已具备：session cache 256 + TLS1.3 ticketer（`server/tls.rs:56-64`）、三档 ALPN profile（`:81-93`）、自签兜底带 SAN + 指纹日志（`:99-134`）、exact→wildcard→default 证书选择（`:163-193`）、`pierce/1` 同端口入口（`gateway/mod.rs:75-87`）。**不改代码**，作为「抄 frp 思路且做得更完整」的基线保持。
- 可选加固（对应 12d，值得但不必须）：`client.rs:tls_client_config`（`:538-560`）加 `server_fingerprint`：把 `NoVerifier` 换成「校验证书 DER 的 SHA-256 == 配置指纹」；配置进 `ClientFileConfig`（`client.rs:42-60`）与 client TOML（契约 §5）；控制台/客户端日志已可看到服务端指纹（`server/tls.rs:112-121`）。

---

### 7.3 其它「值得但不必须」的落地点（一句话）

- **PROXY protocol**：`TunnelCfg.proxy_protocol: Option<"v1"|"v2">`；`gateway/mod.rs:passthrough` 与 `ports.rs:handle_conn` 把 peer 地址（`gateway/mod.rs:52/67/146`、`ports.rs:74`）传进来，`acquire_live` 成功后、`relay` 前向 work 连接写一次头（不计数进 `rx_bytes`）；不动帧协议/客户端；契约 §3/§4 加字段。
- **同域多隧道轮询（简化 group）**：`routing.rs:RouteTable` 对相同 `(host, path_prefix)` 的候选保留 `Vec<RouteEntry>` + `AtomicUsize` 游标（`lookup` 时 `fetch_add % len`，跳过 `healthy=false`）；契约 §2 注明；不加 `group/group_key`。
- **自定义请求/响应头**：`TunnelCfg.request_headers/response_headers: BTreeMap<String,String>`；`forward.rs` 在 hop-by-hop 过滤后应用；契约 §3/§4。
- **批量删除**：`POST /api/tunnels/batch-delete {ids}`（或 `DELETE /api/tunnels?ids=a,b`），复用现有删除逻辑循环；契约 §4 加一行。
- **日志流**：`supervisor` 保留最近 500 行环形缓冲（`logRustLog` + Go 自身 slog），`events.go` 增加 `event: log`；不改 Rust/契约。
- **限速**：`TunnelCfg.bandwidth_limit: Option<u64>`（bytes/s，仅 server 侧）；在 `relay.rs` 的 `Counted`/copy 循环每 64 KiB 做一次无锁原子令牌扣减（`fetch_update`），未配置走现有无分支路径；验收：未配置时 bench 基线不变（±2%），配置 1 MiB/s 时实测 ≤1.05 MiB/s。
- **日流量**：Go 侧 `supervisor` 每 2s 拿累计值，按日期滚存基线到 SQLite（`settings` 或新表），`Overview.tunnels[].today_rx/today_tx`；零数据面改动。
- **Prometheus `/metrics`**：`go/internal/api` 新增 handler，从 `supervisor.State` 导出 `pierce_server_client_counts`、`pierce_server_proxy_counts`、`pierce_server_connection_counts`、`pierce_server_traffic_in/out`（同名 frp 风格）；无需数据面/契约改动（REST 新端点可补 §4 表）。
- **mTLS / 指纹固定**：见 12c/12d；`client_ca` + `client_cert/key`（server 侧 `rustls::server::WebPkiClientVerifier`）与 `server_fingerprint`（客户端 `NoVerifier` 替换），均默认关闭。

---

### 7.4 明确不抄的一句话理由（汇总）

- **3a 自动子域名**：全局 `SubDomainHost` × 本地 `subdomain` 拼域名的隐式耦合。
- **4a frp router**：`HasPrefix` 按字符串匹配 + 通配/`*` 兜底/按用户路由叠在一张表靠顺序回退；我们已有更严实现，trie 是不必要的状态。
- **4d `locations`**：一个代理多条路径的配置糖，多条隧道更显式。
- **5a Basic 认证**：Server 端复制账号密码，认证边界分裂且只覆盖 `http` 一档。
- **5b 自定义 404**：把静态资源生命周期塞进数据面，只为换文案。
- **5c HTTP CONNECT**：hijack + 任意目标代理 + 鉴权分支，Server 端变成通用 HTTP 代理。
- **6 插件体系**：10 个插件 + 注册表 + 每插件配置/生命周期/热重载，典型过度设计；unix socket 只需 `local` 支持 `unix:` 一处分支。
- **7b 客户端 reload/文件 store API**：客户端本地文件成为第二真相源，冲突原则④。
- **8a diff 重启 reload**：`DeepEqual` 变化即 stop→recreate，杀掉在途连接且非事务；我们的原子快照更优。
- **8b `GracefulClose`**：只等控制面消息，数据面无 drain，无现成设计可抄。
- **8c 监听先开后关**：frp 未实现（未覆盖原因：代理级 stop→recreate 模型没有 listener 事务）；这是我们自己的小修，不来自 frp。
- **9 PortManager**：probe-then-bind 两段式有 TOCTOU，位图/随机/预留/清理 worker 状态多；我们一次 `bind` 原子且 `port_errors` 可观测。
- **12b 默认跳过证书校验**：让自签零配置能跑的捷径，代价是 MITM 可窃取 token；用 12d 指纹固定替代。
- **13a KCP**：UDP 用户态 ARQ/FEC 20+ 调参状态、破坏单端口 TCP 模型，无稳定收益。
- **13b QUIC**：当前 pool 1:1 TCP 已 2.5 GB/s / 0.11 ms；UDP 可达性差且原生多流重新引入多流调度复杂度（保留路线图，单独立项）。
- **13c WebSocket/WSS**：为穿 HTTP 中间盒加升级+帧封装，与 ALPN `pierce/1` 入口重叠。
- **13d 首字节 `0x17` 伪装**：非标准 TLS 伪装（frp 自己默认已关），破坏 `0x16` 嗅探与标准 TLS 生态。
- **14a mux**：与原则②相悖；重新考虑需同时满足「连接数触顶 + 已有 QUIC/必须 0-RTT + 能做公平调度与故障隔离」。
- **14b tcpmux**：HTTP CONNECT 复用需要中间代理配合，与 ALPN `pierce/1` 入口重复且多一套多路复用/鉴权路径。
- **14c xtcp**：NAT 类型/STUN/中继回退状态多，与单端口网关核心无关；v1 非目标（spec §11 留 v2）。

