# ProxyDeck Rust L7 数据面 代码级研究（供 Pierce v3 L7 决策）

- 研究对象：`/workspace/proxydeck/dataplane/l7/src/`（13.7k 行；本文件只读，未改动任何 ProxyDeck 文件）
- 对照对象：Pierce v3 `/workspace/pierce/rust/src/server/gateway/forward.rs`、`/workspace/pierce/rust/src/server/pool.rs`
- 依赖版本（`/workspace/proxydeck/dataplane/l7/Cargo.toml:15-30`）：hyper 1（lock 1.13.1）、hyper-util 0.1.23、rustls 0.23、tokio-rustls 0.26、quinn 0.11
- 引用格式：`文件:行`，路径相对 `/workspace/proxydeck/dataplane/l7/src/`（Pierce 侧写 `pierce:` 前缀）。凡代码里没有的，标「未确认」。

---

## §1 架构：accept → upstream 的层次

### 1.1 进程与线程模型

```
main (main.rs:1293)
 └─ rust_workers() = (cpus/2).clamp(1,8)              main.rs:1333-1348   ← 实测注释："6 workers beat 2/3/4/8/12"
    ├─ 0 → legacy: 一个 multi_thread runtime 跑全部 listener  main.rs:1317-1326, 1422-1480
    └─ n → thread_per_core_main                        main.rs:1497-1555
         ├─ control thread: multi_thread rt (h3 / streams / health / stats / config watch)
         │                                                 main.rs:1647-1677
         └─ worker i ∈ 0..n: 每个 OS 线程一个 current_thread runtime
              ├─ 自己 bind SO_REUSEPORT :80  → accept_loop   main.rs:1595-1603
              ├─ 自己 bind SO_REUSEPORT :443 → accept_loop   main.rs:1604-1612
              └─ 连接在本线程内 accept→read→proxy→write 完成（无 task 迁移）
                                                            main.rs:1484-1496 注释
```

要点：**listener 是 per-worker 的**，连接亲和到线程；上游 HTTP/1.1 连接池按线程分片（`http1_client.rs:30-34` 注释：pooled `TcpStream` 注册在创建它的 runtime 上，不许跨线程）。这是「thread-per-core」而非「shared runtime + work stealing」。

### 1.2 每条连接的路径

```
TcpListener::accept                       server.rs:299（在 permit 之后，:270-274）
 └─ spawn_connection                      server.rs:177-205
     ├─ tune_accepted_stream  (Linux 空操作，NODELAY 由 listener 继承)  server.rs:96-103
     ├─ conns.track() (ConnTracker 计数，用于优雅停机)   server.rs:185, main.rs:393-440
     ├─ [PROXY protocol v1/v2，仅受信来源]              server.rs:191-200
     └─ serve_accepted                                server.rs:29-87
         ├─ 明文 → serve_http1                        server.rs:85
         └─ TLS  → LazyConfigAcceptor                 server.rs:34-36
              ├─ 从 ClientHello 取 SNI → 路由 → 4 选 1 TLS 配置   server.rs:38-70
              ├─ set_buffer_limit(512 KiB)            server.rs:74-76
              └─ handshake → serve_conn_tls           server.rs:77-78, 400-432
                   ├─ ALPN == h2 → hyper http2::Builder server.rs:408-428
                   └─ else      → hyper http1::Builder  server.rs:430, 436-465
```

### 1.3 关键结构体

| 结构 | 位置 | 职责 / 关键字段 |
|---|---|---|
| `AppState` | `main.rs:266-309` | `router: ArcSwap<Router>`、`tls_configs: ArcSwap<TlsServerConfigs>`、`default_client: HttpsClient`、`clients/h2c_clients: Mutex<HashMap<..>>`、`http_conn_limit/https_conn_limit: Arc<Semaphore>`、`conns`、`cache`、`streams`、`rebind: watch::Sender<u64>` |
| `TlsServerConfigs` | `tls.rs:426-432` | `h2 / h1 / mtls_h2 / mtls_h1` 四套 `Arc<ServerConfig>`，热更新整体替换 |
| `CoalescedTls<I>` | `server.rs:323-398` | 包 `TlsStream`：`poll_read` 循环抽干已解密明文（绕过 tokio-rustls 0.26 每 record 一次 read 的限制），并**转发 `poll_write_vectored`/`is_write_vectored`** |
| `ConnMeta` | `main.rs:445-449` | `remote: IpAddr`、`real_ip: HeaderValue`、`sni: Option<String>` |
| `L7Body` + `L7BodyKind` | `main.rs:565-575, 618-625` | `Empty / Full(Bytes) / Incoming / Fast(Http1ResponseBody) / Boxed / Gzip`；自带访问日志状态、idle 定时器、`out_bytes` 批量统计 |
| `IdleTimeoutBody<B>` | `main.rs:125-211` | 请求体每帧空闲超时（默认 60s，`PD_CLIENT_BODY_TIMEOUT_MS` 覆盖，`tls.rs:245-250`） |
| `PoolHandle` | `http1_client.rs:48-50` | `[Mutex<Vec<PooledConn>>; 64]` 线程分片 |
| `StreamingBody` | `http1_client.rs:545-553` | 上游响应流：`stream: Option<TcpStream>` + `buf: BytesMut` + `BodyFraming` + `pool` 引用 |
| `UpstreamIo` / `CountingIo` | `proxy.rs:1345-1348, 1410-1413` | WebSocket 隧道：Plain/Tls 双态；计数包装（vectored 也计数） |
| `FileLogger` | `logging.rs:39-42` | `SyncSender<LogMsg>` + `dropped: AtomicU64` |
| `UpstreamIo` 之外的 `Http1ResponseBody` | `http1_client.rs:494-497` | `Buffered(Bytes)`（整块内联）/ `Streaming(Box<StreamingBody>)` |

生产端两个上游客户端（`proxy.rs:672-680`）：

- **fast path**：`http1_client::request` —— 手写 HTTP/1.1，仅明文 HTTP 且下游不是 h2（`proxy.rs:675`）
- **hyper legacy client**：`state.default_client`（`main.rs:1383-1389`，`tls.rs:364-391`，`https_or_http + enable_http1 + enable_http2`）用于 HTTPS、以及「下游 h2 → 上游明文 http」；`state.h2c_client_for`（`main.rs:363-392`，`tls.rs:393-423`）用于 h2c/gRPC（`http2_only(true)`，多路复用）

---

## §2 两条完整请求路径 + 每次分配/拷贝发生点

