# Pierce 设计（v2.2.0）

**一个公开端口跑网关**：公网（`80` / `443`）按 **Host / SNI** 把流量路由到内网多个服务，客户端单独从一个入口（`5000`）出站接入，网页打开要快。

> **文档边界**：字段、帧、payload、REST 形状、配置键与默认值以 **`docs/contracts.md`** 为唯一真相；时序/状态机/超时/错误码以 **`docs/protocol.md`** 为准；性能指标（P1–P11）与验收口径见 **`docs/archive/spec.md`**；frp 对照与「抄 / 不抄」审计见 **`docs/archive/frp-analysis.md`**；某次运行的验收证据见 `docs/e2e.md`（归档）。本文只讲**为什么这么设计、边界怎么划、怎么验收**，不重复字段表。

三条主线：

1. **Server 端只做「嗅探 → 路由 → 搬字节」**，默认不解析 HTTP（§5）。
2. **数据面只有 pool**：一条 work 连接只承载一条连接，用了就补；mux 已删除（§4.8）。
3. **入口按角色分家**：一条地址只服务一种对端，客户端入口与公网入口互斥（§3.1）。

---

## 1. 需求

### 1.1 需求清单

| 编号 | 需求（大白话） | 可验收口径 |
|---|---|---|
| R1 | **单端口网关**：公网只暴露入口端口，一个端口上按域名把请求分给不同内网服务，内网服务不用各自占端口 | 同一 public 入口、同一份证书体系下，两个域名分别落到两个内网站点（两个 `curl` 各自拿到自己的页面） |
| R2 | **两类入口互斥**：客户端入口只收 Pierce 客户端，公网入口只收浏览器/公网；控制台端口独立 | 在 `5000` 上发普通 HTTPS 握手 → 直接断开；在 `80/443` 上声明 ALPN `pierce/1` → 直接断开；`5000` + `80/443` + 控制台三者同址 → 配置校验直接报错 |
| R3 | **四档隧道**：`port`（独占端口 1:1）/ `tcp`（TLS 透传）/ `https`（终止后直通，**默认**）/ `http`（L7 转发），按「要不要解析 HTTP」付费 | 四档各有一条端到端用例通过（`docs/e2e.md`） |
| R4 | **网页打开快**：新连接零额外握手、直通路径零拷贝、连接池预热、多流聚合带宽、内核调优 | spec P1–P11 全部有实测值；P2「0 额外 RTT」、P4「单连接 ≥500 MB/s」必须达成 |
| R5 | **UDP 隧道**：`mode=port` 支持 `proto=udp`，把公网 UDP 端口 1:1 映射到内网 UDP 服务（DNS、QUIC、游戏、syslog 等） | 公网 `dig @<edge> -p <bind_port>` 拿到正确应答，且应答源地址 = 原请求目标地址；同一 peer 连续查询复用同一条会话 |
| R6 | **Unix socket 目标**：隧道的 `local` 除 `host:port` 外还能指向本机 Unix socket | `local=unix:/run/app.sock`（或绝对路径 / `./x.sock` / `*.sock`）时，公网请求能打通该 socket；相对路径按配置文件目录解析 |
| R7 | **自包含部署**：解压到任意目录就能跑，路径不跳出包、不依赖工作目录、不写死绝对路径 | 在任意目录解压后直接 `./pierced`，配置/数据/静态产物/`pierce-server` 都在包内找到；`cd /tmp && /opt/pierce/pierced` 结果一致 |
| R8 | **热生效**：改隧道/客户端/证书/入口地址/池参数不重启进程，在途连接不断 | 控制台保存后 ≤1 s 生效（spec P8）；改 `bind_port` 成功时旧连接不被掐断；失败时旧监听保留 |
| R9 | **配置唯一真相**：运行参数只存在 SQLite `settings` 表，`pierced.toml` 只留启动最小项 | 手改 `pierced.toml` 的运行字段不影响已初始化的实例；控制台 `PUT /api/settings` 立即生效 |
| R10 | **自动更新**：服务端按 `manifest.json` 自更新并可回滚；控制台可主动下发客户端更新，客户端自检兜底 | 服务端假清单演练 `state=updated`；客户端下发后 `update.state` 走 `requested → updating → updated`；失败回滚 `rolled_back` |
| R11 | **首次启动自动生成配置**：不给 `--config` 也能起，生成带中文注释的默认配置，**永不覆盖已有文件** | 首次启动生成 `pierced.toml`（0600）并打日志；二次启动文件 sha256 不变 |
| R12 | **可观测**：入口按角色报状态、端口绑定失败只影响本隧道、按隧道/客户端出统计、2 s SSE 推流 | `StatsSnapshot.entry[]` 带 `role`/`listening`/`error`；`port_errors` 逐隧道回报；控制台概览/隧道/客户端三页有数 |
| R13 | **控制台可用**：静态资源缺失返 404（不把 HTML 当 JS）、`index.html` 不缓存、启动白屏能自愈 | `/assets/不存在.js` → 404 且非 `text/html`；`/` 与 SPA 回落 `no-cache`；首屏加载失败自动重试一次后给提示面板 |
| R14 | **安全**：控制面 JWT + bcrypt，隧道靠 token，TLS 证书可托管在Server 端也可留在内网 | 未授权 `401`；`mode=tcp` 时私钥不出内网；`/api/health` 免鉴权、其余 `/api/*` 需 Bearer |

### 1.2 非目标（当前明确不做）

- **mux / 应用层多路复用**（一条 TCP 跑多流）：已删除，理由见 §4.8。
- **HTTP/3 / QUIC 隧道传输**：见 §10 的判断——不作为「稳定链路高吞吐」的方案。
- **P2P 打洞、ACME 自动签证书、多租户计费、插件体系**：v1 非目标，留在 §10 路线图。

---

## 2. 架构（三层）

```
┌───────────────────────────────────────────────────────────────────────────────┐
│  pierce-console (web/, React + Vite + TS)                                     │
│  REST /api + SSE /api/events(2s)  →  只做展示与表单，无业务逻辑               │
└───────────────────────────────────────────────────────────────────────────────┘
              │ HTTP :8080（同源，静态产物由 pierced 托管）
┌───────────────────────────────────────────────────────────────────────────────┐
│  pierced (go/, Go 控制面 · 服务端镜像内)                                      │
│  REST+JWT · SQLite(clients/tunnels/certs/users/settings) · bcrypt · SPA 托管  │
│  拉起并监督 pierce-server，崩溃重启 · 维护期望配置 · 自动更新（manifest）     │
│  unix socket NDJSON：apply / stats / ping / shutdown  ←→  stats 事件          │
└───────────────────────────────────────────────────────────────────────────────┘
                 │ unix:/<data_dir>/control.sock（NDJSON）
┌───────────────────────────────────────────────────────────────────────────────┐
│  pierce-server (rust/, Rust 数据面 · 服务端)                                  │
│  公网入口 public_listen（:80 / :443）：SNI/Host 路由 → 借 work 连接 → 搬字节   │
│  客户端入口 tunnel_listen（:5000）：只收 pierce 客户端（0x01 / TLS pierce/1）  │
│  mode=port 隧道：各自独占 bind_port（TCP 或 UDP，不嗅探，accept 即走）         │
│  Pool（就绪/空闲/复用三态）+ 统计                                              │
└───────────────────────────────────────────────────────────────────────────────┘
                 ▲ 出站连 tunnel_listen（client 主动连）── 服务端/客户端是两个独立二进制、两个镜像、两个发布包
┌───────────────────────────────────────────────────────────────────────────────┐
│  pierce-client (rust/, 独立二进制 · 客户端程序)                               │
│  control + 预建 pool_target(32) 条 work 连接；单隧道 HELLO 带 tunnel          │
│  → 预拨 local（Ready 池，网关零帧直通）；多隧道收单向 ATTACH 才拨 local       │
│  本地 WebUI :8081（主配置入口，无配置文件也能起）                              │
└───────────────────────────────────────────────────────────────────────────────┘
```

