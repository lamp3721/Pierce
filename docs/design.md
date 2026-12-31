# Pierce 设计

单端口网关式内网穿透：公网只暴露一个端口（默认 `:8443`），按 **Host / SNI** 路由到内网多个服务，网页打开要快。

> 需求、性能指标（P1–P8）与验收口径见 **`docs/spec.md`**；接口字段以 `docs/contracts.md` 为准；线协议细节见 `docs/protocol.md`；frp 对照见 `docs/frp-analysis.md`。

三条主线：**边缘只做「嗅探 → 路由 → 搬字节」，默认不解析 HTTP**；数据面只有 **pool**（用了就补的连接池，v1.1 起 mux 已删除）；隧道默认 `mode="https"`（边缘终止 TLS 后字节直通）。

---

## 1. 三层架构

```
┌───────────────────────────────────────────────────────────────────────────────┐
│  pierce-console (web/, React + Vite + TS)                                     │
│  REST /api + SSE /api/events(2s)  →  只做展示与表单，无业务逻辑               │
└───────────────────────────────────────────────────────────────────────────────┘
                 │ HTTP :8080（同源，静态产物由 pierced 托管）
┌───────────────────────────────────────────────────────────────────────────────┐
│  pierced (go/, Go 控制面 · 服务端镜像内)                                      │
│  REST+JWT · SQLite(clients/tunnels/certs/users/settings) · bcrypt · SPA 托管  │
│  拉起并监督 pierce-server，崩溃重启 · 维护期望配置                            │
│  unix socket NDJSON：apply / stats / ping / shutdown  ←→  stats 事件          │
└───────────────────────────────────────────────────────────────────────────────┘
                   │ unix:/<data_dir>/control.sock（NDJSON）
┌───────────────────────────────────────────────────────────────────────────────┐
│  pierce-server (rust/, Rust 数据面 · 服务端)                                  │
│  网关 :8443（嗅探 → SNI/ALPN/Host 路由 → 借 work 连接 → 搬字节）              │
│  port 隧道：各自独占 bind_port（不嗅探，accept 即 splice）                    │
│  隧道 :7000（control + Pool（就绪/空闲/复用三态）+ 统计）                     │
│  同端口隧道入口：ALPN pierce/1（已实现；无 default_cert 自动生成自签）        │
└───────────────────────────────────────────────────────────────────────────────┘
                 ▲ TCP :7000 出站（client 主动连）── 服务端/客户端是两个独立二进制、两个镜像、两个发布包
┌───────────────────────────────────────────────────────────────────────────────┐
│  pierce-client (rust/, 独立二进制 · 客户端程序)                               │
│  control + 预建 pool_target(32) 条 work 连接；单隧道 HELLO 带 tunnel          │
│  → 预拨 local（Ready 池，网关零帧直通）；多隧道收单向 ATTACH 才拨 local       │
└───────────────────────────────────────────────────────────────────────────────┘
```

| 组件 | 语言 | 监听 | 职责边界 |
|---|---|---|---|
| `pierced` | Go | `:8080` | 控制面。**不碰数据面字节**；只管配置、认证、持久化、进程生命周期 |
| `pierce-server` | Rust | `:8443`、`:7000`、unix socket | 数据面。**不碰持久化**；配置只来自 `apply` |
| `pierce-client` | Rust | 无（出站） | 绑定直连预拨本地 / 多隧道按 `ATTACH` 拨本地；本地 TOML 只是兜底（`CONFIG` 帧优先） |
| `pierce-console` | React/TS | — | 只消费 REST + SSE，产物放 `web/dist` 由 Go 托管 |

`pierced` 启动 `pierce-server --control unix:/<data_dir>/control.sock`，连上控制口后**立即下发一次 `apply`（完整配置）**，之后配置变更再下发 `apply`（契约 §0/§3）。配置的唯一真相在 SQLite，Rust 侧状态全在内存，重启后由 `apply` 重建。

**配置的唯一入口是控制台**（契约 §4）：`pierced.toml` 只留启动最小项（`listen`、`data_dir`、`rust_bin`、`web_dir`、首次启动的 `admin_*`）；运行参数（`gateway_listen`、`tunnel_listen`、池参数、`port_range`、`heartbeat_sec`）存在 SQLite 的 **`settings` 表**，在控制台「设置」里经 `GET/PUT /api/settings` 读写；`pierced.toml` 的同名字段只作为首启默认值（settings 表为空时采用）。改密码走 `POST /api/auth/password`（bcrypt，`users` 表）。
**热生效链路**：控制台保存 → `pierced` 校验并写 SQLite（`settings` / `tunnels` / `clients` / `certs`）→ 组装完整 `ServerConfig` → 控制口 `apply` → Rust 原子替换路由/证书/池快照（`pool_target` 变更重建池；端口/证书变更先开新后关旧，在途连接不断）；失败则保留旧配置并回报错误（`apply` 返回 `ok:false` 或 `port_errors`）。`apply` 下发 `pool_target`/`pool_low`/`pool_max`/`http_idle_per_tunnel`/`heartbeat_sec`/`port_range`/`certs`/`tunnels[].mode`（契约 §3）。

---

## 2. 四档隧道模式

| mode | 边缘做什么 | 内网侧 | 浏览器侧 | 适用 |
|---|---|---|---|---|
| `tcp` | 嗅探 SNI 后 **TLS 透传** | 自带证书的 HTTPS / 任意 TLS 协议 | 端到端 h2/h1/任意 | 内网服务自己有 TLS：最安全、最快、边缘零 CPU |
| `https`（**默认**） | 托管证书**终止 TLS**（ALPN 只宣告 `http/1.1`），随后**字节直通** | 明文 HTTP | h1.1 keep-alive（浏览器并行 6 连接） | 内网只有 HTTP、要对外 HTTPS：省 CPU、实现最简 |
| `http` | 终止 TLS + **解析 HTTP**（h2/h1 终止） | HTTP/1.1（复用池） | h2 / h1 | 需要 h2、path 路由、`X-Forwarded-*`、按请求统计 |
| `port`（端口直达） | **独占绑定一个公开端口** `bind_port`，accept 即搬字节（**不嗅探、不解析、不路由**） | 任意 TCP 端口（80/443/22/3306…） | 任意 | 只要「公网端口 → 内网端口」1:1 映射：SSH、数据库、RDP、裸 80/443 |

