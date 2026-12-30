# frp 机制分析（对照 Pierce）

范围：`reference/frp`（module `github.com/fatedier/frp`，go 1.26）。**行号均对应本仓库该目录**。
一句话结论：frp = 「control 连接 + 按需 work 连接池 + yamux 多路复用 + vhost 域名分流」。功能全，但**默认 `tcpMux` 把全部流塞进一条 TCP**，且**冷路径上每新建一条后端连接都要走控制面往返 + 客户端现拨内网**——Pierce 默认 `transport="pool"`（用了就补的连接池、1:1 裸转发）正是针对这两点。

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
- 语义对照：frp 的池是「取走即消耗、靠补货维持」，Pierce 的 **pool 模式同样是「用了就补」**（契约 §1.2），区别在规模与预热：`pool_target` 32 / `pool_low` 8 / `pool_max` 128，且低水位由 `NEED_WORK` **主动**补（不等请求）；HTTP 侧另有一层「已附着、内网 keep-alive 有效」的复用池（`http_idle_per_tunnel` 32）。Pierce 的 `mux` 模式才是「一条连接多路复用」，且为可选。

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
- 关键结论：`TCPMux` 默认 true（`pkg/config/v1/client.go:155`），所以一个客户端所有并发流共用**一条 TCP 连接**，这是 frp 延迟抖动最大的来源。Pierce 默认 `transport="pool"`（一条 work 连接只跑一条请求连接、不分帧、无跨连接队头阻塞），`mux` 只作为可选（`transport="mux"`，见 design.md 的取舍章节）。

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
3. **yamux 初始窗口 512 KiB / 最大 6 MiB**（`stream.go:32-33`）：窗口涨起来之前吞吐被 BDP 卡住（50 ms RTT 下 512 KiB ≈ 10 MB/s）。→ Pierce 的 mux 模式初始 4 MiB、`WINDOW` 随消费推进；默认 pool 模式不涉及窗口。
4. **队头阻塞**：TCPMux 默认开 → 所有流共用一条 TCP + 一个 session 写锁，大响应抬高高优先级小请求的延迟。→ Pierce 默认 pool 模式一条 work 连接只跑一条请求连接，无跨连接队头阻塞；mux 只在「连接数/FD 受限」时启用（契约 §1.4）。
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
| 传输模式 | 只有 `tcpMux` 一个开关，默认开即全部多路复用（`client.go:155`） | `transport`：`pool`（默认，1:1 裸转发）｜`mux`（可选，10B 头帧 + 流 + 窗口） |
| work 连接池 | 消耗式池，默认 1、最大 5，用完补货（`server/control.go:451-473,641-694`） | pool 模式同样用了就补，但规模 32 / 低水位 8 / 上限 128，`NEED_WORK` 主动补（契约 §1.2.B） |
| 建立一条转发连接 | 池空 → 控制面往返 + 新建 TCP/TLS（或开流）+ 2 条消息 + 客户端拨内网 | 绑定直连：就绪池取一条**零帧直通**（内网连接已预拨）；多隧道：单向 `ATTACH` 后**不等确认**立即转发；复用池命中 0 RTT |
| 多路复用 | yamux over 单条 TCP（`client/connector.go:122-152`），默认开 → 队头阻塞 | 默认 pool 不 multiplex；`transport="mux"` 时才有多路复用与每流窗口 |
| 流控 | yamux 每流窗口，初始 512 KiB / 上限 6 MiB | pool：内核 TCP 流控，无应用层窗口；mux：每流每方向 4 MiB，`WINDOW` 增量显式推进 |
| 单端口分流 | golib mux 按首字节/前缀（`server/service.go:259-386`）+ 独立 vhost 端口 | 单端口首字节分类：`0x16` → TLS（SNI/ALPN），否则明文 HTTP（契约 §2） |
| 端口映射（frp `type=tcp`） | `TCPProxy.Run` 用 `TCPPortManager.Acquire` 独占端口 + `net.Listen`（`server/proxy/tcp.go:49-88`），accept 后每次 `GetWorkConnFromPool`（`server/proxy/proxy.go:307-340`） | `mode=port`：同样独占 `bind_port`（`bind_addr` 可指定地址、`port_range` 可限制），accept 即从预热池取连接 splice；绑定失败进 `port_errors`，只影响本隧道 |
| HTTPS 处理 | 只做 SNI 透传，不终止 TLS（`pkg/util/vhost/https.go:38-50`） | 四档：`port` 独占端口 / `tcp` 透传 / `https`（默认）终止后字节直通 / `http` L7 转发；证书可托管（`certs[]`）也可留在内网（`tcp`） |
| 证书 | 网关不持证书，全靠内网服务 | `certs[]` + `default_cert`，`apply` 热生效（契约 §3）；`mode=tcp` 时仍不持证书 |
| HTTP 转发池 | 全局 `http.Transport`，键 = route+endpoint，64/host，60s 空闲 | 按隧道附着复用池：`http_idle_per_tunnel` 32、空闲 60s 回收，借/还显式记账（契约 §1.2.C） |
| h2 到浏览器 | 明文 h2c 开了但无用；HTTPS 透传看不到请求 | 仅 `mode=http` 在边缘终止 h2，逐请求借 work 连接；默认 `https` 不解析（浏览器 6 条并行 h1） |
| 加密 | 可选 AEAD + 可选 TLS，默认全关；密钥 = token | 隧道侧不强制 TLS（契约 §1）；要机密性用 `pierce/1` 入口或 `mode=tcp`；网关侧强制 HTTPS + rustls 会话复用 |
| 认证 | `md5(token+ts)` 常量时间比较，无新鲜度校验 | `HELLO.token` 比对（契约 §1.1），常量时间比较 |
| 心跳 | 开 TCPMux 后靠 yamux keepalive 30s | control `PING` 15s、45s（3×）判死；未附着 work 连接 55s PING、90s 关闭（契约 §1.2.A/§1.2.B） |
| 重连 | 控制会话重试 + 会话代次（runID）防串话 | 指数退避 1s→30s（契约 §1.2.B）；control 断即摘除全部 work 连接与路由，重连后重建池（契约 §1.2.B） |
| 统计 | metrics 插件 + 控制台 | `STATS` 帧 + 控制口 `stats` 事件，2s 一次，按隧道粒度 |
| 实现语言 | Go 单二进制（frpc/frps 各一） | Rust 数据面（server+client 同二进制）+ Go 控制面 + React 控制台 |