### 2.1 HTTP/1.1 请求（下游 h1 → 上游明文 HTTP，走 fast path）

| # | 步骤 | 位置 | 分配/拷贝 |
|---|---|---|---|
| 1 | `service_fn` 闭包（每连接一个，捕获 `&state`,`&conn`） | `server.rs:440-451` | 0（栈） |
| 2 | `headers_want_upgrade` → `hyper::upgrade::on(&mut req)` | `server.rs:444-448` | 0（仅 upgrade 时） |
| 3 | `proxy_request` → alt-svc（仅 TLS+h3 时） | `proxy.rs:35-57` | 0 |
| 4 | Host / path 解析；无 Host 时 `authority().host().to_string()` | `proxy.rs:71-95` | 1 次 String（仅无 Host 请求） |
| 5 | `RequestLogBase::from_request`（method/path/3 个 HeaderValue clone） | `main.rs:533-543` | 0（`Method`/`PathAndQuery`/`HeaderValue` 都是 refcount clone） |
| 6 | `router.match_host`（thread-local 命中缓存，`Route` 是 `Arc<Host>`） | `proxy.rs:102-105`；`router.rs:15-20, 128-152` | 0 |
| 7 | ACL 判定 + `select_location` | `proxy.rs:230-245` | 0；**若 location 是 `~` 正则则每次 `Regex::new` 编译**（`router.rs:211-212`） |
| 8 | `build_add_headers/build_set_headers` | `proxy.rs:296-309` | 仅配置了 advanced 时分配 Vec |
| 9 | `handle_host_request`：`select_location` **再来一次** | `proxy.rs:364` | 同上（正则 location 第二次编译） |
| 10 | 声明长度 vs body limit 检查 | `proxy.rs:479-494` | 0 |
| 11 | 构造 upstream `Uri`（scheme/authority 预计算，`parts` 组装） | `proxy.rs:496-539` | 0（authority 是 `Bytes` clone） |
| 12 | 无 body 快路径：`into_parts` + `empty_body()`（`L7Body::empty`） | `proxy.rs:566-574`；`sites.rs:12-14` | 0 |
| 13 | 有 body：`IdleTimeoutBody::new` → `map_frame` 计数 → 需要时 `Limited` → `.boxed()` | `proxy.rs:575-600`；`main.rs:213-229` | 1 次 `Box`（`.boxed()`）；**每 DATA 帧一次 `stat.add_bytes_in` 全局 atomic**（`proxy.rs:580-585`，`stats.rs:9-18, 44-49` 有 `enabled()` 闸门） |
| 14 | header 改写（`x-forwarded-*`、`x-real-ip`、`connection` 清理） | `proxy.rs:602-658` | `forwarded_for` 与 `HeaderValue::from_str` 各 1 次分配 |
| 15 | 选池：`matched_loc.forward_pool.or(host.forward_pool)` | `proxy.rs:681-686`；池在 router 构建期已 intern（`router.rs:85-93`） | 0（`unwrap_or_else` 的 `format!` 实际不触发） |
| 16 | `http1_client::request`：`into_parts`、chunked 则先 peek 一帧 | `http1_client.rs:982-1014` | `take_head_buf()` 复用线程本地 `Vec<u8>`（`http1_client.rs:266-286`，池上限 64），常态 0 分配 |
| 17 | `build_request_head`：把 method/path/每个 header 逐字节拷进 `head` | `http1_client.rs:288-321` | **1 次 head 拷贝** |
| 18 | `send_once`：peek 首个 body 帧；≤ 64 KiB 则 `head.extend_from_slice(data)` 合并 | `http1_client.rs:836-855` | **首帧再拷贝一次（≤64 KiB）** |
| 19 | `write_all(head)` — 一个 syscall 带出 head(+首帧) | `http1_client.rs:856` | syscall 1 |
| 20 | 剩余 body：`write_request_body` 按 64 KiB 批次抽帧，固定长度走 `Vec<Bytes>`（零拷贝），chunked 走 `framed` BytesMut（**一次拷贝**） | `http1_client.rs:377-435, 346-375` | chunked：每字节 1 次 memcpy |
| 21 | `flush_pending` → `write_chunks`：最多 16 个 `IoSlice` 一次 `write_vectored` | `http1_client.rs:438-452, 1055-1101`（vectored 在 `:1080`） | syscall 1 / 16 片 |
| 22 | `read_response_head`：直接读进池化 `BytesMut`（容量不足 reserve 8 KiB，头部上限 64 KiB） | `http1_client.rs:230-264` | 复用池化 buffer，0 新分配 |
| 23 | `split_to(head_end).freeze()` + `parse_response_head`：header value 用**切片共享**同一个 `Bytes` | `http1_client.rs:255-256, 200-206` | 0 拷贝（`from_maybe_shared` 共享底层 buffer） |
| 24 | `HeaderMap::with_capacity(8)` | `http1_client.rs:184` | 1 次分配（+扩容） |
| 25 | 小 body 内联：`try_read_buf` 一次（CL ≤ 8192）→ 凑齐则 `buf.split_to(len).freeze()`，**连接立刻 put 回池** | `http1_client.rs:896-900, 914-929` | 0 拷贝（`BytesMut` 区段所有权转移） |
| 26 | 大 body：`Box::new(StreamingBody)` | `http1_client.rs:932-940` | 1 次 Box |
| 27 | 流式读：`poll_read_more` 直接读进 `buf.chunk_mut()`（unsafe `ReadBuf::uninit`），容量不足 reserve 64 KiB | `http1_client.rs:556-589` | syscall 1 / 64 KiB，0 拷贝 |
| 28 | 响应处理：`buffered_bytes()`（refcount）、gzip 内联或流式、cache 写入 | `proxy.rs:757-870` | gzip 才分配；cache 命中路径 0 拷贝 |
| 29 | `set_upstream_stat` + `finish_with_access_log`（构造 `AccessLogInfo`） | `proxy.rs:871`；`main.rs:924-962` | `remote_user` 非空时 1 次 String |
| 30 | hyper 回写：`L7Body::poll_frame` 累计 `out_bytes`（本地累加，Drop 时一次 atomic） | `main.rs:848-863, 577-585` | 0 |
| 31 | body 结束/丢弃 → `AccessLogState::drop` 格式化访问行（`String::with_capacity(160)`）→ `try_send` | `main.rs:899-916`；`logging.rs:248-282, 101-115` | 每请求 1 次 String + 队列消息 |