默认 `https`：绝大多数「内网跑了个 HTTP 服务」的场景只需要「对外 HTTPS + 一个域名」，此时解析 HTTP 是纯成本。要 h2 / XFF / path 路由再显式升到 `http`（§5 有取舍与选型表）。
前三档共用 `:8443` 一个端口（按 SNI/Host 路由）；`port` 档**不用** `:8443`，每隧道独占一个 `bind_port`（契约 §2）。

---

## 3. 数据路径时序（直连优先、零握手）

### 3.1 默认形态：单隧道 = 绑定直连，`mode=https`（终止 TLS + 零帧直通）

```
  浏览器             网关 server(:8443)                就绪池(web1)        client          本地服务
  │                    │                                  │                │               │
  │─ClientHello───────>│ sniff 0x16 → SNI=app.example.com │                │               │
  │                    │ 路由 web1(mode=https) → 托管证书  │                │               │
  │<─ServerHello───────│ ALPN 只宣告 http/1.1             │                │               │
  │─GET / HTTP/1.1────>│ 【不解析请求】取一条就绪连接 ───>│(READY：已拨好   │               │
  │                    │                                  │ local、已绑定)  │               │
  │                    │─原样字节（含已读首包）───────────>│───────────────>│               │
  │                    │<─响应字节─────────────────────────│<───────────────│               │
  │<─响应字节──────────│ 双向 splice；**零帧、零握手**     │                │               │
  │─GET /style.css────>│ 同一条连接（浏览器 keep-alive）   │                │               │
  │                    │ 浏览器连接关 → work 连接跟着关（不回池）            │               │
```

- 单隧道客户端 `HELLO` 里带 `tunnel`，`HELLO_OK` 后**立即 `dial local`**，成功即进「就绪池」；网关取用即 splice（契约 §1.2.A）。**整条数据路径上没有任何帧**——客户端只付启动时一次 `HELLO_OK`（已预热）。
- 一条浏览器连接 ↔ 一条 work 连接 ↔ 一条内网 TCP，1:1 绑到底；keep-alive 由浏览器↔内网端到端保持，边缘不参与。
- 统计只有字节与并发连接数，`requests` 记 0（契约 §2）。

### 3.2 多隧道：乐观 ATTACH（`mode=https` 同理，只多一个单向帧）

```
  │─GET / HTTP/1.1────>│ 取空闲池一条 → 写 ATTACH{web1,https} → **立刻**转发首包（不等确认）
  │                    │─ATTACH + 原样字节──────────────>│ 收 ATTACH → dial local（期间字节缓冲 ≤64KiB）
  │                    │<─响应字节─────────────────────────│ dial 成功 → flush → 双向裸字节
```

- 网关不等确认，省掉 1 RTT；客户端 dial 失败就关连接 → 网关见 EOF → `mode=http` 回 502 / 直通关浏览器连接（契约 §1.2.B）。

### 3.3 `mode=http`（L7，复用池）

```
  │─HEADERS(请求1)─────>│ 终止 h2 → 查 web1 复用池：空       │                │               │
  │                     │ 取就绪/空闲连接 →（多隧道时 ATTACH）→ h1 请求（补 XFF、去 hop-by-hop）
  │                     │<─HTTP/1.1 响应（流式）─────────────────────────│               │
  │<─HEADERS/DATA───────│ 响应结束且内网 keep-alive 未关 → 归还 web1 复用池 │               │
  │─HEADERS(请求2..30)─>│ 命中复用池 → 直接写裸字节（0 额外 RTT）           │               │
```

- h2 的 30 个并发请求**逐请求**借连接：先查该隧道复用池，再取就绪池（单隧道）/ 空闲池（多隧道），池空则 `NEED_WORK` 补（契约 §1.2.B/§2）。
- 复用池：`http_idle_per_tunnel` 32、空闲 60s 回收（契约 §1.2.C）。

### 3.4 `mode=tcp`（SNI 透传）

SNI 命中后不终止 TLS：取就绪/空闲连接（多隧道时先发单向 `ATTACH{tunnel,mode:"tcp"}`）→ 双向裸字节。浏览器侧 ALPN/h2/证书全由内网决定，边缘只搬字节。**不设空闲超时**（长连接由两端决定，契约 §2）。

### 3.5 `mode=port`（端口直达，独占 `bind_port`）

```
 公网客户端 ──TCP──► server:bind_port（该隧道独占）          就绪/空闲池        client          内网
                        │ accept 到连接（不嗅探 / 不解析 / 不路由）│                │               │
                        │ 取一条连接：单隧道=就绪池（零帧）；多隧道=空闲池 + 单向 ATTACH{mode:"port"} │
                        │──裸字节双向（splice，全系统最快路径）──>│───────────────>│ 127.0.0.1:22 │
```

- **不参与** `:8443` 的 SNI/Host 路由；`bind_port` 与 `gateway_listen` / `tunnel_listen` / 其它隧道端口冲突 → 该隧道 `bind_failed`，**其它隧道不受影响**（`apply` 的 `port_errors` 回报；该隧道统计 `online:false, error:"bind_failed: ..."`）。
- `bind_addr` 可指定监听地址（缺省 `0.0.0.0`）；`ServerConfig.port_range` 非空时 `bind_port` 必须落在范围内，否则 `port_errors` 回报 `port_not_allowed`。
- `apply` 热生效：新增/删除隧道或改 `bind_port` → 关旧监听、开新监听，**在途连接不断**（先绑新端口再关旧监听；新端口绑失败则保留旧监听并回报）。
- 统计：字节 + 并发连接数；`requests` 记 0；新增 `error` 字段承载绑定失败原因（正常为空串）。
- 这是最快的一条路径（零解析、零握手、纯 splice），对应 frp 的 `type=tcp`（§10）。

### 3.6 池（都只在服务端；内网 TCP 在客户端）