| 组件 | 语言 | 监听 | 职责边界 |
|---|---|---|---|
| `pierced` | Go | 控制台/API `:8080` | 控制面。**不碰数据面字节**；只管配置、认证、持久化、进程生命周期、自动更新 |
| `pierce-server` | Rust | `tunnel_listen` `:5000`、`public_listen` `:80/:443`、控制口 unix socket、`mode=port` 的 `bind_port` | 数据面。**不碰持久化**；配置只来自 `apply` |
| `pierce-client` | Rust | 本地 WebUI `:8081`（可改） | 出站：绑定直连预拨本地 / 多隧道按 `ATTACH` 拨本地；本地 TOML 只是兜底（`CONFIG` 帧优先） |
| `pierce-console` | React/TS | — | 只消费 REST + SSE，产物放 `web/dist` 由 Go 托管 |

### 2.1 配置真相与控制口

- `pierced` 启动 `pierce-server --control unix:/<data_dir>/control.sock`，连上控制口后**立即下发一次 `apply`（完整配置）**，之后配置变更再下发 `apply`（契约 §0 / §3）。配置的唯一真相在 SQLite，Rust 侧状态全在内存，重启后由 `apply` 重建。
- **配置的唯一入口是控制台**：`pierced.toml` 只留启动最小项（`listen`、`data_dir`、`rust_bin`、`web_dir`、首次启动的 `admin_*`、`update_*`）；运行参数（`tunnel_listen`、`public_listen`、池参数、`port_range`、`heartbeat_sec`）存在 SQLite 的 **`settings` 表**，在控制台「设置」里经 `GET/PUT /api/settings` 读写；TOML 里的同名字段只作为首启默认值（settings 表为空时采用）。
- **热生效链路**：控制台保存 → `pierced` 校验并写 SQLite → 组装完整 `ServerConfig` → 控制口 `apply` → Rust 原子替换路由/证书/入口监听/池快照（`pool_target` 变更重建池；入口与端口变更**先开新后关旧**）；失败则保留旧配置并回报错误（`apply` 返回 `ok:false` 或 `port_errors`）。
- **控制口是唯一 Go↔Rust 通道**：NDJSON 的 `apply` / `stats` / `ping` / `shutdown`；数据面任何路径都不回调 Go。收益是控制面重启不影响在途流量，数据面崩溃可被拉起并重放 `apply`。

### 2.2 路径自包含（R7）

部署形态决定路径规则：解压到任意目录、从任意 `cwd` 启动都要能跑。因此**所有默认路径都锚定「二进制所在目录」或「配置文件所在目录」，绝不使用当前工作目录**。

| 位置 | 规则 | 默认 |
|---|---|---|
| `pierced --config` | 相对路径按 **`pierced` 可执行文件目录**解析（先解符号链接） | `<exeDir>/pierced.toml` |
| `pierced` 的 `data_dir` / `web_dir` / `rust_bin` | 相对路径按 **配置文件所在目录**解析 | `./data`、`./web`、`./pierce-server` |
| `rust_bin` 绝对路径失效时 | 回退到 `pierced` 目录下的同名文件（只探这一个目录），仍找不到则报错并同时给出配置值与尝试路径 | — |
| `pierce-client --config` | 相对路径按**客户端可执行文件目录**解析 | `<exeDir>/client.toml` |
| `update_state.json` | 与配置文件同目录 | — |
| 相对 unix socket `local` | 按配置文件目录解析；无配置文件时按可执行文件目录 | — |

校验口径：`cd /tmp && /opt/pierce/pierced` 与在 `/opt/pierce` 内直接执行，行为和落地位置完全一致。

> 历史说明：2.1 之前的默认入口 `0.0.0.0:8443`（合并网关）与 `0.0.0.0:7000`（隧道）已从默认值中移除，只在迁移旧配置时被识别并折算进 `public_listen` / `tunnel_listen`；新配置不再产生这两个地址。

---

## 3. 隧道设计

### 3.1 两类入口：一个地址只服务一种对端

早期设计让「浏览器 HTTPS」和「客户端接入」共用一个端口，靠 ALPN 分流。这带来一个隐性代价：**任何一侧的异常流量都会打到另一侧的解析器上**（浏览器握手进了隧道帧解析、隧道帧进了 HTTP 解析器），错误信息互相污染，安全边界也说不清。v2.1 起改成**按角色分家的入口列表**。

| 列表 | 默认 | 只接受 | 拒绝（直接断开，不回任何响应） |
|---|---|---|---|
| `tunnel_listen` | `0.0.0.0:5000` | 首字节 `0x01` 的明文帧协议；首字节 `0x16` 且 ClientHello 的 ALPN 含 `pierce/1` 的 TLS | 普通 HTTPS（ALPN 无 `pierce/1`）、其它任何首字节 |
| `public_listen` | `0.0.0.0:80`、`0.0.0.0:443` | `0x16` TLS 按 SNI 路由（`tcp` 透传 / `https` 终止直通 / `http` 终止 L7 / 未知 SNI 用 `default_cert`）；以字母开头的明文 HTTP 按 Host 路由 | 声明 ALPN `pierce/1` 的 TLS；`0x01` 等非 HTTP 首字节（按坏请求回 `400`） |
| 控制台 `listen` | `0.0.0.0:8080` | 控制台与 REST/SSE | — |

```
accept(tunnel_listen :5000)
  └─ 预读首字节
       ├─ 0x01 → 明文帧协议（HELLO 首帧）
       ├─ 0x16 → 读 ClientHello：ALPN 含 pierce/1 → TLS 之内跑帧协议；否则断开
       └─ 其它 → 断开

accept(public_listen :80/:443)
  ├─ 0x16 → 读 ClientHello：ALPN 含 pierce/1 → 断开（公网入口不收客户端）
  │        否则按 SNI 路由（tcp / https / http / 未知 SNI + default_cert→按 Host 再路由）
  ├─ 字母开头 → 明文 HTTP：读请求行 + Host → 路由（http L7 / https·tcp 直通 / 404）
  └─ 其它 → 400（含隧道帧 0x01：公网入口永远不解析帧）
```

**互斥校验**（配置层，不靠运行时兜底）：

- `tunnel_listen` 不能为空。
- 同一个列表内地址不得重复；`tunnel_listen` 与 `public_listen` **不得出现同一地址**（跨列表重复直接报错，指明冲突的两个字段）。
- 任一入口端口不得与控制台 `listen` 端口相同。
- 运行时兜底：若某次 `apply` 仍收到跨列表同址，按 `tunnel` 角色绑定并打 warning 日志（配置校验正常不会走到这里）。

**可观测**：`StatsSnapshot.entry[]` 逐地址报 `{addr, role: "tunnel"|"public", listening, error}`，排序规则固定为「先 role 后 addr」，便于控制台稳定渲染与 diff。绑定失败只影响该地址，不阻断其它入口。

### 3.2 四档模式总览

定义与字段以 `docs/contracts.md` §2 为准。这里的取舍视角：

| mode | Server 端做什么 | 内网侧 | 典型场景 | 默认 |
|---|---|---|---|---|
| `tcp` | 嗅探 SNI 后 **TLS 透传**（不终止、看不到明文） | 自带证书的 HTTPS / 任意 TLS 协议 | 内网自己能上 TLS、要端到端加密 | |
| `https` | 托管证书**终止 TLS**（ALPN 只宣告 `http/1.1`），随后**字节直通** | 明文 HTTP | 内网只有 HTTP、要对外 HTTPS；省 CPU、可 `splice` | ✅ |
| `http` | 终止 TLS + **解析 HTTP**（h2/h1 终止） | HTTP/1.1（带复用池） | 需要 h2、`path_prefix` 路由、`X-Forwarded-*`、按请求统计 | |
| `port` | **独占绑定一个公开端口**（`bind_port`），accept 即搬字节；支持 `proto=udp` | 任意 TCP/UDP 端口 | SSH / 数据库 / RDP / DNS / 裸 80、443 | |