**结论（h1 fast path）**：稳态每请求约 **4 次堆分配**（请求 head 的 `Vec` 复用后为 0；实际是 boxed body 1、HeaderMap 1、String 访问行 1，偶发 1-2），**数据面拷贝 1 次**（head 序列化）+ chunked 时另 1 次；响应体零拷贝（`Bytes` 所有权转移）。

### 2.2 HTTP/2 请求（下游 h2 → 上游明文 HTTP）

| # | 步骤 | 位置 | 分配/拷贝 |
|---|---|---|---|
| 1 | `Arc::new(ConnMeta)` 每连接一次；每个请求 clone `Arc<AppState>` + `Arc<ConnMeta>` | `server.rs:411, 412-416` | 每请求 2 次 atomic inc（0 堆） |
| 2 | `builder` 只设 4 项：stream window 8 MiB、conn window 32 MiB、max frame 64 KiB、send buf 4 MiB | `server.rs:417-422` | — |
| 3 | `CoalescedTls(stream)` 包一层；h2 自己分配连接/流缓冲 | `server.rs:423-428` | hyper/h2 内部（未逐行统计，**未确认**） |
| 4 | `proxy_request` → 同上 4-13 步 | `proxy.rs:35-601` | 同 h1 |
| 5 | **关键分叉**：`fast_http1 = scheme=="http" && !use_h2c && transport != Transport::Http2` → 下游 h2 时**恒为 false** | `proxy.rs:675` | — |
| 6 | `custom_client`：`connect_ms<=0 && !verify_tls` 时 None → 用 `state.default_client` | `proxy.rs:676-680, 742-743` | — |
| 7 | `client.request(out)`（hyper legacy Client，带全局连接池） | `proxy.rs:742-744` | hyper 内部：池锁 + 连接 dispatch task + channel（未逐行统计，**未确认**） |
| 8 | 响应体 `Incoming` → `L7Body::incoming`（不 box，不缓冲） | `proxy.rs:753`；`main.rs:654-662` | 0 |
| 9 | 后续响应处理/日志同 h1（27-31 步） | `proxy.rs:756-903` | 同 |

**结论（h2 下游）**：h2 请求**不会**复用 fast path 的手写客户端，走 hyper legacy client。**上游明文 http 时，hyper 只跑 HTTP/1.1，因此每条下游 h2 流各占一条上游 TCP 连接**（多路复用只发生在 h2c 或 TLS 协商到 h2 的上游：`tls.rs:379-383` 的 `enable_http2`）。这是 §4 的核心事实。

### 2.3 请求/响应是否有整块缓冲

- 请求体：**流式**（`proxy.rs:571-601`）；只有「首帧 ≤ 64 KiB」被合并进 head（`http1_client.rs:848-855`）。上游 body 上限 2 GiB（`sites.rs:16, 19-24`），以 `Limited` 流式强制（`main.rs:213-229`）。
- 响应体：**默认流式**。只有两处整块读入内存：
  1. content-length ≤ 8192 且与头一起到达 → `Buffered(bytes)`（`http1_client.rs:896-929`）
  2. 可缓存响应且 CL ≤ 2 MiB → 主动读完整块写缓存（`proxy.rs:819-866`，`cache.rs:17` `CACHE_MAX_BODY = 2 MiB`）
- gzip：已缓冲则内联压缩，否则 `L7Body::gzip` 流式压（`proxy.rs:775-805`，`main.rs:763-809` 每帧 `write_all` + `flush`，有 memcpy 与 CPU 成本）。

---

## §3 常量表（名称 / 值 / 位置 / 他们注释里的实测理由原文）

| 常量 | 值 | 位置 | 注释原文摘句 |
|---|---|---|---|
| `STREAM_WINDOW` | 8 MiB | `tuning.rs:15` | "hyper and quinn default to 1–1.25 MiB, which capped a 300 ms WAN upload at ~3–4 MB/s no matter how fast the backend was." |
| `CONN_WINDOW` | 32 MiB | `tuning.rs:18` | "Per-connection flow-control receive window for HTTP/2."（无实测数字） |
| `H2_MAX_FRAME_SIZE` | 64 KiB | `tuning.rs:24` | "The 16 KiB default splits an upload body into 4× as many DATA frames as needed; 64 KiB cuts the per-frame framing and scheduling overhead." |
| `H2_SEND_BUF` | 4 MiB | `tuning.rs:30` | "A limit, not a preallocation. hyper's 400 KiB default throttled one large response to `buffer / RTT` on a high-BDP path." |
| `TLS_BUF_LIMIT` | 512 KiB | `tuning.rs:36` | "64 KiB by default, so a bulk TLS write costs one syscall per 64 KiB and then stalls while the buffer drains." |
| `H3_SEND_WINDOW` | 32 MiB | `tuning.rs:39` | "our own cap on data in flight per stream" |
| `H3_INITIAL_MTU` | 1452 | `tuning.rs:44` | "the QUIC 1200-byte floor, which starts every connection with up to ~20 % less payload per packet" |
| `QUIC_SOCKET_BUFFER` | 7 MiB | `tuning.rs:47` |（无） |
| `BODY_BATCH` | 64 KiB | `tuning.rs:51` / 用在 `http1_client.rs:386, 392` | "Body bytes coalesced into one write when forwarding an upstream request body." |
| `UPSTREAM_READ_CHUNK` | 64 KiB | `tuning.rs:54` / `http1_client.rs:564-566` | "Spare capacity kept when reading an upstream response body." |
| `HEAD_BODY_MERGE_LIMIT` | 64 KiB | `tuning.rs:58` / `http1_client.rs:851` | "Merge the request head with the first body frame when the frame is at most this big, so both leave in one write." |
| `STREAM_COPY_BUF` | 32 KiB | `tuning.rs:61` / `streams.rs:558` | "Copy buffer for L4 stream relays." |
| `MAX_HTTP_CONNS` | 4096 | `server.rs:173` / 信号量 `main.rs:1415-1416` | "Max concurrent accepted connections per protocol port (Go `MaxHTTPConns`)." |
| `HEADER_READ_TIMEOUT` | 15 s | `server.rs:175, 455` | "Go `http.Server`: ReadHeaderTimeout 15s, IdleTimeout 120s."（**IdleTimeout 未实现**，见 §6） |
| `listener_shards()` | `1..=8` | `server.rs:107-119` | "Capped to avoid excessive idle loops on very large machines." |
| listen backlog | 4096 | `server.rs:159`、`main.rs:1636` |（无） |
| `TCP_DEFER_ACCEPT` | 1（1 s 内核兜底） | `server.rs:126-137` | "Ask the kernel to defer the accept notification until the client has sent data (bounded by the 1s kernel fallback)." |
| `rust_workers()` | `(cpus/2).clamp(1,8)` | `main.rs:1333-1348` | "Measured on a 12-CPU box (load generator and upstream co-located): 6 workers beat 2/3/4/8/12 on basic and short connections" |
| `IDLE_TIMEOUT`（上游池） | 30 s | `http1_client.rs:29`（只在 `take` 时检查 `:93-96`） |（无） |
| `POOL_SHARDS` | 64 | `http1_client.rs:34` | "Shards are thread-exclusive: a pooled `TcpStream` is registered with the runtime of the thread that created it, so it must never be taken by another thread" |
| `MAX_IDLE_PER_SHARD` | 256 | `http1_client.rs:38` | "Must stay above the number of concurrent requests a single worker serves, otherwise returned connections are closed and immediately reopened" |
| 上游响应头上限 | 64 KiB | `http1_client.rs:239-241` | — |
| 上游 chunk-size 行上限 | 1024 B | `http1_client.rs:670` | — |
| 上游 trailers 上限 | 64 KiB | `http1_client.rs:742` | — |
| 小响应内联阈值 | 8192 B | `http1_client.rs:897, 915` | "Upstreams usually write the head and a small body as two packets. When only the head has arrived, one non-blocking read picks the body up in the same epoll cycle" |
| upgrade 头上限 / 超时 | 64 KiB / 10 s | `proxy.rs:1031, 1026, 968, 998` | — |
| 默认 body 上限 | 2 GiB | `sites.rs:16` | "2GB default, matching Go" |
| 请求体空闲超时 | 60 s | `main.rs:1397`、`tls.rs:245-250` | "a stalled client cannot pin a connection and an upstream request forever" |
| cache 条目 / 单体 / 总量 / TTL | 1024 / 2 MiB / 128 MiB / 30 min | `cache.rs:16-19` | — |
| 日志队列 / 单片 / 备份 / flush / 空闲关闭 | 8192 / 10 MiB / 5 / 100 ms / 120 s | `logging.rs:13-17` | — |
| h3 并发双向流 / idle / keepalive | 256 / 30 s / 10 s | `http3.rs:54-55, 61-66` | "many concurrent upload streams cannot be throttled by a shared cap"（`:56-57`） |
| h1 keep-alive | 开 | `server.rs:453` | — |
| 依赖默认（非本仓代码，已核实） | h1 `max_buf_size` 417,792 B；h2 server `max_concurrent_streams = 200`；hyper-util 池 `idle_timeout 90 s / max_idle_per_host = usize::MAX` | hyper-1.13.1 `src/proto/h1/io.rs:23`、`src/proto/h2/server.rs:69`；hyper-util-0.1.23 `src/client/legacy/client.rs:1050-1051` | ProxyDeck **没有覆盖**这三项（`server.rs:417-422, 452-455`；`tls.rs:385-390`） |