| 池 | 位置 | 参数 | 作用 |
|---|---|---|---|
| **就绪池**（绑定直连） | 服务端，per client（单隧道） | `pool_target` 32、`pool_low` 8、`pool_max` 128 | 已 `HELLO(tunnel)` + 已 `dial local`、未附着帧；网关直接取用 → **零帧 splice** |
| **空闲池**（多隧道） | 服务端，per client | 同上 | 未绑定隧道的 `role=work` 连接；取用后写单向下发 `ATTACH` |
| **隧道复用池**（仅 `mode=http`） | 服务端，per 隧道 | `http_idle_per_tunnel` 32、空闲 60s | 已附着且内网 keep-alive 有效；下个请求直接复用 |
| 内网 TCP | 客户端 | `dial local` 5s | 绑定直连**预拨**；多隧道按 `ATTACH` 现拨；HTTP/1.1 长连接被复用 |

> 四档模式都从**就绪池**（单隧道）或**空闲池**（多隧道）取连接；只有 `mode=http` 额外有**复用池**。`mode=port` 与 `https`/`tcp` 一样是 1:1 直通、不回池。

### 3.7 池大小 = 并发连接数（为什么是 32 / 8 / 128）

- **并发槽位数决定池大小**：HTTP/1.1 一个页面约 6 条并行连接（浏览器对同一源的上限），3 个页面 ≈ 18 并发；`pool_target` 32 覆盖 ~5 个页面同时加载。空闲低于 `pool_low` 8 就提前补（不等到请求），超出后 `NEED_WORK` 自动补到 `pool_max` 128。
- **一条 TCP 的吞吐有上限**：Mathis 公式 `吞吐 ≈ MSS / (RTT · √p)`。30 ms RTT + 1% 丢包、MSS 1460 B → 单流 ≈ 1.46 KB / (0.03 s × 0.1) ≈ 0.49 MB/s ≈ **4 Mbps**；16 条独立流可聚合到 **~60 Mbps**，且各自重传互不拖累。所以**即使只有一条物理线路，也要用多条 TCP 连接**——不是浪费连接，是用多流把带宽加满、把丢包影响局部化。
- 于是 pool 模式里「连接数」同时是并发槽位和吞吐单位：池小了并发排队、带宽也上不去；池大了只占 FD（空闲/就绪连接不预分配缓冲，32 条稳态 < 10 MiB/客户端，128 条 < 60 MiB，spec P5）。
- 与 `http_idle_per_tunnel` 32 同量级：复用池按隧道计（每隧道最多 32 条已附着 keep-alive 连接），单隧道 32 并发刚好一一对应。
- 验收口径：spec P9（3 页面 18 并发 + 1 大文件下载，页面劣化 ≤ 2×）与 P10（16 流吞吐 ≥ 8× 单流）。

---

## 4. 单端口网关：嗅探 → 路由 → 搬字节（契约 §2）

```
accept(:8443)   ← 只有 tcp/https/http 三档经过这里；mode=port 自己独占 bind_port，accept 即转发
  └─ 预读首字节（超时 5s）
       ├─ 0x16 → TLS：读完整 ClientHello record（≤16KiB+5B 头，最多凑 64KiB），取 SNI + ALPN
       │           ├─ ALPN 含 pierce/1 → 【隧道入口】TLS 之内跑 §1 帧协议（HELLO…），证书 default_cert 或自签
       │           └─ 否则按 SNI 路由：
       │                ├─ mode=tcp   → TLS 透传（端到端加密，证书在内网）
       │                ├─ mode=https → 托管证书终止（ALPN 只宣告 http/1.1）→ 裸字节直通
       │                └─ mode=http  → 终止（ALPN 宣告 h2、http/1.1）→ L7 解析转发
       │           └─ 未知 SNI → 有 default_cert 则终止后按 Host 路由，否则断开
       └─ 其它 → 明文 HTTP：读请求行 + Host 后路由
                  ├─ mode=http → L7 转发
                  └─ mode=https / mode=tcp → 裸字节直通（**已读的首包一并转发**）
                  └─ 都不匹配 → 明文 404
```

路由：
```
key = (host 归一化, path, mode)
host: 小写、去端口、去尾点；精确域名 → 通配 *.example.com（最长后缀优先）→ 同域名取最长 path_prefix（仅 mode=http）
过滤: enabled=true 且 client_id 对应客户端 online
```
- 通配只匹配左侧单标签（`*.example.com` 命中 `a.example.com`，不命中 `a.b.example.com`）——见 protocol.md §10.1 / §13 第 10 条。
- `path_prefix` 按路径段边界匹配（`/api` 不匹配 `/api2`）；`mode=https`/`tcp` 只有 SNI 路由，`path_prefix` 不生效（契约 §2）。
- 命中 `mode=https`/`http` 但无证书且无 `default_cert` → TLS 无法握手 → 断开；有 `default_cert` → 终止后按 Host 再路由，仍不匹配 → 404。
- 路由表是 `apply` 时重建的不可变快照（`ArcSwap`），热路径无锁。
- 明文入口直通模式必须**把已读的字节原样吐回**（读请求行时已经消费了首包），不能重新序列化。

---

## 5. 为什么边缘默认不解析 HTTP

### 5.1 网关三档（`tcp`/`https`/`http`）的代价对比

| 维度 | `tcp`（透传） | `https`（默认，终止+直通） | `http`（L7） |
|---|---|---|---|
| 边缘 CPU / 请求 | ~0（只看 SNI，之后 splice） | ~0（握手一次，之后 splice） | 头解析 + 改写 + 序列化 ≈ 10–20 µs（量级估算）；h2 再加 HPACK 与流控状态机；10 万 rps ≈ 1–2 核 |
| 每字节拷贝 | 0（splice） | 0（splice） | ≥2（读→解析→写） |
| 首字节延迟 | 最低（无读边界） | 低（终止 TLS 一次，之后透传） | 多一次「读满请求头再转发」的边界 + 一次 h1 重编码 |
| h2 到浏览器 | 端到端（内网支持就有） | ✗（只宣告 http/1.1，浏览器 6 并行连接） | ✓（内网只有 h1 也能享 h2 多路复用） |
| `X-Forwarded-*` | ✗（不能改字节） | ✗ | ✓ |
| `path_prefix` 路由 | ✗ | ✗ | ✓ |
| 按请求统计（`requests`/状态码） | ✗（`requests`=0） | ✗（`requests`=0） | ✓ |
| WebSocket / 任意协议 | 天然支持 | 天然支持（h1 Upgrade 透传） | 需 101 退化路径 |
| 证书归属 | 内网（边缘看不到明文，私钥不外流） | **边缘托管**（`certs[]`/`default_cert`，`apply` 热更新） | 边缘托管 |
| 内网改动 | 要能上 TLS | 明文 HTTP 即可 | 明文 HTTP 即可 |
| 实现复杂度 | 极低 | 低（TLS + 字节泵） | 高（h2/h1 解析、头改写、复用池、重试） |