四档的 `mode` 与 `proto` 取值、缺省与校验都在契约里；`proto` 仅 `mode=port` 有效（`tcp` | `udp`，缺省 `tcp`，大小写不敏感并归一化小写），其它模式设了也忽略。

### 3.3 默认形态：单隧道 = 绑定直连（零帧直通）

```
  浏览器            公网入口 server(:443)             就绪池(web1)       client          本地服务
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

- 单隧道客户端 `HELLO` 里带 `tunnel`，`HELLO_OK` 后**立即 `dial local`**，成功即进「就绪池」；网关取用即 splice（契约 §1.2.A）。**整条数据路径上没有任何帧**——只付启动时一次 `HELLO_OK`。
- 一条浏览器连接 ↔ 一条 work 连接 ↔ 一条内网连接，1:1 绑到底；keep-alive 由浏览器↔内网端到端保持，Server 端不参与。
- 统计只有字节与并发连接数，`requests` 记 0。

### 3.4 多隧道：乐观 ATTACH（只多一个单向帧）

```
  │─GET / HTTP/1.1────>│ 取空闲池一条 → 写 ATTACH{web1,https} → **立刻**转发首包（不等确认）
  │                    │─ATTACH + 原样字节──────────────>│ 收 ATTACH → dial local（期间字节缓冲 ≤64 KiB）
  │                    │<─响应字节─────────────────────────│ dial 成功 → flush → 双向裸字节
```

- 网关不等确认，省掉 1 RTT；客户端 dial 失败就**关掉这条 work 连接** → 网关见 EOF → `mode=http` 回 502 / 直通关浏览器连接（契约 §1.2.B）。没有 `ATTACH_OK` / `ATTACH_ERR` 这类确认帧。

### 3.5 `mode=http`（L7，复用池）

```
  │─HEADERS(请求1)─────>│ 终止 h2 → 查 web1 复用池：空       │                │               │
  │                     │ 取就绪/空闲连接 →（多隧道时 ATTACH）→ h1 请求（补 XFF、去 hop-by-hop）
  │                     │<─HTTP/1.1 响应（流式）─────────────────────────│               │
  │<─HEADERS/DATA───────│ 响应结束且内网 keep-alive 未关 → 归还 web1 复用池 │               │
  │─HEADERS(请求2..30)─>│ 命中复用池 → 直接写裸字节（0 额外 RTT）           │               │
```

- h2 的 30 个并发请求**逐请求**借连接：先查该隧道复用池，再取就绪池（单隧道）/ 空闲池（多隧道），池空则 `NEED_WORK` 补（契约 §1.2.B/§2）。
- 复用池：`http_idle_per_tunnel` 32、空闲 60 s 回收、LIFO（契约 §1.2.C）。这是 L7 终止的代价，不是优化（§5.2）。

### 3.6 `mode=tcp`（SNI 透传）

SNI 命中后不终止 TLS：取就绪/空闲连接（多隧道时先发单向 `ATTACH{tunnel,mode:"tcp"}`）→ 双向裸字节。浏览器侧 ALPN/h2/证书全由内网决定，Server 端只搬字节。**不设空闲超时**（长连接由两端决定，契约 §2）。

### 3.7 `mode=port`（端口直达，`proto=tcp`）

```
 公网客户端 ──TCP──► server:bind_port（该隧道独占）        就绪/空闲池        client          内网
                        │ accept 到连接（不嗅探 / 不解析 / 不路由）│                │               │
                        │ 取一条连接：单隧道=就绪池（零帧）；多隧道=空闲池 + 单向 ATTACH{mode:"port"} │
                        │──裸字节双向（splice，全系统最快路径）──>│───────────────>│ 127.0.0.1:22 │
```

- **不经过** `public_listen` 的 SNI/Host 路由；`bind_port` 与入口地址或其它隧道端口冲突 → 该隧道 `bind_failed`，**其它隧道不受影响**（`apply` 的 `port_errors` 回报；该隧道统计 `online:false, error:"bind_failed: …"`）。
- `bind_addr` 可指定监听地址（缺省 `0.0.0.0`）；`port_range` 非空时 `bind_port` 必须落在范围内，否则 `port_not_allowed`。
- `apply` 热生效：新增/删除隧道或改 `bind_port` 时**先绑新端口，成功后再关旧监听**；新端口失败则保留旧监听并回报 `port_errors`，旧端口继续可用。
- 这是最快的一条路径（零解析、零握手、纯 splice），对应 frp 的 `type=tcp`。

### 3.8 UDP 隧道（`mode=port` + `proto=udp`）

UDP 没法「accept 一条连接再 splice」——它没有连接。所以设计目标压到最小可用：**一个公网 peer 一条 work 连接，数据报逐帧中继，回包按源地址送回**。

```
 公网 peer A ──UDP──► server:bind_port（UdpSocket）
                        │ recv_from → (data, peer=A)
                        │ 查 A 的会话：无 → 借一条空闲 work 连接 + ATTACH{port, proto=udp}
                        │ 发 UDP_DATAGRAM{src:"A", data(base64)}
                        │                              client: UdpSocket(0.0.0.0:0) → connect(local)
                        │                                → send(data) → 5s 内 recv 回包
                        │ ←── UDP_DATAGRAM{dst:"A", data} ──
                        │ send_to(A, data)
  ◄──UDP 回包（源地址仍是 :bind_port）──