---

## §4 上游连接池语义与并发上限

### 4.1 三种上游通道，三套池

| 通道 | 触发条件 | 池实现 | 键 | 上限 | 过期 |
|---|---|---|---|---|---|
| A `http1_client`（手写 h1） | `scheme=="http" && !use_h2c && 下游!=h2`（`proxy.rs:675`） | `PoolHandle` = `[Mutex<Vec<PooledConn>>; 64]`（`http1_client.rs:48-50`） | 进程级 intern 的 `"host:port"`（`http1_client.rs:66-76`；在 router 构建期生成 `router.rs:85-93`） | 每分片 idle ≤ 256（`http1_client.rs:100-110`）；**在用连接无上限** | 30 s，但**只在 `take()` 时惰性判断**（`:93-96`），无后台回收 |
| B hyper legacy `Client` | HTTPS 上游，或下游 h2 → 明文 http（`proxy.rs:676-680, 742-743`） | hyper-util legacy pool | URI origin（+TLS 配置） | `max_idle_per_host = usize::MAX`（默认，未覆盖），在用无上限 | 90 s（默认），有后台清理 |
| C hyper h2c `Client` | `scheme=="http"` 且（gRPC 或 `advanced.upstream_http2`）（`proxy.rs:388-389, 722-741`） | `AppState.h2c_clients: Mutex<HashMap<H2cClientKey, Client>>`（`main.rs:278, 363-392`） | `(host, port, connect_ms)` | **一条连接多路复用**所有流 | 连接级 |

另：`state.clients`（`main.rs:276, 329-361`）按 `ClientKey{connect_ms, verify_tls, ca_file, host_ca_file, client_cert_hash}` 缓存 HTTPS client，**永久缓存，配置变更不清**。

### 4.2 复用键（防止跨 origin 串用）

- A：键就是 `host:port`，一张池只服务一个 origin。热更新换 upstream 时新键 → 新池，**旧池 Box::leak 永不释放**（`http1_client.rs:73`），容量按池对象 × 64 个 Mutex。
- B：hyper 以 `(scheme, authority)` + connector 归池。
- C：键含 host/port，天然隔离。

### 4.3 「一个浏览器 h2 连接的多条流是否各占一条上游连接？」

- **上游明文 http（最常见）**：**是，每条流一条上游 TCP 连接**。原因不是池设计，而是 `proxy.rs:675` 把 `Transport::Http2` 从 fast path 排除后又回退到 hyper 的 **h1-only** connector（`tls.rs:372` `enforce_http(false)`，但明文 URI 不会协商 h2；只有 `use_h2c` 才 `http2_only`）。
- **上游 TLS 且 ALPN 协商到 h2**：`enable_http2()`（`tls.rs:383`）→ hyper 会把同一 origin 的多条流多路复用到一条 TLS 连接上，受上游 `SETTINGS_MAX_CONCURRENT_STREAMS` 限制（取值由上游决定，**未确认**）。
- **上游 h2c**：一条连接多路复用（`http2_only(true)`，`tls.rs:417`）。

### 4.4 上限在哪（FD / 连接数 / 缓冲内存）

下游侧（有明确上限）：

- `MAX_HTTP_CONNS = 4096` 每协议端口，共享一个 `Semaphore`（`server.rs:173, 233-237, 270-274`；`main.rs:1415-1416`）。**先拿 permit 再 accept**，超限时靠监听 backlog(4096) 反压（`server.rs:242-243` 注释）。
- 但 permit 的**持有时间没有上界**：h1 keep-alive 空闲连接不超时（`HEADER_READ_TIMEOUT` 只覆盖读头，`server.rs:455`；注释声称的 120 s IdleTimeout 没有实现，`server.rs:174-175`），h2 连接无 header 超时也无 idle 超时；TLS 握手无超时（`server.rs:36, 77` 直接 `.await`）。