第四档 `mode=port` 不走网关（独占 `bind_port`，零解析、零握手、纯 splice），代价天然最低，但只有 1:1 端口映射能力（§3.5）。

判断：**解析 HTTP 是功能换成本**。只要不需要 h2/XFF/path/请求级统计，`https` 模式在 CPU、延迟、拷贝、故障面四项上全面优于 `http`，而浏览器 6 条并行 h1 连接对常规站点（首屏 ~30 请求、HTTP/2 收益主要在 100+ 请求或高 RTT）已经够用。

### 5.2 `https` 模式的端到端 keep-alive 为什么不需要 L7 复用池

- 1:1 绑定：浏览器 TCP 连接 ↔ work 连接 ↔ 内网 TCP。浏览器开 6 条连接并 keep-alive，就是 6 条 work 连接各自复用；**复用粒度就是连接本身**，边缘不需要知道请求边界。
- 边缘不需要回答「响应在哪结束」：它只搬字节，连接何时关闭由两端决定（契约 §2：不设空闲超时）。
- 也不需要判断「内网连接还能不能复用」：连接还开着就复用，关了就对端关 → work 连接跟着关 → 客户端补池。没有「半关残留字节」这类状态要判断。
- 反过来看 `http` 模式为什么必须有复用池：h2 把 30 个请求塞进 1 条浏览器连接，边缘**必须**拆出每个请求、各借一条 work 连接；响应结束后这条连接能不能复用，只有解析了 HTTP 才知道（`Connection: close`、`Content-Length`/chunked 边界、内网半关、残留未读字节）。所以**复用池是 L7 终止的代价，不是优化**。
- 结论：`https` 模式下「keep-alive 复用」是零成本的副产品；`http` 模式用显式池 + 借还记账来买回同样的效果（契约 §1.2.C）。

### 5.3 选型表

| 内网服务现状 | 选 | 为什么 |
|---|---|---|
| 自己会配 TLS（自签/内网 CA/ACME） | `tcp` | 端到端加密、边缘零解析零 CPU、支持任意 TLS 协议（不只 HTTP） |
| 只有明文 HTTP，只要「对外 HTTPS + 一个域名」 | `https`（默认） | 托管证书 + 边缘终止，0 解析、可 splice；6 条并行 h1 够快 |
| 需要 h2、`path_prefix` 路由、`X-Forwarded-*`、按请求统计 | `http` | 只有 L7 能给这些 |
| 非 HTTP（SSH/MySQL/私有 TLS 协议） | `tcp`（走 8443 的 SNI 路由）或 `port`（独占端口） | `tcp` 复用单端口；`port` 是 1:1 端口映射、零嗅探最快 |
| 只要「公网端口 → 内网端口」1:1（SSH/RDP/数据库/裸 80/443） | `port` | 独占 `bind_port`，accept 即 splice，不嗅探不解析；对端不需要域名/证书 |
| 一台边缘后面混着多种 | 混用 | 路由按域名选 mode，同一端口共存 |

---

## 6. 数据面抽象：`open(tunnel) -> Conn`

整个数据面收敛成一个抽象：**怎么拿到一条通往某个隧道的字节连接**。四档模式、绑定直连/乐观附着的差别都在这个接口的实现里，上层（字节泵 / HTTP 转发）完全无感。

```rust
/// 每个隧道一个工厂；持有 client_id、mode、domains、path_prefix
trait ConnFactory {
    /// 借一条到 tunnel 的字节连接；Drop 时按策略归还或关闭
    async fn open(&self, tunnel: &TunnelId) -> Result<Conn, OpenError>;
}
```

`Conn` = `AsyncRead + AsyncWrite + 显式 release/close`（Drop 兜底），并带统计钩子（rx/tx 字节、并发计数）。

### 6.1 一个 Pool：三态（Ready / Idle / Reusable）

v1.1 起池收敛为**一个 `Pool` 结构**（spec O4），不再是「就绪池 + 空闲池 + 复用池」三套实现：同一份借还记账，三种状态。

```
 单隧道（绑定直连）  READY ──borrow（零帧）────────────────────────────► ACTIVE ──EOF/出错──► CLOSED
                                                                              ▲
 多隧道              IDLE ──borrow + 写 ATTACH（不等确认）─────────────┘    │ release()
                                                                              │
 仅 mode=http        ACTIVE ──响应结束 + 内网 keep-alive 有效──► REUSABLE ──borrow──► ACTIVE
                                                                              │
                     REUSABLE ──空闲 60s / 出错──► CLOSED  ◄── 关连接 ───────┘（release 直关）
 补池：Ready+Idle 低于 pool_low(8) → NEED_WORK；客户端自补（绑定直连补时重拨 local 后才入 Ready）
```

- **Ready（就绪）**：per client，仅绑定直连。已 `dial local`、未附着帧；`borrow()` 出队即记账，**直接 splice，零帧**；失败只在「首包尚未发出」时换下一条重试一次（契约 §1.2.A）。
- **Idle（空闲）**：per client，仅多隧道。未绑定隧道；`borrow()` 后写单向 `ATTACH{tunnel,mode}` 立刻转发首包（不等确认）。
- **Reusable（复用）**：per `mode=http` 隧道。`release()` 判断「响应完整结束 + 内网侧未关闭 + 无残留字节」→ 入池（`http_idle_per_tunnel` 32、空闲 60s、LIFO）；否则 `close()`。
- 补池：`pool_low` 8 触发 `NEED_WORK{count = pool_target - idle}`（去抖 ≤ 1 次/秒，`idle + inflight ≤ pool_max` 128）；客户端本地也保证 ≥ `pool_target`。
- `mode=https`/`tcp`/`port` 没有 `REUSABLE`：`release()` 直接关。
- 内存：**Ready/Idle 连接不预分配读写缓冲**；进入 `ACTIVE` 才按需分配 2×64 KiB 复用缓冲，关闭时归还 bytes 池（32 条池稳态 < 10 MiB/client；128 条 < 60 MiB，spec P5）。
- v1.1 起没有 mux 分支：`open()` 只有「借一条 work 连接」一种实现。