```

设计要点：

- **服务端**：对 `bind_port` 起 `UdpSocket`；为每个公网 peer 建一个会话（`peer → 会话`），会话内**独占一条 work 连接**。会话 60 s 无数据回收；每 peer 队列上限 64 个数据报（满了丢新包，不反压公网）。
- **帧**：`0x40 UDP_DATAGRAM`。server→client 方向带 `src`（公网 peer 地址）+ `data`（base64）；client→server 方向带 `dst`（回给谁）+ `data`。一个数据报一帧，不做流控与重传。
- **客户端**：收到 `UDP_DATAGRAM` 后向 `local`（必须 `host:port`）发一个 UDP 包，**5 s 内取第一个回包**并以 `dst=src` 回传；超时则丢弃该数据报（记 debug 日志），不重试。目标为 unix socket 时直接判错（UDP 不能拨 unix）。
- **与 TCP 池的关系**：`proto=udp` **不参与就绪池与绑定直连**——就绪池里的连接是「已拨好的 TCP 流」，UDP 用不上。它只从空闲池借一条通用 work 连接并显式 `ATTACH{proto=udp}`；这条连接在该 peer 的整个会话期内被独占，会话结束即销毁，**不复用、不回池**。
- **能力边界**（写清是为了不被误用）：无连接迁移、无拥塞控制、无重排序/去重、单 peer 单连接（peer 多了 work 连接线性增长）、不做 P2P。够用场景是 DNS/QUIC/syslog/游戏这类「小包、可丢、要源地址正确」的协议。
- 与「QUIC 作为隧道传输层」是两件事：这里是**无连接数据报中继**（传输的是用户自己的 UDP 报文），不是在自己造可靠传输（§10）。

### 3.9 unix socket 目标

`local` 有两种形态，客户端拨号时判一次，之后共用同一套中继（都是流式）：

| `local` 形态 | 判定 | 拨号 |
|---|---|---|
| `host:port` | 默认 | `TcpStream::connect`，5 s 超时；开 `TCP_NODELAY` + `TCP_QUICKACK` |
| `unix:/path`、绝对路径、`./x.sock`、`*.sock` | 前缀 `unix:` 或 以 `/`、`./` 开头 或 以 `.sock` 结尾 | `UnixStream::connect`，5 s 超时（非 unix 平台直接判失败） |

- **相对路径解析**：`unix:app.sock` 这类相对路径按**客户端配置文件所在目录**解析；没有配置文件时按可执行文件目录。这样「配置 + socket」可以一起打包搬走。
- **服务端无感**：隧道对服务端只是一个字节流，unix 目标与 TCP 目标在 `open(tunnel)->Conn` 之后完全相同（同一套 splice/copy 中继）。
- **限制**：`proto=udp` 不支持 unix 目标（UDP 拨不了 unix socket）；Windows 上不支持。

### 3.10 路由规则

```
key = (host 归一化, path, mode)
host: 小写、去端口、去尾点 → 精确域名 → 通配 *.example.com（最长后缀优先）→ 同域名取最长 path_prefix（仅 mode=http）
过滤: enabled=true 且 client_id 对应客户端 online
```

- 通配只匹配左侧**单标签**：`*.example.com` 命中 `a.example.com`，不命中 `a.b.example.com`（protocol §13 裁定 10）。
- `path_prefix` 按**路径段边界**匹配（`/api` 命中 `/api`、`/api/x`，不命中 `/apifoo`）；仅 `mode=http` 生效。
- 命中 `mode=https`/`http` 但无证书且无 `default_cert` → TLS 无法握手 → 断开；有 `default_cert` → 终止后按 Host 再路由，仍不匹配 → 404。
- **同一域名可同时挂 `mode=tcp`（443 TLS 透传）与 `mode=https`/`http`（80 终止后直通/L7）**：TLS 连接优先取 tcp 条目（SNI 透传）；明文 HTTP 连接优先取非 tcp 条目（http/https 内再按 `path_prefix`）。该域名下存在任何非 tcp 条目时，明文路径不匹配直接回 404、不回落 tcp（避免把明文请求写进内网 443 的 TLS 端口）；只有该域名下全部条目都是 tcp 时才回落到 tcp 裸字节直通。
- 路由表是 `apply` 时重建的**不可变快照**（`ArcSwap`），热路径无锁。
- 明文入口直通模式必须**把已读的字节原样吐回**（读请求行时已经消费了首包），不能重新序列化。

---

## 4. 池设计

池是这套系统唯一的「并发资源池」，也是「网页打开快」的主要来源。设计目标：**借连接不等待、补连接不等请求、空闲不占内存**。

### 4.1 一个 Pool，三种状态

不再是「就绪池 + 空闲池 + 复用池」三套实现，而是**同一个 `Pool` 结构、同一份借还记账、三种状态**（`rust/src/server/pool.rs`）：

```
 单隧道（绑定直连）  READY ──borrow（零帧，splice）──────────────────► ACTIVE ──EOF/出错──► CLOSED
                                                                          ▲
 多隧道              IDLE ──borrow + 写单向 ATTACH（不等确认）───────┘   │ release()
                                                                          │
 仅 mode=http        ACTIVE ──响应完整结束 + 内网 keep-alive 有效──► REUSABLE ──borrow──► ACTIVE
                                                                          │
                     REUSABLE ──空闲 60s / 出错──► CLOSED ◄── 关连接 ───┘（release 直关）

 补池：borrow 后对账，Ready+Idle+inflight < pool_target → NEED_WORK；客户端自补
        （绑定直连补时先重拨 local 才入 READY）