上游侧（**没有硬上限**）：

- 在飞连接：只要请求并发上涨就 `open_conn`（`http1_client.rs:1037`），或由 hyper 池新建。代码里没有任何 `Semaphore`/计数字段约束上游连接总数。
- 空闲连接上界（A）：`64 分片 × 256 = 16,384` 每池；实际只用 `rust_workers` 个分片（≤8）→ 约 `8 × 256 = 2048` 每 upstream origin；origin 数由配置决定（无上限）。
- 空闲连接上界（B）：`usize::MAX` 每 host（依赖默认值）。
- 因此 **上游 FD 上界 = 下游并发流数**，而下游 h2 允许 `4096 连接 × 200 流(hyper 默认) = 819,200` 并发流。真实边界是进程 `RLIMIT_NOFILE`（运行时值**未确认**）。这是 ProxyDeck 数据面最薄的一处。

内存上界（都是「上限，非预分配」，但上界极大）：

- 下游 h2：`CONN_WINDOW = 32 MiB` 每连接 + `STREAM_WINDOW = 8 MiB` 每流（`server.rs:419-420`）→ 理论峰值 `4096 × 32 MiB ≈ 128 GiB`（未读数据全在内存）。
- 下游 TLS：`TLS_BUF_LIMIT = 512 KiB` 每连接（`server.rs:75`）→ `4096 × 512 KiB = 2 GiB`。
- 下游 h1：hyper 默认读缓冲 ≈ 408 KiB（417,792 B）每连接 → 约 1.6 GiB。
- 上游 h2（B/C）：客户端窗口同为 8 MiB/32 MiB（`tls.rs:386-389, 418-421`）→ 每条上游 h2 连接同样 32 MiB 上界。
- 上游 h1 响应：`StreamingBody` 只 reserve 64 KiB（`http1_client.rs:564-566`）→ 每连接 ~64 KiB，可控。

---

## §5 与 Pierce v3 L7 逐条对照

> Pierce v3 现状摘要：`serve_l7` 用 `hyper_util::server::conn::auto`（`pierce:rust/src/server/gateway/forward.rs:425`），每个请求 `checkout()` 借一条 work 连接并 `http1::handshake`（`forward.rs:283-334`），响应体 `PooledBody` 读完把 `SendRequest` 还回 `reuse` 池（`forward.rs:120-176`，`pool.rs:500-525`）。

### P1 下游 accept 分片与 listener 参数 —— 差 1 个数量级的 syscall

- **他们**：`listener_shards() = 1..=8`（`server.rs:107-119`），每 shard 独立 `TcpSocket` + `SO_REUSEPORT` + `TCP_DEFER_ACCEPT` + `TCP_NODELAY` + backlog 4096（`server.rs:148-159`）；`TCP_NODELAY` **设在 listener 上由 accept 继承**，per-connection `setsockopt` 被跳过（`server.rs:96-103`）；`TCP_DEFER_ACCEPT` 让首读通常已带请求头（`server.rs:121-137`）。
- **我们**：`accept_loops() = 1..=4`（`pierce:server/mod.rs:220-226`），backlog 4096 + 条件 `SO_REUSEPORT`（`pierce:util.rs:127-152`）；`tune_tcp` 每连接 `set_nodelay` + `TCP_QUICKACK` + `SO_KEEPALIVE`（`pierce:util.rs:164-180`）；**无 `TCP_DEFER_ACCEPT`**；每个连接先 `peek` 一个字节判定协议（`pierce:gateway/mod.rs:87-93`）。
- **差距**：缺 `TCP_DEFER_ACCEPT`（每新连接多一次 epoll 往返）；`peek_first_byte` 又加一次 syscall（虽必要）；shard 上限 4 vs 8。
- **建议（可验收）**：① 在 `bind_listener_socket` 里加 `TCP_DEFER_ACCEPT=1`（`socket2` 无该 API，需 `libc::setsockopt`），验收：`ss -lti` 显示 `defer_accept 1`，且 `strace -c` 里新连接的 `epoll_wait` 次数下降；② 连接 `accept_loops()` 上限提到 8，验收：`nproc=16` 机器上 32 并发 TLS 握手 p99 不回归；③ `set_nodelay` 移到 listener 上（继承），保留 `set_tcp_quickack`/keepalive 在 accept 后，验收：`strace -f -e trace=setsockopt` 每连接只剩 2 次。

### P2 线程模型：thread-per-core vs 共享 runtime

- **他们**：每 worker 一个 OS 线程 + 一个 `current_thread` runtime + 自己的 listener（`main.rs:1565-1618`），连接不迁移；上游 h1 池按线程分片且**必须**（`http1_client.rs:30-34`）。
- **我们**：单个多线程 runtime，`tokio::spawn` 每连接（`pierce:gateway/mod.rs:47-49`），连接可在核间迁移；池是全局 `Mutex<HashMap<String, ClientSlot>>`（`pierce:pool.rs:188`）。
- **差距**：所有池操作串行化在一个全局 mutex；连接迁移导致 L1/L2 冷启动。
- **建议（可验收）**：**不要整体照搬 thread-per-core**（成本高、会推翻 `CancellationToken`/`select!` 结构）。先做「分片」：把 `Pool.inner` 改成 `[Mutex<HashMap<..>>; N]`（N = 线程数，按 `ClientSlot` 的 client_id 哈希），验收：`cargo bench` 下 8 线程并发 borrow 的 `parking_lot` 争用时间下降 ≥ 50%（或 `perf lock` contention 事件下降一半）。

### P3 下游 h2 参数 —— 我们完全没调

- **他们**：`initial_stream_window_size 8 MiB` / `initial_connection_window_size 32 MiB` / `max_frame_size 64 KiB` / `max_send_buf_size 4 MiB`（`server.rs:417-422`），理由见 `tuning.rs:12-30`（300 ms RTT 下 1 MiB 窗口把上传压到 3-4 MB/s）。
- **我们**：`auto::Builder::new(TokioExecutor::new())` 之后**一个参数都没设**（`pierce:gateway/forward.rs:425-428`）→ 全用默认（h2 默认流窗口约 1 MiB 级，`hyper-1.13.1 src/proto/h2/server.rs:69` 只确认了 `max_concurrent_streams=200`）。
- **差距**：公网高 RTT 下吞吐被窗口卡死；这是我们最直接、最便宜的可验收收益。
- **建议（可验收）**：`serve_l7` 里改用显式 `http2::Builder`（或 `auto::Builder` 的 `http2()` 句柄）设置 `initial_stream_window_size(2-8 MiB)`、`initial_connection_window_size(16-32 MiB)`、`max_frame_size(64 KiB)`、`max_send_buf_size(1-4 MiB)`；验收：`iperf`-式单流下载 200 ms RTT 下 ≥ 3× 提升，且 `max_concurrent_streams` 显式设成与 pool 容量匹配的值（见 P4）。