### 6.2 四档模式只是「怎么用这条 Conn」

| mode | 拿到 `Conn` 之后 | `release()` 策略 |
|---|---|---|
| `tcp` | `copy_bidirectional(browser, conn)`（Linux 优先 splice），不改字节 | 关 |
| `https` | 同上（浏览器侧先终止 TLS，内网侧明文） | 关 |
| `http` | 在这条 Conn 上写 HTTP/1.1 请求、读响应；串行复用多个请求 | 能复用则回池 |
| `port` | `copy_bidirectional(accept 到的连接, conn)`（Linux 优先 splice）；无 TLS 终止、无解析、无路由查表 | 关 |

`OpenError::{PoolEmpty, ConnectionReset, DialFailed, UnknownTunnel, TransportReset}` → 统一映射：`mode=http` 回 502/504，直通模式关浏览器连接；`pool=空` 时 `open()` 内部负责 `NEED_WORK` + 等连接（带超时）。重试策略只在 `open()` 里判一次（GET/HEAD 无体重试一次；绑定直连换下一条只限首包未发出）。

好处：池/补池/ATTACH（或零帧）/重试/统计只有一份实现；模式差异集中在两处——**谁写字节**（字节泵 vs HTTP 转发器）与**释放时能不能回池**。也给后续路线图留了插槽：QUIC 传输、P2P 直连都只是再实现一个 `ConnFactory`。

---

## 7. 为什么不做 mux（v1.1 已删除）

v1.0 曾保留 `transport="mux"` 作为可选档（一条 work 连接上多路复用，帧 0x10–0x13）；v1.1 直接删掉了实现与 `transport` / `stream_window` 字段，帧号保留不用（契约 §1.3）。理由（契约 §1.4 五条，展开）：

1. **跨连接队头阻塞**：mux 把整页 30 个请求塞进一条 TCP，丢包后整条连接窗口收缩 + 重传，30 个请求一起等（TCP 没有流优先级）。pool 每条请求连接独立 TCP，丢包只影响 1 条，内核按连接公平排队。TTFB 的长尾由「最慢那次重传」决定。
2. **公平性 / 大文件饿死**：mux 所有流共享一个发送队列与 TCP 发送缓冲，大文件占满缓冲与窗口后小请求只能排队（要避免饿死必须自研加权调度）。pool 大文件与小请求天然在不同 TCP 上，内核自己公平。
3. **零拷贝**：mux 两端都要用户态分帧（读→拆帧→写），`splice` 用不上，每字节 ≥2 次拷贝 + 帧头解析。pool 附着后是裸字节，可直接 `splice(2)`——这是 v1.1 的硬要求（P11）。
4. **预热 + keep-alive 复用**：mux 流虽 0 RTT 建立，但内网侧每次 `OPEN` 仍要客户端 `dial local`（除非另建内网连接池），且网关必须解析帧才知道请求边界。pool 预建 32 条（`pool_target`），`mode=http` 的 Reusable 命中时既不发 `ATTACH` 也不重拨内网 → **0 额外 RTT**；`mode=https` 更是连接级端到端复用（§5.2）。
5. **单连接故障半径**：mux 一条会话死 → 该会话所有在飞请求一起 502，还要处理 `GOAWAY` 重排与半关闭残留。pool 一条连接死只影响一个请求（GET/HEAD 无体可重试一次），其余无感。

### 当时考虑过的 mux 场景，现在怎么解决

| 场景 | 当时的理由 | v1.1 的替代 |
|---|---|---|
| 海量小客户端（FD / NAT 表项吃不住） | 1000 客户端 × 32 = 32000 条常驻 TCP 太多；mux 下 `pool_target` 是会话数 | 按客户端下调 `pool_target`/`pool_max`（`apply` 热生效）；真要一条连接多流，走路线图的 **QUIC 传输**（原生多流、无 TCP 队头阻塞） |
| 连接数 / FD 受限（`ulimit -n`、云 LB 配额） | mux 一条连接顶多条 | 同上：调小池 + 只对少数客户端开大池；必要时把 `mode=https` 的服务合并到同一隧道 |
| 高 RTT + 突发并发（补池要 1 RTT） | mux 在已有会话上 `OPEN` 是 0 RTT | 池预热（32 条）+ `pool_low` 8 提前补 + h2 `MAX_CONCURRENT_STREAMS` 压并发；补池与转发并行 |
| 内网侧本身是短连接 | 复用池收益低 | 预拨 local 的 Ready 池在 `mode=https`/`tcp` 下仍是连接级复用；短连接场景影响有限 |

一句话：**mux 换来的「一条连接多条流」在 TCP 上是有代价的**（队头阻塞、饿死、无法 splice），而我们的主场景是「网页打开快 + 1:1 端口映射」；真要无队头阻塞的多流，正确做法是换传输层（QUIC），不是在 TCP 上自造多路复用。

## 8. 快路径清单（对齐契约 §2 快路径硬要求 / spec §7.1）

「用尽一切办法加快传输速度」——按层拆开，每条都能验收：