```

| 状态 | 归属 | 含义 | 借出时发生什么 |
|---|---|---|---|
| **READY**（就绪） | 服务端，per client，仅绑定直连 | 已 `HELLO(tunnel)` + 已 `dial local`、未附着帧 | 直接把 socket 交给网关，**零帧** splice；失败只在「首包未发出」时换下一条重试一次 |
| **IDLE**（空闲） | 服务端，per client，多隧道 | 未绑定隧道的 `role=work` 连接 | 写单向 `ATTACH{tunnel,mode,proto}`，**立刻**转发首包（不等确认） |
| **REUSABLE**（复用） | 服务端，per `mode=http` 隧道 | 已附着且内网 keep-alive 仍有效 | 直接在其上写下一个 h1 请求，**0 额外 RTT** |

- `release()` 的策略就是状态机的另一半：`mode=https`/`tcp`/`port` 一律**关**（不回池，因为它们绑定了整条端到端连接）；`mode=http` 才判「响应完整结束 + 内网未关 + 无残留字节」入 REUSABLE。
- 状态转换只有两个入口：`borrow()`（READY/IDLE/REUSABLE → ACTIVE）与 `release()`（ACTIVE → REUSABLE 或 CLOSED）。没有第二个池，也没有第二份记账。

### 4.2 参数与作用

| 参数 | 默认 | 作用 | 生效方式 |
|---|---|---|---|
| `pool_target` | 32 | 客户端启动即建满的空闲 work 连接数（预热目标） | `apply` 变更会重建池 |
| `pool_low` | 8 | 低水位：低于它提前补，不等请求 | 热生效 |
| `pool_max` | 128 | 单客户端 work 连接总数上限（含在途） | 热生效 |
| `http_idle_per_tunnel` | 32 | 每隧道可保留的已附着 keep-alive 连接上限（仅 `mode=http`） | 热生效 |
| 复用空闲超时 | 60 s | REUSABLE 空闲多久后回收（常量） | — |
| 借连接等待预算 | 2 s | 池空时最多等多久，每 15 ms 重试并强制补池 | — |
| socket 交接超时 | 2 s | 服务端向 work 连接任务要 socket 的上限 | — |
| 客户端 dial 超时 | 5 s | `dial local` 上限 | — |

每客户端可在控制台覆盖 `pool_target` / `pool_max` / `direct`（`null` = 继承全局 / 自动判定），随 `apply` 下发。

### 4.3 池大小 = 并发连接数（为什么是 32 / 8 / 128）

- **并发槽位数决定池大小**：HTTP/1.1 一个页面约 6 条并行连接（浏览器对同源的上限），3 个页面 ≈ 18 并发；`pool_target` 32 覆盖 ~5 个页面同时加载。低于 `pool_low` 8 就提前补，不等到请求才发现池空。
- **一条 TCP 的吞吐有上限**：Mathis 公式 `吞吐 ≈ MSS / (RTT · √p)`。30 ms RTT + 1% 丢包、MSS 1460 B → 单流 ≈ 1.46 KB / (0.03 s × 0.1) ≈ 0.49 MB/s ≈ **4 Mbps**；16 条独立流可聚合到 **~60 Mbps**，且各自重传互不拖累。所以**即使只有一条物理线路，也要用多条 TCP 连接**——不是浪费连接，是用多流把带宽加满、把丢包影响局部化。
- 于是 pool 模式里「连接数」同时是**并发槽位**和**吞吐单位**：池小了并发排队、带宽也上不去；池大了只占 FD（空闲/就绪连接不预分配缓冲，32 条稳态 < 10 MiB/客户端，128 条 < 60 MiB，spec P5）。
- 与 `http_idle_per_tunnel` 32 同量级：复用池按隧道计（每隧道最多 32 条已附着 keep-alive 连接），单隧道 32 并发刚好一一对应。
- 验收口径：spec P9（3 页面 18 并发 + 1 大文件下载，页面劣化 ≤ 2×）与 P10（16 流吞吐 ≥ 8× 单流）。

### 4.4 补池：不等请求，也不抖

历史教训：早期只在「请求到达且池空」时才补，且补池被 1 s 去抖卡住，结果 500 次顺序新连接里有 468 次 EOF。现在的做法：

1. **借出即对账**：每次 `borrow` 成功后立刻按 `pool_target − (ready + idle + inflight)` 算差额，需要就发 `NEED_WORK{count}`。
2. **去抖 100 ms**：同一客户端最多每 100 ms 发一次 `NEED_WORK`，避免风暴；`count` 已经是差额，一次就能补齐。
3. **借空则等**：`acquire()` 统一入口——先试一次；空则强制补池并每 15 ms 重试，总预算 2 s，超时记 `borrow_timeout` 并让浏览器侧走失败路径。客户端离线（会话 token 取消）时立刻停止等待，不让浏览器白等满预算。
4. **客户端即时补**：收到 `NEED_WORK` 用 `notify_one()` 立刻补建 work 连接（不再靠 200 ms 轮询）；绑定直连的补建会先 `dial local` 成功后才进 READY。
5. **上限**：`ready + idle + inflight ≤ pool_max`，到顶后不再补，转为排队等连接归还。

### 4.5 内存与缓冲

- **READY / IDLE 不预分配读写缓冲**：一条空闲 work 连接在服务端只占 socket 与少量结构体；进入 ACTIVE 才按需分配 2×64 KiB 复用缓冲，关闭时归还缓冲池。
- 这带来两个可验收结论：32 条池稳态 < 10 MiB/客户端、128 条 < 60 MiB（spec P5），以及空闲 CPU ≈ 0（spec P6）。
- `splice` 路径下进出内核不经过用户态缓冲，只有非 splice 平台走 64 KiB 用户态缓冲循环。

### 4.6 `proto=udp` 不参与 TCP 池与绑定直连

UDP 会话借的是一条**通用 work 连接**，但它与 TCP 池语义是分开的：

- 不走 READY（就绪池里的连接是预拨好的 TCP 流，UDP 用不上）；
- 不参与绑定直连判定（`direct` 只看单隧道 + TCP 语义）；
- 借出时显式 `ATTACH{proto:"udp"}`，这条连接在 peer 会话期内独占，会话结束即销毁；
- 不回 REUSABLE（没有 keep-alive 概念）；
- 仍受 `pool_target` / `pool_max` 约束——peer 多时会挤占 TCP 池额度，这是已知边界（§3.8）。

### 4.7 `open(tunnel) -> Conn`：四档只是「怎么用这条 Conn」

整个数据面收敛成一个抽象：**怎么拿到一条通往某个隧道的字节连接**。四档模式、绑定直连/乐观附着的差别都在这层实现里，上层（字节泵 / HTTP 转发器）完全无感。

```rust
/// 每个隧道一个工厂；持有 client_id、mode、domains、path_prefix
trait ConnFactory {
    /// 借一条到 tunnel 的字节连接；Drop 时按策略归还或关闭
    async fn open(&self, tunnel: &TunnelId) -> Result<Conn, OpenError>;
}
```

`Conn` = `AsyncRead + AsyncWrite + 显式 release/close`（Drop 兜底），并带统计钩子（rx/tx 字节、并发计数）。

| mode | 拿到 `Conn` 之后 | `release()` 策略 |
|---|---|---|
| `tcp` | `copy_bidirectional(浏览器, conn)`（Linux 优先 splice），不改字节 | 关 |
| `https` | 同上（浏览器侧先终止 TLS，内网侧明文） | 关 |
| `http` | 在这条 Conn 上写 HTTP/1.1 请求、读响应；串行复用多个请求 | 能复用则回 REUSABLE |
| `port`（tcp） | `copy_bidirectional(accept 到的连接, conn)` | 关 |
| `port`（udp） | 不走 `Conn`：逐数据报 `UDP_DATAGRAM` 收发，一条连接对应一个 peer 会话 | 会话结束关 |

`OpenError::{PoolEmpty, ConnectionReset, DialFailed, UnknownTunnel, TransportReset}` 统一映射：`mode=http` 回 502/504，直通模式关浏览器连接；池空时 `open()` 内部负责补池 + 等待（带预算）。重试策略只在 `open()` 里判一次（GET/HEAD 无体重试一次；绑定直连换下一条只限首包未发出）。

好处：池/补池/ATTACH（或零帧）/重试/统计只有一份实现；模式差异集中在两处——**谁写字节**（字节泵 vs HTTP 转发器）与**释放时能不能回池**。也给路线图留了插槽：P2P 直连只是再实现一个 `ConnFactory`。

### 4.8 为什么不做 mux（v1.1 起的结论）

v1.0 曾保留 `transport="mux"` 作为可选档（一条 work 连接上多路复用，帧 `0x10`–`0x13`）；v1.1 直接删掉了实现与相关配置字段，帧号保留不用（契约 §1.3）。理由：

1. **跨连接队头阻塞**：mux 把整页 30 个请求塞进一条 TCP，丢包后整条连接窗口收缩 + 重传，30 个请求一起等（TCP 没有流优先级）。pool 每条请求独立 TCP，丢包只影响 1 条，内核按连接公平排队。
2. **公平性 / 大文件饿死**：mux 所有流共享一个发送队列与 TCP 发送缓冲，大文件占满缓冲与窗口后小请求只能排队（要避免饿死必须自研加权调度）。pool 天然把大文件和小请求放在不同 TCP 上。
3. **零拷贝**：mux 两端都要用户态分帧（读→拆帧→写），`splice` 用不上，每字节 ≥2 次拷贝 + 帧头解析。pool 附着后是裸字节，可直接 `splice(2)`。
4. **预热 + keep-alive 复用**：pool 预建 32 条，`mode=http` 的 REUSABLE 命中时既不发 `ATTACH` 也不重拨内网 → **0 额外 RTT**；`mode=https` 更是连接级端到端复用。
5. **故障半径**：mux 一条会话死 → 该会话所有在飞请求一起 502。pool 一条连接死只影响一个请求（GET/HEAD 无体可重试一次）。

| 当年 mux 想解决的场景 | 现在的替代 |
|---|---|
| 海量小客户端（FD / NAT 表项吃不住） | 按客户端下调 `pool_target`/`pool_max`（`apply` 热生效）；真要一条连接多流，见 §10 对 QUIC 的判断 |
| 连接数 / FD 受限 | 调小池 + 只对少数客户端开大池；必要时把多个 `mode=https` 服务合并到同一隧道 |
| 高 RTT + 突发并发 | 池预热 32 + `pool_low` 提前补 + h2 `MAX_CONCURRENT_STREAMS` 压并发；补池与转发并行 |
| 内网侧本身是短连接 | 预拨 local 的 READY 池在 `mode=https`/`tcp` 下仍是连接级复用 |

一句话：**「一条连接多条流」在 TCP 上是有代价的**（队头阻塞、饿死、无法 splice）；真要无队头阻塞的多流，正确做法是换传输层或换协议，不是在 TCP 上自造多路复用。

---

## 5. 为什么默认不解析 HTTP

### 5.1 三档（`tcp`/`https`/`http`）的代价对比

| 维度 | `tcp`（透传） | `https`（默认，终止+直通） | `http`（L7） |
|---|---|---|---|
| Server 端 CPU / 请求 | ~0（只看 SNI，之后 splice） | ~0（握手一次，之后 splice） | 头解析 + 改写 + 序列化 ≈ 10–20 µs（量级估算）；h2 再加 HPACK 与流控状态机；10 万 rps ≈ 1–2 核 |
| 每字节拷贝 | 0（splice） | 0（splice） | ≥2（读→解析→写） |
| 首字节延迟 | 最低（无读边界） | 低（终止 TLS 一次，之后透传） | 多一次「读满请求头再转发」的边界 + 一次 h1 重编码 |
| h2 到浏览器 | 端到端（内网支持就有） | ✗（只宣告 http/1.1，浏览器 6 并行连接） | ✓（内网只有 h1 也能享 h2 多路复用） |
| `X-Forwarded-*` | ✗（不能改字节） | ✗ | ✓ |
| `path_prefix` 路由 | ✗ | ✗ | ✓ |
| 按请求统计（`requests`） | ✗（=0） | ✗（=0） | ✓ |
| WebSocket / 任意协议 | 天然支持 | 天然支持（h1 Upgrade 透传） | 需 101 退化路径 |
| 证书归属 | 内网（私钥不外流） | **Server 端托管**（`certs[]`/`default_cert`，`apply` 热更新） | Server 端托管 |
| 内网改动 | 要能上 TLS | 明文 HTTP 即可 | 明文 HTTP 即可 |
| 实现复杂度 | 极低 | 低（TLS + 字节泵） | 高（h2/h1 解析、头改写、复用池、重试） |

第四档 `mode=port` 不走公网入口（独占 `bind_port`，零解析、零握手、纯 splice），代价天然最低，但只有 1:1 端口映射能力（§3.7）。

判断：**解析 HTTP 是功能换成本**。只要不需要 h2/XFF/path/请求级统计，`https` 模式在 CPU、延迟、拷贝、故障面四项上全面优于 `http`，而浏览器 6 条并行 h1 连接对常规站点（首屏 ~30 请求，HTTP/2 收益主要在 100+ 请求或高 RTT）已经够用。

### 5.2 `https` 模式为什么不需要 L7 复用池

- 1:1 绑定：浏览器 TCP ↔ work 连接 ↔ 内网 TCP。浏览器开 6 条连接并 keep-alive，就是 6 条 work 连接各自复用；**复用粒度就是连接本身**，Server 端不需要知道请求边界。
- Server 端不需要回答「响应在哪结束」：它只搬字节，连接何时关闭由两端决定（不设空闲超时）。
- 也不需要判断「内网连接还能不能复用」：连接还开着就复用，关了就对端关 → work 连接跟着关 → 客户端补池。没有「半关残留字节」这类状态要判断。
- 反过来，`http` 模式为什么必须有复用池：h2 把 30 个请求塞进 1 条浏览器连接，Server 端**必须**拆出每个请求、各借一条 work 连接；响应结束后这条连接能不能复用，只有解析了 HTTP 才知道（`Connection: close`、`Content-Length`/chunked 边界、内网半关、残留未读字节）。所以**复用池是 L7 终止的代价，不是优化**。

### 5.3 选型表

| 内网服务现状 | 选 | 为什么 |
|---|---|---|
| 自己会配 TLS（自签/内网 CA/ACME） | `tcp` | 端到端加密、Server 端零解析零 CPU、支持任意 TLS 协议（不只 HTTP） |
| 只有明文 HTTP，只要「对外 HTTPS + 一个域名」 | `https`（默认） | 托管证书 + Server 端终止，0 解析、可 splice；6 条并行 h1 够快 |
| 需要 h2、`path_prefix` 路由、`X-Forwarded-*`、按请求统计 | `http` | 只有 L7 能给这些 |
| 非 HTTP（SSH/MySQL/私有 TLS 协议） | `tcp`（走公网入口的 SNI 路由）或 `port`（独占端口） | `tcp` 复用公网入口；`port` 是 1:1 端口映射、零嗅探最快 |
| 只要「公网端口 → 内网端口」1:1（SSH/RDP/数据库/裸 80、443） | `port` | 独占 `bind_port`，accept 即 splice，不嗅探不解析；对端不需要域名/证书 |
| UDP 服务（DNS/QUIC/syslog/游戏） | `port` + `proto=udp` | 唯一能承载无连接协议的一档（§3.8） |
| 内网服务只监听 unix socket（容器/守护进程常见） | 任一档 + `local=unix:/path` | 客户端用 `UnixStream` 拨号，服务端无感（§3.9） |
| 一台Server 端后面混着多种 | 混用 | 路由按域名选 mode，同一公网入口共存 |

---

## 6. 快路径清单

「用尽一切办法加快传输速度」——按层拆开，每条都能验收（对齐 spec §7.1）：

| 层 | 手段 | 做法 / 验收 |
|---|---|---|
| 协议 | **零握手** | 绑定直连 = READY 取一条直接 splice（**0 帧**）；多隧道 = 单向 `ATTACH` 后**不等确认**立即转发首包；控制面不参与数据面（P2 实测 0 额外 RTT） |
| 入口 | **角色分离** | 客户端入口只做帧协议、公网入口只做路由，各自解析器不接收对方流量（§3.1）；省掉「先猜这连接是谁」的分支与误判 |
| 端口直达 | **最短路径** | `mode=port`：独占 `bind_port`，accept → 取池连接 → splice；**无嗅探、无 TLS 终止、无路由查表**（P11 与裸 TCP 转发差距 ≤ 5%） |
| 拷贝 | **零拷贝** | Linux 双向 `splice(2)`（网关：公网 socket ↔ work 连接；客户端：work 连接 ↔ local socket），不经用户态缓冲；非 Linux 用 64 KiB 复用缓冲循环（P4） |
| 内核 | **socket 调优** | `TCP_NODELAY` 全开；`TCP_QUICKACK`；listen `backlog ≥ 4096`；`SO_REUSEPORT` 每核 accept loop；**不写死 `SO_SNDBUF`/`SO_RCVBUF`**（交内核自动调优）；建议部署侧开 BBR |
| TLS | **TLS 1.3 + 会话复用** | 会话内存缓存 + tickets；证书按 SNI 预建（热更新原子替换）；`mode=https` 只宣告 `http/1.1`；kTLS 让加密连接也能零拷贝（路线图） |
| 调度 | **热路径不加锁** | tokio 多线程 runtime；每 work 连接一对读写 task、归属单一（无分帧锁）；统计原子计数不拿锁，2 s 汇总；空闲/就绪连接**不预分配读写缓冲** |
| 建连 | **池预热 + 主动补池** | 客户端启动即建满 `pool_target` 32；单隧道时逐条**预拨 local**（READY，把内网拨号移出关键路径）；补池与转发并行；借出即对账、去抖 100 ms（§4.4） |
| 并发 | **池大小 = 并发连接数** | 一个页面约 6 条连接 → 32 条覆盖 ~5 个页面；单 TCP 受 cwnd/RTT/丢包限制，多连接聚合带宽（P9/P10） |
| 复用 | **按隧道附着复用池（仅 `mode=http`）** | `http_idle_per_tunnel` 32、空闲 60 s、LIFO；`https`/`tcp` 靠连接级端到端复用 |
| UDP | **无额外状态** | 一个 peer 一条 work 连接，一报一帧，不做重排/重传/拥塞控制；队列满即丢，不反压公网（§3.8） |
| unix | **同一条中继** | unix socket 与 TCP 目标共用字节泵，没有第二套转发实现（§3.9） |
| 流式 | **不整包缓冲** | 请求/响应都边收边发；h2 DATA ↔ 裸字节逐块转；`101` 后该连接退化为裸字节 |
| 头处理 | 仅 `mode=http` 做 | HPACK 交给 hyper；隧道侧发 h1 简单头（不重建 h2），头集合复用 |
| 避免 | frp 的坑 | 池默认不是 1 条；不做全局单 TCP 多路复用；不开每连接限速包装层；不在数据路径解析 HTTP（默认） |

验收口径：spec §7 的 P1–P11。

---

## 7. 失败与降级

原则：**失败要局部化、要可观测、要能回滚**。任何单点失败都不应该扩大成「整个进程不可用」。

| 场景 | 检测 | 行为 | 对端可见 |
|---|---|---|---|
| 客户端离线 | control 断（EOF / 心跳超时 / `GOAWAY`） | **立刻**摘除该 client 的全部 work 连接（READY/IDLE/REUSABLE）与路由，`online=false` | 502 |
| work 连接中断 | 读/写错误 | 只影响该连接上的那**一个**请求（GET/HEAD 无体重试一次；绑定直连且首包未发则换下一条）；连接作废，客户端补池 | 单请求 502，其余无感 |
| 池借空（并发 > `pool_target`） | READY/IDLE 空 | 强制补池 + 每 15 ms 重试，预算 2 s；到 `pool_max` 仍不足则排队等归还 | 延迟上升；超预算才失败 |
| 乐观附着 dial 失败（多隧道） | 客户端 `dial local` 失败/超 5 s 或未知 tunnel → **关闭该 work 连接** | 网关见 EOF：`mode=http` 回 502（GET/HEAD 无体重试一次）；直通模式关浏览器连接；补池 | 502 或连接关闭 |
| 客户端首包缓冲溢出（多隧道） | dial 完成前到达字节 > 64 KiB | 该连接按失败处理（客户端关闭）→ 同上 | 502 或连接关闭 |
| 绑定直连取到的连接已死 | 内网侧已关 / 写错 | 丢弃该连接，取 READY 下一条**重试一次**（仅首包未发出）；无可用 → 关浏览器连接 | 自动成功或连接关闭 |
| 复用池连接已死 | 写失败 / 读 EOF | 幂等无体重试一次（换一条）；非幂等 502；该连接出池 | 502 或自动成功 |
| `mode=port`（tcp）绑定失败 | `bind()` 失败（占用 / 无权限 / 非法 / 不在 `port_range`） | `apply` 仍返回 `ok:true`，`port_errors{name: "bind_failed: …" \| "port_not_allowed"}`；该隧道 `online:false, error:…`；**其它隧道不受影响** | 该端口连不上，其它正常 |
| `mode=port`（udp）绑定失败 | `UdpSocket::bind` 失败 | 同上（`port_errors` + 该隧道 `online:false`） | 该 UDP 端口无响应 |
| `apply` 改 `bind_port` / 增删 port 隧道 | `apply` 成功 | **先绑新、成功后再关旧**；新端口失败则保留旧监听并回报 `port_errors`，旧端口继续服务 | 无感 |
| 入口地址绑定失败 | 端口被占用 / 无权限 | 只该地址 `entry[].listening=false` + `error`，其它入口与隧道照常 | 该入口不可用 |
| 入口列表非法 | 同址跨列表 / 重复 / 撞控制台端口 | 配置校验直接报错，`apply` 失败，**旧配置继续生效** | 控制台报错，线上不变 |
| **UDP 目标不可达** | 客户端 `connect(local)` 失败 | `dial_errors`+1，会话立即结束（服务端随后续包会新建会话再试） | 该 query 无响应（客户端侧超时） |
| **UDP 无回包** | 5 s 内 local 未回 | 丢弃该数据报，记 debug；不重试、不缓存 | 该 query 超时 |
| **UDP 会话队列满** | 同 peer 未处理数据报 > 64 | 丢新包，记 debug；不反压公网、不影响其它 peer | 丢包（UDP 语义内） |
| **UDP 目标写成 unix** | `local` 是 socket 路径 | `dial_errors`+1，会话不建立（UDP 不能拨 unix） | 无响应 |
| **unix socket 拨号失败** | 路径不存在 / 无权限 / 非 unix 平台 | 与 TCP 拨号失败同级：多隧道走「关 work 连接 → 网关 EOF → 502」；绑定直连则该条 work 连接作废并补池 | 502 或连接关闭 |
| **相对 unix 路径解析不到** | 相对 `local` + 配置目录下无该文件 | 按解析后的绝对路径报错（日志带解析结果），不静默回退到 cwd | 502 或连接关闭 |
| **`rust_bin` 解析失败** | 相对路径不存在；绝对路径失效且回退目录也没有 | `pierced` 启动失败并同时打印「配置值 + 尝试路径」，不留半启动状态 | 控制台起不来（日志可定位） |
| 证书缺失 | `mode=https`/`http` 无匹配证书且无 `default_cert` | TLS 握手无法进行 → 断开 | 连接重置 |
| 未知 SNI | 无 SNI 或查不到 | 有 `default_cert` → 终止后按 Host 再路由；仍不匹配 → 404 | 断开 / 404 |
| 明文 Host 不匹配 | 路由查空 | 明文 404 | 404 |
| 公网入口收到隧道帧 | 首字节 `0x01` | 按坏请求回 `400`，永不进帧解析器 | 400 |
| 客户端入口收到浏览器 TLS | ALPN 无 `pierce/1` | 直接断开，不回任何响应 | 连接关闭 |
| 上游响应头超时（仅 `http`） | 60 s 无响应头（protocol §13 裁定 5） | 关连接、回 504 | 504 |
| 浏览器连接关闭（`https`/`tcp`） | EOF | 关 work 连接（不回池），客户端补池 | 正常 |
| 客户端反复认证失败 | `HELLO_ERR` | 退避重试 1 s→30 s，日志限速；不计 online | — |
| `apply` 校验失败 | 控制口 `ok:false` | 旧配置继续生效，API 报错 | 无感 |
| `apply` 改 `pool_target` / `pool_max` | `apply` 成功 | 重建池（在途 work 连接全断），路由快照原子替换 | 瞬时 502 |
| 配置热更新（域名/证书/入口/端口/mode） | `apply` 成功 | 原子替换路由与证书表；入口与端口**先绑新后关旧**（失败回滚保旧） | 无感 |
| `pierce-server` 崩溃 | `pierced` waitpid | 拉起 + 重放 `apply`；期间公网入口不可用 | 连接失败 |
| 首次启动无配置文件 | 配置路径不存在 | 生成带注释默认配置（0600）并打日志；**永不覆盖已有文件** | 正常启动 |
| 控制台静态资源缺失 | `/assets/*` 且文件不存在 | 404（非 `text/html`），不回落 `index.html` | 请求失败而非白屏 |
| 控制台首屏加载失败 | 看守脚本探测 `#root` 仍空 | 自动重试一次；仍失败则显示内联提示面板 + 刷新按钮 | 有提示，不白屏 |
| 降级：`http` 模式 ALPN 无 h2 | 只协商到 `http/1.1` | 走 h1 路径，其余不变 | 正常 |
| 降级：`https` 模式浏览器只认 h2 | 浏览器最终仍发 h1 | 无需处理 | 正常 |

另外：主路径上的锁都按 `unwrap_or_else(|e| e.into_inner())` 取（中毒不 panic），只有「取不到就真没法继续」的地方才让错误向上返回。

---

## 8. 与 frp 的差异

frp 机制（连接模型 / 多路复用 / vhost / 加密 / 性能短板）与「抄 / 不抄」的完整审计见 **`docs/archive/frp-analysis.md` §6–§7**（唯一真相，本文不复制对照表）。

只留三条结论：

1. **抄**：客户端侧探活 + 经现有 `STATS` 上报 + 服务端路由摘除；`mode=http` 的 `upstream_host` 改写；TLS 会话复用与 ALPN 分流（我们做得更完整）。
2. **不抄**：全局单 TCP 多路复用（yamux）、两段式端口探测（probe-then-bind 有 TOCTOU）、`DeepEqual` 变即重建代理（杀掉在途连接）、插件体系与 KCP/WebSocket 传输。
3. **自己长出来的**：入口按角色分家（§3.1）、UDP 数据报中继（§3.8）、unix socket 目标（§3.9）、路径自包含（§2.2）——frp 都没有对应设计。

### 为什么 Go / Rust / React 这么分

- **Rust 数据面（`pierce-server` / `pierce-client`）**：每连接热路径，要无 GC 抖动、可预测尾延迟；要精确控制缓冲复用、`TCP_NODELAY`、`splice` 零拷贝与（`http` 模式的）h2 终止；`rustls` + `hyper` 同时给出 TLS 会话复用与 h2。默认 `https` 模式下热路径就是「TLS 收字节 → splice → 写」，Rust 能把它压到接近内核拷贝的上限。服务端与客户端是两个独立二进制，共用同一个 lib 的帧编解码与池实现。
- **Go 控制面（`pierced`）**：CRUD + JWT + SQLite + SSE + 子进程监督 + 静态托管 + 自动更新，典型 IO/业务型服务，生态成熟、开发快；2 s 一次 stats 汇聚不需要极致性能。分进程的收益：控制面重启不影响在途流量，数据面崩溃可被拉起并重放 `apply`。
- **React 控制台**：只做展示（SSE 每 2 s 推 `Overview`）与表单；Vite 产物由 Go 静态托管，同源免 CORS。
- **边界**：Go↔Rust 只走契约 §3 的 NDJSON 控制口；数据面任何路径都不回调 Go。

---

## 9. 关键决策（ADR）

| # | 决策 | 理由 |
|---|---|---|
| D1 | 数据面只有 `pool`（用了就补的连接池）；**mux 已删除** | 无跨连接队头阻塞、大文件不饿死页面请求、1:1 可 `splice` 零拷贝（§4.8） |
| D2 | **Server 端默认不解析 HTTP** | 省掉 h2↔h1.1 转换与 hop-by-hop/chunked/Upgrade 的实现与 bug 面；CPU、延迟都更低（§5） |
| D3 | 四档模式 `port`/`tcp`/`https`/`http`，默认 `https` | 证书归属与功能按需选择：端口 1:1→`port`；内网有证书→`tcp` 透传；内网只有 HTTP→终止直通；要 h2/path/XFF→L7（§3.2） |
| D4 | Rust 数据面 + Go 控制面 + React 控制台 | 转发热点给 Rust（tokio 多线程、零拷贝）；管理面给 Go（生态与开发效率）；控制台独立构建、由 Go 托管（§8） |
| **D5** | **入口按角色分家**：`tunnel_listen`（默认 `:5000`）只收客户端，`public_listen`（默认 `:80`/`:443`）只收公网，控制台 `listen` 独立；两类互斥、同址不重复 | 一个端口只服务一种对端 → 解析器不接收对方流量、错误信息不互相污染、安全边界清楚；比「同端口靠 ALPN 猜身份」少一层分支与误判面（§3.1） |
| D6 | 控制面与数据面用 unix socket NDJSON 解耦 | Go 不碰字节；Rust 不碰持久化；两侧可独立重启（§2.1） |
| D7 | **直连优先，零握手**：单隧道客户端 = 绑定直连（预拨内网、网关直接 splice、零帧）；多隧道 = 乐观 `ATTACH`（不等确认就转发首包）；无 `ATTACH_OK`/`ATTACH_ERR` | 每新建连接省 1 个 RTT；单客户端单服务时整个系统退化成端口转发器（§3.3、§3.4） |
| D8 | **`mode=port` 端口直达**：服务端独占绑定 `bind_port`，accept 即借 work 连接搬字节，不嗅探不解析 | 端口映射类需求不该被迫走路由；这是最快路径，也是 frp `tcp` 类型的等价物（§3.7） |
| D9 | 池默认 32 / 8 / 128 | 池大小 = 并发连接数，同时也是吞吐聚合单位（Mathis：单流受 cwnd/RTT/丢包限制，多流才吃满线路）（§4.3） |
| **D10** | **UDP 隧道 = `mode=port` + `proto=udp`**：一 peer 一条 work 连接、`0x40 UDP_DATAGRAM` 中继、源地址回包、60 s 空闲回收；**不进就绪池、不做绑定直连、不回复用池** | 用最小状态覆盖 DNS/QUIC/游戏这类「小包、可丢、要源地址正确」的 UDP 需求；不引入连接状态机、不做 P2P 与拥塞控制，避免把 UDP 做成半个 QUIC（§3.8） |
| **D11** | **`local` 支持 unix socket**（`unix:/path`、绝对路径、`./x.sock`、`*.sock`），相对路径按配置文件目录解析 | 容器化/守护进程普遍只监听 unix socket；客户端用 `UnixStream` 拨号后与服务端字节泵完全共用，零额外实现（§3.9） |
| **D12** | **路径自包含**：所有默认路径锚定「二进制目录」或「配置文件目录」，**绝不使用 cwd** | 发布包可能被解压到任意目录、被任意 `cwd` 启动；用 cwd 会让配置/数据/静态产物漂移到不可预测位置（§2.2） |
| **D13** | **HTTP/3 / QUIC 不作为「稳定链路高吞吐」的隧道传输方案** | 用户态协议栈无法 `splice`、CPU 更高，稳定链路上通常不比 TCP 快；QUIC 的价值在弱网/高 RTT/连接迁移，而国内 UDP 常被限速。现有 `proto=udp` 是**无连接数据报中继**，与「QUIC 传输层」是两件事（§10） |

---

## 10. 路线图 / 备选

| 方向 | 收益 | 代价 / 风险 | 判断 |
|---|---|---|---|
| **QUIC 作为隧道传输层** | 原生多流（每流独立流控）、0-RTT 重连、连接迁移（换网不断）、丢包恢复不受其他流影响 | 用户态协议栈：无法 `splice`、CPU 更高，**稳定链路上一般比 TCP 慢**；国内 UDP 普遍限速/丢包；会重新带回多流调度复杂度 | **不作为「高吞吐」方案推进**；只在「弱网 / 高 RTT / 需要连接迁移」的明确场景单独立项，且必须先做 UDP 可达性探测 |
| **Server 端 HTTP/3（浏览器侧）** | 弱网/移动网络下首屏更平滑；与 QUIC 共用一套依赖 | 同一端口要同时听 UDP/443 与 TCP/443，防火墙放行不确定；收益集中在弱网；要再维护一套 h3 服务端 | 排在 QUIC 之后；仅 `mode=http` 有意义；未实现 |
| **UDP 隧道增强** | 多 peer 共享连接（省 work 连接）、会话迁移、可选重排/限速 | 一旦引入就趋近「自研可靠传输」，复杂度陡增 | 按需增强；默认保持 D10 的最小可用形态 |
| **ACME 自动证书** | 证书运维归零（自动签发 + 续期），`certs[]` 不再手填 PEM | HTTP-01 要 `:80` 可达；TLS-ALPN-01 与客户端入口的 ALPN 选择要定优先级与回退 | 高价值；先做 TLS-ALPN-01 + 手动上传共存 |
| **io_uring / 零拷贝** | 去掉 syscall 与缓冲拷贝开销：multishot accept + provided buffers；`send_zc` | 内核版本依赖、调试复杂、可移植性差 | **先量后改**：`splice` 已到「无用户态拷贝」，只有压测证明 syscall 是瓶颈才上 |
| **P2P 打洞（类 frp xtcp/nathole）** | 两端直连，Server 端只做信令，省中转带宽与一跳延迟 | NAT 类型多样、成功率与运维复杂度高；与「公网入口网关」定位是旁路关系；客户端要暴露监听端口 | v2 选项；`ConnFactory` 已留插槽（再实现一个「直连」工厂） |
| **连接池自适应** | 按并发水位动态调 `pool_target`（低峰收缩、高峰扩） | 需要稳定的并发观测，容易震荡 | 先做固定参数 + 借出即对账；有数据后再谈自适应 |
| **入口级限速 / PROXY protocol** | 给 `port`/`tcp`/`https` 的内网服务真实源 IP；限速保护 | 需新配置字段与契约变更 | 值得但不必须，按需做（详见 frp 审计 §7.3） |

排序：`ACME` → `P2P 打洞` → `UDP 隧道增强` → `入口级限速 / PROXY protocol`；`io_uring`、`连接池自适应`、`Server 端 HTTP/3`、`QUIC 传输` 为「有证据 / 有明确弱网场景才做」。mux 已从设计里删除（§4.8），不再回到路线图。