### P4 上游连接粒度：每条流一条 work 连接 —— 我们真正的天花板

- **他们**：下游 h2 的每条流对上游 h1 各占一条连接，但**没有总数上限**；上游 h2/h2c 时一条连接承载多条流（`tls.rs:379-389, 417`）。
- **我们**：`checkout` 每请求 `acquire_live` 借一条 work 连接 + `http1::handshake`（`forward.rs:283-334`），**永远 h1、永不复用为多路**；并发流数受 `pool_max`（默认 128）约束（`config.rs:367-369`，`server/mod.rs:873-894`）。
- **差距**：① 浏览器 h2 的 200 条并发流（hyper 默认）必然超过 `pool_max=128` → `Err(NoIdle)` → 502（`forward.rs:469-476`）；② 每条流一次 TCP 握手 + `ATTACH`，RTT 成本 × 流数。
- **建议（可验收）**：**不要把 `pool_max` 调大了事**（只是把 FD 压力推给客户端）。做两件事：① `serve_l7` 里给 h2 连接设 `max_concurrent_streams = pool_max/2` 之类的显式值，让浏览器排队而不是让我们 502，验收：h2 压测 200 并发流下 502 计数 = 0，`borrow_timeouts` 只增不持续；② 中长期引入真正的上游 h2c（明文 `prior knowledge`）复用通道，验收：单 tunnel 上 100 并发小请求的 work 连接数 ≤ 8（用 `pool.work_conns()` 断言）。

### P5 上游 keep-alive 池：容量、过期、回收

- **他们**：30 s idle，`take` 时惰性判过期（`http1_client.rs:29, 93-96`），每分片 ≤ 256，**无后台 reaper**（冷 origin 的空闲 FD 永不回收）。
- **我们**：60 s idle（`pool.rs:201`），`take_reuse`/`put_reuse`/`reuse_count` 三处都做 `retain` 清理（`pool.rs:500-525, 596-603`），每 `(tunnel, upstream)` ≤ `http_idle_per_tunnel`（默认 32，`config.rs:371-373`）。
- **差距**：我们的语义**更干净**（有界 + 主动清理）；他们容量更大（每 origin 最多 2048 idle）但没有回收线程。
- **建议（可验收）**：保持我们的语义，**但补一条定时回收**：每 10 s 扫一次 `reuse`，丢弃 `since.elapsed() >= REUSE_IDLE`（现在是惰性，只在下次访问时清）。验收：`reuse_count(tunnel)` 在空闲 61 s 后返回 0，且 `ss -tn state established '( dport = :local )'` 无残留。

### P6 请求体转发：batch + vectored + head 合并

- **他们**：`write_request_body` 按 `BODY_BATCH=64 KiB` 抽帧，固定长度 body 用 `Vec<Bytes>` 零拷贝、`write_vectored` 一次最多 16 片（`http1_client.rs:377-435, 1055-1101`）；小首帧（≤64 KiB）并进 head 一次 `write`（`:847-856`）。
- **我们**：请求体交给 hyper `SendRequest`，由 hyper 自己 framing/write（`forward.rs:477-482`）；没有 batch/合并；`make_upstream_request` 里每个 header 都 `name.clone()/value.clone()`（`forward.rs:248-253`）——`HeaderName`/`HeaderValue` clone 是 refcount，但**每请求仍有 HeaderMap 重建**。
- **差距**：小 POST（JSON ≤ 几十 KB）我们多 1-2 个 syscall；大上传我们依赖 hyper 的 write 策略（hyper h1 默认不会 vectored 合并 head+body）。
- **建议（可验收）**：不重写客户端，只在 `handle_http` 里对 `Content-Length <= 64 KiB` 的请求做「整体读入 + `Full<Bytes>`」一次性写：验收 `strace -c -e write,writev` 下每请求 syscall 数从 ≥3 降到 ≤2，p99 小 POST 延迟不回归。

### P7 响应体：内联小体 + 连接提前归还

- **他们**：CL ≤ 8192 且已随头到达 → 整块 `Bytes` 内联，**连接在返回响应前就 put 回池**（`http1_client.rs:914-929`）；否则流式 `StreamingBody`，读完才归还（`:591-604, 800-817` 半读则丢弃）。
- **我们**：`PooledBody` 读完/`is_end_stream` 才 `put_reuse`（`forward.rs:162-176`），未读完则丢弃。
- **差距**：语义等价（都保证诚实归还）；他们多一层「小体内联」优化，省一次 body poll 调度。
- **建议（可验收）**：低优先。若要省：对 `content-length <= 8 KiB` 的响应，在 `handle_http` 里 `resp_body.collect().await` 后直接 `Full`，验收：小 JSON 响应下 `poll_frame` 调用次数 ≤ 1（可用现有 `TunnelStats.request` 打点对比）。

### P8 h2 上游多路复用能力（我们完全没有）

- **他们**：h2c/gRPC 走 `http2_only` client（`tls.rs:393-423`），HTTPS 上游 ALPN 可协商 h2（`tls.rs:379-389`）→ 一条上游连接承载多流。
- **我们**：无。
- **差距**：功能缺口（不只是性能）。
- **建议（可验收）**：短期不做（见 §6-3）。若做，必须同时给出「上游 h2 连接数上限」的显式配额，否则 FD 边界从「pool_max」变成不可数。验收标准应先定义：`work_conns() <= pool_max` 不变，且单 tunnel 100 并发小请求 ≤ 8 条上游连接。

### P9 热路径统计与日志