| 层 | 手段 | 做法 / 验收 |
|---|---|---|
| 协议 | **零握手** | 绑定直连 = Ready 取一条直接 splice（**0 帧**）；多隧道 = 单向 `ATTACH` 后**不等确认**立即转发首包；控制面不参与数据面（P2 实测 0 额外 RTT）；同端口隧道入口 `pierce/1` 已实现（一个端口即可接入） |
| 端口直达 | **最短路径** | `mode=port`：独占 `bind_port`，accept → 取池连接 → splice；**无嗅探、无 TLS 终止、无路由查表**（P11 与裸 TCP 转发差距 ≤ 5%） |
| 拷贝 | **零拷贝（v1.1 硬要求）** | Linux 双向 `splice(2)`（网关：浏览器 socket ↔ work 连接；客户端：work 连接 ↔ local socket），不经用户态缓冲；非 Linux 用 `copy_buf` + 64 KiB 复用缓冲（P4；`mode=port` 与裸转发差距 ≤ 5%，P11） |
| 内核 | **socket 调优** | `TCP_NODELAY` 全开；`TCP_QUICKACK`（ACK 不被延迟合并，避免慢启动与响应确认被拖）；listen `backlog ≥ 4096`；`SO_REUSEPORT` 每核一个 accept loop（无跨核锁）；**不写死 `SO_SNDBUF`/`SO_RCVBUF`**（交给内核自动调优）；建议部署侧开 BBR |
| TLS | **TLS 1.3 + 会话复用** | `ServerSessionMemoryCache` + session tickets；证书按 SNI 预建 `CertifiedKey`（热更新原子替换）；`mode=https` 只宣告 `http/1.1`；kTLS 让加密连接也能零拷贝（路线图） |
| 调度 | **热路径不加锁** | tokio 多线程 runtime；每 work 连接一对读写 task、归属单一（pool 模式无分帧锁）；统计原子计数不拿锁，2s 汇总；空闲/就绪连接**不预分配读写缓冲**（进入 ACTIVE 才分配 2×64 KiB，spec §10.17） |
| 建连 | **池预热 + 主动补池** | 客户端启动即建满 `pool_target` 32；单隧道时逐条**预拨 local**（Ready 态，省掉内网拨号在关键路径上）；补池与转发并行；`pool_low` 8 触发 `NEED_WORK{count = pool_target - idle}`（去抖 ≤ 1 次/秒，`idle+inflight ≤ pool_max` 128） |
| 并发 | **池大小 = 并发连接数** | 一个页面（h1.1）约 6 条连接 → 32 条覆盖 ~5 个页面；单 TCP 吞吐受 cwnd/RTT 与丢包限制（Mathis），多连接聚合带宽（P9/P10）；h2 `MAX_CONCURRENT_STREAMS` 建议宣告 `pool_target` |
| 复用 | **按隧道附着复用池（仅 `mode=http`）** | `http_idle_per_tunnel` 32、空闲 60s、LIFO；`https`/`tcp` 靠连接级端到端复用（零池无解析） |
| 流式 | **不整包缓冲** | 请求/响应都边收边发；h2 DATA ↔ 裸字节逐块转；`101` 后该连接退化为裸字节 |
| 头处理 | 仅 `mode=http` 做 | HPACK 交给 hyper；隧道侧发 h1 简单头（不重建 h2），头集合复用 |
| 可选 | 压缩 / 其他传输 | `mode=http` 可加 gzip/brotli（文本省 ~70% 字节）；`transport=quic`（UDP 可用时，路线图） |
| 避免 | frp 的坑 | 池默认不是 1 条；不做全局单 TCP 多路复用；不开每连接限速包装层；不在数据路径解析 HTTP（默认） |

验收口径：spec §7 的 P1–P10（TTFB、零握手、复用、吞吐、内存、CPU、页面加载、热生效、多页面并发、16 流聚合）。

---

## 9. 失败与降级

| 场景 | 检测 | 行为 | 浏览器可见 |
|---|---|---|---|
| 客户端离线 | control 断（EOF / 心跳超时 / `GOAWAY`） | **立刻**摘除该 client 的全部 work 连接（空闲池 + 复用池）与路由，`online=false`（契约 §1.2.B） | 502 |
| work 连接中断 | 读/写错误 | 只影响该连接上的那**一个**请求（GET/HEAD 无体重试一次；绑定直连且首包未发则换下一条）；连接作废，客户端补池 | 单请求 502，其余无感 |
| 池借空（并发 > `pool_target`） | 就绪/空闲池空 | 发 `NEED_WORK{count}`，等客户端补连接（约 1 RTT + 绑定直连要重拨 local）后取用；到 `pool_max` 仍不足则排队等复用池归还 | 延迟上升，不丢请求 |
| 乐观附着 dial 失败（多隧道） | 客户端 `dial local` 失败/超时 5s 或未知 tunnel → **关闭该 work 连接**（无 `ATTACH_ERR`） | 网关见 EOF：`mode=http` 回 502（`dial_errors`+1，GET/HEAD 无体可换一条重试一次）；直通模式关浏览器连接；补池 | 502 或连接关闭 |
| 客户端首包缓冲溢出（多隧道） | dial 完成前到达字节 > 64 KiB | 该连接按失败处理（客户端关闭）→ 同上一行 | 502 或连接关闭 |
| 绑定直连取到的连接已死 | 对端已关 / 写错（就绪池里的连接已被内网侧关闭） | 丢弃该连接，取就绪池下一条**重试一次**（仅首包尚未发出）；无可用 → 关浏览器连接；客户端补池 | 自动成功或连接关闭 |
| 复用池连接已死（内网关了） | 写失败 / 读 EOF | 幂等无体重试一次（换一条）；非幂等 502；该连接出池 | 502 或自动成功 |
| `mode=port` 绑定失败 | `bind()` 失败（端口占用 / 无权限 <1024 / 非法端口 / 不在 `port_range`） | `apply` 仍返回 `ok:true`，在 `port_errors{name: "bind_failed: …" \| "port_not_allowed"}` 回报；该隧道 `online:false, error:…`；**其它隧道不受影响** | 该端口连不上，其它端口照常 |
| `apply` 改 `bind_port` / 增删 port 隧道 | `apply` 成功 | 先绑新端口再关旧监听（新端口失败则保留旧监听并回报 `port_errors`）；**在途连接不断** | 无感 |
| 证书缺失 | `mode=https`/`http` 无匹配证书且无 `default_cert` | TLS 握手无法进行 → 断开（契约 §2） | 连接重置 |
| 未知 SNI | 无 SNI 或查不到 | 有 `default_cert` → 终止后按 Host 再路由；仍不匹配 → 404（TLS 侧断开） | 断开 / 404 |
| 明文 Host 不匹配 | 路由查空 | 明文 404 | 404 |
| 上游响应头超时（仅 `http`） | 60s 无响应头（spec §10.5） | 关连接、回 504 | 504 |
| 浏览器连接关闭（`https`/`tcp`） | EOF | 关 work 连接（不回池），客户端补池 | 正常 |
| 客户端反复认证失败 | `HELLO_ERR` | 退避重试 1s→30s（契约 §1.2.B），日志限速；不计 online | — |
| `apply` 校验失败 | 控制口 `ok:false` | 旧配置继续生效，API 报错 | 无感 |
| `apply` 改 `pool_target` / `pool_max` | `apply` 成功 | 重建池（在途 work 连接全断），路由快照原子替换 | 瞬时 502 |
| 配置热更新（域名/证书/端口/mode） | `apply` 成功 | 原子替换路由与证书表；端口变化先绑新监听再关旧监听（失败回滚保旧） | 无感 |
| `pierce-server` 崩溃 | `pierced` waitpid | 拉起 + 重放 `apply`；期间网关不可用 | 连接失败 |
| 降级：`http` 模式 ALPN 无 h2 | 协商只有 `http/1.1` | 走 h1 路径，其余不变 | 正常 |
| 降级：`https` 模式浏览器只认 h2 | 浏览器最终仍会发 h1（ALPN 只给 http/1.1） | 无需处理 | 正常 |