- **他们**：统计有全局 `enabled()` 闸门（`stats.rs:9-18`）；响应字节**本地累加、Drop 时一次 atomic**（`main.rs:577-585, 852-861`）；日志用 `sync_channel(8192)` + `try_send`，满了丢弃并计数（`logging.rs:64, 86-115`），访问行格式化 1 次 `String::with_capacity(160)`（`logging.rs:264`），可用 `PROXYDECK_RUST_ACCESS_LOG=0` 整条关掉（`logging.rs:240-246`）。
- **我们**：`CountingStream` 在 `poll_write`/`poll_read` 里**每帧一次 `fetch_add`**（`forward.rs:63-102`），`tunnel.stats` 是全局共享 cache line；无采样；无开关。
- **差距**：多核下每次 64 KiB 就 bounce 一次 cache line。
- **建议（可验收）**：`CountingStream` 改为本地 `u64` 累加 + `Drop` 时一次 `fetch_add`（照抄他们的 `out_bytes` 模式），并加一个 `PIERCE_STATS=0` 闸门（`AtomicBool` load，`Relaxed`）。验收：16 核 40 Gbps 回环打流下 `perf stat -e cache-misses` 下降，`stats.path_totals()` 数值不变（对拍）。

### P10 连接的「上限」本身

- **他们**：4096/端口信号量（`server.rs:173, 270-274`），**permit 无过期**，且 h2 一条连接 200 流不额外计数。
- **我们**：**完全没有下游连接上限**——`accept` 后直接 `tokio::spawn`（`pierce:gateway/mod.rs:62-85`），只有 `FIRST_BYTE_TIMEOUT = 10 s`（`gateway/mod.rs:33, 87-93`）防止静默连接。
- **差距**：我们可以被打爆 FD（每条连接一个 fd + 一个 task），他们至少有一道闸，但他们的闸不带 TTL、且与 h2 流数脱钩。
- **建议（可验收）**：加「permits + 明确 TTL」：① `Semaphore::new(max_public_conns)`，acquire 后再 accept（验收：`ulimit -n` 调到很小仍不 panic，只拒绝新连接，`stats` 暴露 `rejected`）；② 给 h1 keep-alive 设 idle 上限（hyper 无 API → 用 `tokio::time::timeout` 包 `serve_connection` 之外更简单的办法：给连接加一层 idle 检测的 `AsyncRead` 包装，或者接受「无 idle 超时」但把 permit 上限按内存预算算小）。验收：`ab -k` 保持 5000 空闲 keep-alive 连接时，进程 RSS 与 fd 数接近设定上限而非线性增长。

### P11 上游 TLS 的缓冲限制与握手超时（他们内部也不对称）

- **他们**：**入站** TLS `set_buffer_limit(512 KiB)`（`server.rs:74-76`）；**出站** TLS 配置里没有 `set_buffer_limit`（`tls.rs:326-362` 全文无此调用）→ 上游 TLS 仍是 rustls 默认 64 KiB。TLS 握手**没有超时**（`server.rs:36, 77`）。
- **我们**：入站 `TLS_BUF_LIMIT = 512 KiB`（`pierce:server/tls.rs:55`，`gateway/tls.rs:27`）+ **10 s 握手超时**（`gateway/tls.rs:17, 28`）。
- **差距**：握手超时我们**已经比他们好**（这正是 §6 要警惕的反向借鉴）。
- **建议（可验收）**：保持不变；若将来加 upstream TLS（h2c over TLS / 上游 https），要给 `ClientConfig` 的所有连接设 `set_buffer_limit`（用 `ClientConnection` 的 builder 钩子或 `tokio_rustls` 的 `connect_with`）。验收：上游 TLS 大响应 `strace -c -e write` 的 syscall 数 ≈ 字节数/512 KiB。

### P12 TLS 配置选择粒度

- **他们**：4 套 `ServerConfig`（h2/h1 × mtls 有无，`tls.rs:426-432, 583-589`），用 ClientHello 的 SNI 查路由得到 `verify_client`/`http2` 再选（`server.rs:38-70`）；SNI 证书解析支持通配符（`tls.rs:48-64`）；TLS 1.3 ticket 打开（`tls.rs:434-442`）。
- **我们**：`CertPair { tunnel, h1, l7 }` 三套 + ALPN 偏好（`pierce:server/tls.rs:93-97`），ticketer 已开（`server/tls.rs:66-71, 138`），**无 per-host mTLS**。
- **差距**：mTLS 是功能缺口（不是性能）。
- **建议（可验收）**：不急于做；若做，照抄「4 套配置 + SNI→route→选择」的形状，并**务必**在他们的基础上加一条：缺 mTLS 材料时 fail-closed（`server.rs:56-69` 就是这么做的），验收：配了 `verify_client` 但没 CA 的 host 连接被拒，且 `health` 报错可见。

---

### §5 小结：最值得采纳的 3 条（按性价比排序）

1. **P3 下游 h2 窗口/帧参数**（`server.rs:417-422` + `tuning.rs:12-30` 的理由）：改动 4 行、无架构风险，直接解决我们公网高 RTT 吞吐天花板。验收：200 ms RTT 单流下载 ≥ 3×。
2. **P1 accept 层 syscall 削减**（`TCP_DEFER_ACCEPT` + 继承 `TCP_NODELAY` + shard 上限 8）：`server.rs:96-137, 148-159`。验收：新连接 syscall 数与 epoll 次数实测下降。
3. **P9 统计本地累加 + 开关**（`main.rs:577-585, 852-861`；`stats.rs:9-18, 44-49`）：把 `CountingStream` 的每帧 atomic 改成 Drop 时一次。验收：cache-miss 下降且数值对拍一致。

### 最该警惕的 2 条

1. **窗口参数被当成「无成本调优」**：他们把 stream/conn window 提到 8/32 MiB，但**没有 per-connection 内存预算**——4096 连接的上界是 ~128 GiB（§4.4）。我们若照抄 32 MiB，必须先有「并发连接数 × 窗口 ≤ 预算」的显式约束或全局流控预算。
2. **h2 流数与他们自己的 permit 脱钩**：`MAX_HTTP_CONNS` 只数连接，hyper 默认 200 流/连接，实际并发流上界 819,200（§4.4）；且 permit 无过期（h1 keep-alive / h2 都没有 idle 超时，`server.rs:174-175` 的 120 s 从未实现）。我们若引入 permit，必须带 TTL 与流数配额。

---

## §6 不借鉴清单（附代码事实）

1. **不借鉴：h2 服务端 8 MiB / 32 MiB 窗口 + 无 per-conn 预算**
   事实：`server.rs:419-420` 只设窗口，`AppState` 里没有任何字节预算字段（`main.rs:266-309` 全字段已核）。按他们自己的常量，最坏 `4096 × 32 MiB ≈ 128 GiB`。我们可以取 2-8 MiB 窗口，但必须同时有「总缓冲预算」或按 RTT 自适应；否则一步就把内存边界交出去。

2. **不借鉴：`MAX_HTTP_CONNS` 这种「只数连接、不带 TTL、不与流数挂钩」的上限**
   事实：`server.rs:173` 单一常量；permit 在 `spawn_connection` 里随任务存活（`server.rs:187-189`），而 h1 keep-alive 与 h2 都没有 idle 超时（`server.rs:452-455` 只设 `keep_alive/timer/header_read_timeout`；注释 `:174-175` 声称 120 s IdleTimeout，代码里没有）。照抄会得到一个「能被 4096 条空闲 h2 连接永久占满」的闸门。

3. **不借鉴：完整的上游 h2c 多路复用（P8）**
   事实：`tls.rs:393-423` 的 `http2_only` client 是**每 (host,port,connect_ms) 一个**、无连接数配额（`main.rs:278, 363-392`）。对我们的意义：一旦引入「上游多路复用」，FD 边界从「每流一条」变成「每 host 一条」，但随之失去 `pool_max` 这个我们唯一有效的总闸；必须先有配额设计，再做。短期不做。

4. **不借鉴：fast h1 池的惰性过期（无 reaper）**
   事实：`IDLE_TIMEOUT` 只在 `take()` 里判断（`http1_client.rs:29, 93-96`），`put()` 只做容量裁剪（`:100-110`），全仓无定时任务清理池（grep `IDLE_TIMEOUT` 仅这两处）。冷 origin 的空闲 FD 会一直占着直到下次访问。

5. **不借鉴：TLS 握手无超时 + 读头前无限等待**
   事实：`server.rs:34-36`（`acceptor.as_mut().await`）、`:77`（`start.await`）都没有 `timeout`；明文侧靠 `HEADER_READ_TIMEOUT`（`:175, 455`）兜住，TLS 侧没有。我们已经比他们好（`pierce:gateway/tls.rs:17, 28`），不要为了「对齐」而删掉。

6. **不借鉴：每请求编译正则 location，且 `select_location` 每请求跑两次**
   事实：`router.rs:211-212` 在 `select_location` 内部 `Regex::new`（无缓存）；`proxy.rs:230` 和 `:364` 各调一次。这是纯粹的热路径浪费，我们的 `RouteEntry::upstream_for` 是预编译表（`pierce:forward.rs:453`），没有这个问题。

7. **不借鉴：`intern_pool` 的 `Box::leak` + 固定 64 分片数组**
   事实：`http1_client.rs:66-76` 每个 `host:port` 泄漏一个 `PoolHandle`（内含 64 个 `Mutex<Vec<_>>`，`:48-50`），热更新换 upstream 后旧池永不释放；即便只有 8 个 worker，也常驻 64 个 Mutex。我们按 `(tunnel, upstream)` 字符串键 + 单 `HashMap`（`pool.rs:191`）反而更省。

8. **不借鉴：L4 中继的 32 KiB 用户态拷贝（无 splice）**
   事实：`streams.rs:558-578` 是 `read` → `write_all` 循环，`STREAM_COPY_BUF = 32 KiB`（`tuning.rs:61`）；全仓无 `splice`（grep 仅在 `server.rs:229` 出现在注释里的 "list splice"）。Pierce 已有 `splice` 通道（`pierce:relay.rs:110-122`，`splice.rs`），L7 的 passthrough 才该用它。

9. **不借鉴：per-request `HeaderMap` 全量重建里的「逐 header clone」**
   事实：`forward.rs`（我们的）在 `make_upstream_request` 里 `headers.append(name.clone(), value.clone())`（`forward.rs:248-253`）。这本身不是他们的做法（他们是手写 head 序列化，`http1_client.rs:288-321`），但既然 §5-P6 建议「小 POST 整体读入」，就**不要**顺手把那套手写 serializer 抄过来——我们已有 hyper 在跑，自建 serializer 会引入两套 framing 一致性问题（他们的 `absorb_frame`/`chunked` 分支就是这种一致性的长期负担，`:346-375`）。

10. **不借鉴：无幂等保护的「复用连接失败即重试」（仅他们只对无 body 请求重试）**
    事实：`http1_client.rs:1029-1035` 只在 `!has_body` 时重试；我们的 `forward.rs:495-500` 也限定 `GET/HEAD` 且 `body.is_end_stream()`（`forward.rs:462-463`）。**这条我们已经对齐且更严格**，不要改成「任意请求重试」（会破坏 POST 幂等）。

---

## 附录 A：未确认项（代码里查不到，未做运行时验证）

1. h2 服务端/客户端在当前 hyper 1.13.1 下每流/每连接的实际内存峰值（只确认了 builder 参数，未做 RSS 实测）。
2. `RLIMIT_NOFILE` 的部署值（决定 §4.4 的真实并发上界）。
3. hyper legacy client 在「下游 h2 → 上游明文 http」时是否会对同一 origin 复用同一条 h1 连接（代码显示 h1-only connector + 池，但池的并发复用行为未逐行读 hyper 内部）。
4. rustls 客户端默认会话缓存条数（未在本仓配置；依赖默认值）。
5. 上游 h2 `SETTINGS_MAX_CONCURRENT_STREAMS` 的实际取值（由上游决定）。
6. `DEFAULT_IDLE_TIMEOUT`（120 s）在 `logging.rs:16` 只用于**日志文件**空闲关闭，与连接无关；连接侧的 120 s 只存在于 `server.rs:174` 的注释里。

## 附录 B：本次阅读的文件（行数）

`server.rs` 465 / `proxy.rs` 1500 / `http1_client.rs` 1101 / `tls.rs` 648 / `streams.rs` 846（重点 440-640）/ `main.rs` 1680（重点 100-340、500-1010、1110-1680）/ `logging.rs` 649（重点 1-330）/ `tuning.rs` 61 / `cache.rs` 506（常量区）/ `stats.rs` 139 / `http3.rs` 497（30-120）/ `router.rs` 298 / `sites.rs` 220（1-30）/ `config.rs` 447（字段）/ README.md。
Pierce 侧：`server/gateway/forward.rs` 614 / `server/pool.rs` 718 / `server/gateway/mod.rs` 355 / `server/gateway/tls.rs` 47 / `server/mod.rs`（60-180、215-275、820-950）/ `server/tls.rs`（grep）/ `config.rs`（350-430）/ `util.rs`（120-180）。
依赖侧（只读，核实默认值）：hyper-1.13.1 `src/proto/h1/io.rs:23`、`src/proto/h2/server.rs:69`；hyper-util-0.1.23 `src/client/legacy/client.rs:1050-1051`。