---

## 10. 与 frp 的差异表

| 维度 | frp | Pierce | 为什么 |
|---|---|---|---|
| 端口模型 | 每域名/每协议一堆端口，或用 bind port 上的 golib mux 复用（`server/service.go:259-386`） | **单端口** `:8443` 嗅探 + 路由；同端口 `ALPN pierce/1` 兼作隧道入口（v1.1 已实现，无 `default_cert` 自动生成自签）；`mode=port` 另按隧道独占 `bind_port` | 用户要求「一个公开端口」；云安全组只开一个口；端口映射类需求用 `port` 兜底 |
| 端口映射（frp `type=tcp`） | `TCPProxy.Run` 用 `TCPPortManager.Acquire` 独占 `RemotePort` + `net.Listen`（`server/proxy/tcp.go:49-88`），accept 后每次 `GetWorkConnFromPool`（`server/proxy/proxy.go:307-340`） | `mode=port`：同样独占 `bind_port`（`bind_addr` 可指定地址），accept 即从预热池取连接 splice；端口冲突只影响本隧道并进 `port_errors` | 1:1 映射保留；连接来自预热池（零握手），不是每次控制面往返 |
| HTTPS 处理 | 只做 SNI 透传，不终止（`pkg/util/vhost/https.go:38-50`），看不到请求 | 四档：`port` 独占端口 / `tcp` 透传 / `https`（默认）终止后直通 / `http` L7 转发 | 默认不解析 HTTP（§5）；要 h2/XFF 再升档 |
| 证书管理 | 无（内网自带） | `certs[]` + `default_cert` 托管，`apply` 热生效 | 控制台一处管；`tcp` 模式仍可把证书留在内网 |
| 传输模式 | 只有 `tcpMux` 开关，默认开 = 全部多路复用 | **只有 pool**（用了就补的连接池，1:1 裸转发）；v1.1 删掉 mux，`transport`/`stream_window` 字段删除，帧 0x10–0x13 保留不用 | §7：队头阻塞、公平性、零拷贝、预热复用、故障半径 |
| work 连接池 | 消耗式，默认 1（最大 5），用完补货（`server/control.go:451-473`） | 同样用了就补，但 `pool_target` 32 / `pool_low` 8 / `pool_max` 128，`NEED_WORK` 主动补 | 冷路径不再由请求触发 |
| 建立一条转发连接 | 池空 → 控制面往返 + 新建连接 + 2 条消息 + 客户端拨内网 | 绑定直连：就绪池取一条**零帧直通**（内网已预拨）；多隧道：单向 `ATTACH` **不等确认**即转发；复用池命中 0 RTT | 首请求快 |
| 多路复用 | yamux over 单条 TCP，默认开（`client/connector.go:122-152`） | **不做多路复用**（v1.1 删除 mux）；并发靠多条连接 + 预热池 | 消除队头阻塞、可 splice；要多流就换 QUIC |
| 流控 | yamux 每流窗口，初始 512 KiB / 上限 6 MiB | 内核 TCP 流控（无应用层窗口、无 `WINDOW` 帧） | 大响应不等窗口爬升 |
| h2 | 明文 h2c 开了但浏览器不用；HTTPS 透传看不到请求 | 仅 `mode=http` 在边缘终止 h2，逐请求借连接 | 「网页打开快」的核心；不需要时不做（§5） |
| HTTP 复用 | 靠 `http.Transport` 空闲池（60s / 64 per host），键 = route+endpoint | 仅 `mode=http` 有显式附着复用池（32/60s，LIFO）；`https`/`tcp` 靠连接级端到端复用 | 复用池是 L7 终止的代价（§5.2） |
| 控制面 | 无独立控制面，frps 自带 dashboard | Go `pierced`（REST+JWT+SQLite+SSE）+ unix socket 下发 `apply` | 控制面与数据面解耦 |
| 认证 | `md5(token+ts)`，可选 OIDC | `HELLO.token` 比对（契约 §1.1），常量时间比较 | 简化；隧道侧 TLS 非必需（契约未要求），安全边界由 `mode=tcp` 端到端 TLS 或 `pierce/1` 入口 TLS 提供 |
| 加密 | 可选 AEAD + 可选 TLS，默认全关 | 浏览器侧强制 HTTPS（`tcp` 端到端）；隧道侧不强制 TLS（契约 §1），`HELLO.token` 明文属 v1 已知取舍 | 少一层用户态加密；要机密性就用 `pierce/1` 入口或 `mode=tcp` |
| 实现语言 | Go 单二进制 | Rust 数据面 + Go 控制面 + React 控制台 | 见下 |

### 为什么 Go / Rust / React 这么分

- **Rust 数据面（`pierce-server` / `pierce-client`）**：每连接热路径，要无 GC 抖动、可预测尾延迟；要精确控制缓冲复用、`TCP_NODELAY`、`splice` 零拷贝与（`http` 模式的）h2 终止；`rustls` + `hyper` 同时给出 TLS 会话复用与 h2。默认 `https` 模式下热路径就是「TLS 收字节 → splice → 写」，Rust 能把它压到接近内核拷贝的上限。服务端与客户端是两个独立二进制 `pierce-server` / `pierce-client`（契约 §0，参考 frps/frpc），共用同一个 lib 的帧编解码与池实现。
- **Go 控制面（`pierced`）**：CRUD + JWT + SQLite + SSE + 子进程监督 + 静态托管，典型 IO/业务型服务，生态成熟、开发快；2s 一次 stats 汇聚不需要极致性能。分进程的收益：控制面重启不影响在途流量，数据面崩溃可被拉起并重放 `apply`。
- **React 控制台**：只做展示（SSE 每 2s 推 `Overview`）与表单；Vite 产物由 Go 静态托管，同源免 CORS。
- **边界**：Go↔Rust 只走 `docs/contracts.md` §3 的 NDJSON 控制口；数据面任何路径都不回调 Go。

---

## 11. 关键决策（ADR，与 spec §6 对齐）

| # | 决策 | 理由 |
|---|---|---|
| D1 | 数据面只有 `pool`（用了就补的连接池）；**v1.1 删除 mux** | 无跨连接队头阻塞、大文件不饿死页面请求、1:1 可 `splice` 零拷贝；frp 的 `poolCount` 只在 `tcpMux=false` 生效（`client/connector.go:141-149`）（§7） |
| D2 | **边缘默认不解析 HTTP** | 省掉 h2↔h1.1 转换与 hop-by-hop/chunked/Upgrade 的实现与 bug 面；CPU、延迟都更低（§5） |
| D3 | 三档模式 `tcp`/`https`/`http`，默认 `https` | 证书归属与功能按需选择：内网有证书→透传；内网只有 HTTP→终止直通；要 h2/path/XFF→L7（§2） |
| D4 | Rust 数据面 + Go 控制面 + React 控制台 | 转发热点给 Rust（tokio 多线程、零拷贝）；管理面给 Go（生态与开发效率）；控制台独立构建、由 Go 托管（§10） |
| D5 | 单端口兼作隧道入口（TLS ALPN `pierce/1`，**v1.1 已实现**） | 防火墙只开一个口；与浏览器 ALPN 分流，不影响正常 HTTPS；`default_cert` 缺省时启动自动生成自签，client `tls = true` / `ca_file`（protocol.md §6） |
| D6 | 控制面与数据面用 unix socket NDJSON 解耦 | Go 不碰字节；Rust 不碰持久化；两侧可独立重启（§1） |
| D7 | **直连优先，零握手**：单隧道客户端 = 绑定直连（work 连接预拨内网、网关直接 splice、零帧）；多隧道 = 乐观 `ATTACH`（不等确认就转发首包）；删除 `ATTACH_OK`/`ATTACH_ERR` | 每新建浏览器连接省 1 个 RTT；单客户端单服务时整个系统退化成一个端口转发器（§3.1、protocol.md §2–§3） |
| D8 | **`mode=port` 端口直达**：服务端独占绑定 `bind_port`，accept 即借 work 连接搬字节，不嗅探不解析；支持 1:1 映射任意内网端口（80/443/22/3306） | 端口映射类需求不该被迫走网关路由；这是最快路径，也是 frp `tcp` 类型的等价物（§3.5、§10） |
| D9 | 池默认值 32 / 8 / 128 | 池大小 = 并发连接数（32 覆盖 ~5 个页面），同时也是吞吐聚合单位（Mathis：单流受 cwnd/RTT/丢包限制，多流才吃满线路）（§3.7） |

---

## 12. 更优雅的备选与路线图

| 方向 | 收益 | 代价 / 风险 | 判断 |
|---|---|---|---|
| **QUIC（quinn）传输** | 原生多流（每流独立流控，无跨流 TCP 队头阻塞）、0-RTT 重连（session ticket）、连接迁移（换网不断）、丢包恢复不受其他流影响——**这是 mux 被删后唯一值得的多流方案** | 国内运营商/企业网对 UDP 普遍限速或丢包（QoS 到 10–100 kbps 甚至直接丢弃）；用户态 crypto 比内核 TCP 更吃 CPU；NAT 映射超时 | 路线图：`transport="quic"` 可选，默认关；只在「跨公网 + UDP 可达」时启用，并加 UDP 可达性探测后再自动建议 |
| **边缘 HTTP/3** | 浏览器侧 h3：首字节少 1 RTT（0-RTT 恢复）、弱网/移动网络切换更平滑；与 QUIC 传输共用一套 quinn 依赖 | 同一端口要同时监听 UDP/443 与 TCP/443，防火墙放行不确定；收益集中在弱网；实现要再维护一套 h3 服务端 | 排在 QUIC 传输之后；`mode=http` 才需要 |
| **ACME 自动证书** | 证书运维归零（自动签发 + 续期），`certs[]` 不再手填 PEM | HTTP-01 要 :80 可达；TLS-ALPN-01 与同端口 `pierce/1` 入口的 ALPN 选择会打架（要定优先级与回退） | **v1.1 高价值项**；先做 TLS-ALPN-01 + 手动上传共存 |
| **io_uring / 零拷贝** | 去掉 syscall 与缓冲拷贝开销：multishot accept + provided buffers；`send_zc`（内核 6.x） | 内核版本依赖、调试复杂、可移植性差 | **先量后改**：v1 用 `splice` 已到「无用户态拷贝」，只有压测证明 syscall 是瓶颈才上 |
| **P2P 打洞（类 frp xtcp/nathole）** | 两端直连，边缘只做信令，省中转带宽与一跳延迟；大文件/视频收益明显 | NAT 类型多样、成功率与运维复杂度高；与「单端口网关」定位是旁路关系；客户端要暴露监听端口 | **v2 选项**；`ConnFactory` 抽象已留插槽（再实现一个「直连」工厂即可） |
| **连接池自适应** | 按并发水位动态调 `pool_target`（低峰收缩、高峰扩） | 需要稳定的并发观测，容易震荡 | 先做固定参数 + `NEED_WORK` 主动补；有数据后再谈自适应 |

排序：`ACME` → `QUIC 传输（含 UDP 探测）` → `边缘 HTTP/3` → `P2P 打洞`；`io_uring`、`连接池自适应` 为「有证据才做」。mux 已从设计里删除（§7），不再回到路线图。
