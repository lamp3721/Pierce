# Pierce v1 接口契约（四方共同遵守，改动必须由 lead 更新本文件）

Pierce = 域名式内网穿透。
服务端有两类入口，**互不相通**：`tunnel_listen`（默认 `:5000`）只接受 Pierce 客户端；
`public_listen`（默认 `:80` 与 `:443`）只接受浏览器/公网流量，每个入口按连接首字节嗅探同时接 HTTP 与 HTTPS，再按 **Host / SNI** 路由到内网服务。

技术栈：Rust 数据面（**两个独立二进制**：服务端 `pierce-server`、客户端 `pierce-client`，参考 frps / frpc）、Go 控制面 `pierced`、React 控制台 `pierce-console`。

**产物与镜像是分开的**：服务端包/镜像 = `pierce-server-init` + `pierced` + `pierce-server` + 控制台产物；客户端包/镜像 = `pierce-client` 一个二进制。

> **模型与字段**：隧道与入口模型（域名路由 / 端口直连、入口单组）见 **[`docs/model.md`](model.md#model)**；隧道模型迁移与 `apply` 线格式见本文件 §3/§5。本文是字段与接口的唯一真相。

服务端进程链：`pierce-server-init`（常驻启动器）→ `pierced`（控制面）→ `pierce-server`（数据面）。

---

## 0. 进程与端口

| 进程 | 语言 | 职责 | 监听 | 归属 |
|---|---|---|---|---|
| `pierce-server-init` | Go | 常驻启动器：拉起 `pierced`、收尸/转发信号；主体退出码 76 立即重启，其它退出码同码跟退（生命绑定） | 无 | 服务端 |
| `pierced` | Go | 控制面：REST+JWT、SQLite、托管 React 产物、拉起并监督 `pierce-server` | 控制台/API `:8080` | 服务端 |
| `pierce-server` | Rust | 数据面服务端：公网入口（SNI/Host 路由）、客户端入口、连接池 | `tunnel_listen` `:5000`、`public_listen` `:80`/`:443`、控制口 unix socket | 服务端 |
| `pierce-client` | Rust | 数据面客户端：本地配置 WebUI（主配置入口）+ 出站连服务端，按隧道表拨本地目标；无配置文件也能启动 | 本地 WebUI `127.0.0.1:8081`（`--webui-listen` 可改） | 客户端 |

`pierced` 启动 `pierce-server`：
```
pierce-server --control unix:/<data_dir>/control.sock
```
客户端：
```
pierce-client --config client.toml [--webui-listen 127.0.0.1:8081]
```
没有配置文件（或读不了）也能启动：先起本地 WebUI，在页面里填 `server` / `client_id` / `token` 等；保存时写回 `--config` 指向的 TOML（若该路径是目录则写 `<dir>/client.toml`）并热生效（取消旧运行、按新配置重连，不重启进程）。
WebUI 默认只监听 **`127.0.0.1:8081`**（不暴露到局域网）。需要从别的机器配置时，用 SSH 隧道（`ssh -L 8081:127.0.0.1:8081 user@host`）或显式 `--webui-listen 0.0.0.0:8081` / 容器里由镜像的 CMD 指定（客户端镜像已带 `--webui-listen 0.0.0.0:8081`）。
读取配置的 `GET /api/config` **不再返回明文 token**：只返回 `token_set`（是否已设置）和 `token_hint`（首 4 末 4，长度 ≤8 全打码）；`POST/PUT` 里 token 为空表示「保持原值」，填新值才替换。
`pierced` 连上控制口后立即下发 `apply`（完整配置），之后配置变更再下发 `apply`。

---

## 1. 隧道线协议（TCP，客户端入口 :5000）

数据面只有一种：**pool（用了就补的连接池）**——一条 work 连接承载一条连接，无分帧、无跨连接队头阻塞、可 `splice` 零拷贝、内核公平调度。
（v1.1 起 **mux 传输已移除**，帧 0x10–0x13 保留不用；`transport` / `stream_window` 字段一并删除。）

客户端入口 `tunnel_listen`（默认 `0.0.0.0:5000`）按首字节分流，**只服务 Pierce 客户端**：
- 首字节 `0x01` → 明文 pierce 帧协议（HELLO 首帧）；
- 首字节 `0x16` → TLS，**必须** ALPN 含 `pierce/1`，否则断开；
- 其它 → 断开。

`tunnel_listen` 上的连接**永远不按 Host/SNI 路由公网流量**；公网入口见 §2。

`allow_plain_token`（服务端配置，默认 `true`，环境变量 `PIERCE_ALLOW_PLAIN_TOKEN`）决定数据面是否继续接受 **v1 HELLO**（`token` 以明文放在 HELLO JSON 里）。设为 `false` 后，这类 v1 客户端会收到 `HELLO_ERR{code:"auth_failed"}` 并断开；支持 HMAC 挑战应答的新客户端不受影响。全部客户端升级后再关闭即可。

### 1.1 帧格式（大端）
```
+--------+--------+-----------+-----------+------------------+
| type:1 | flags:1| stream:u32| length:u32| payload[length]  |
+--------+--------+-----------+-----------+------------------+
```
固定头 10 字节。`stream=0` 表示连接级帧。`DATA` 单帧 payload ≤ 32768 字节。

| type | 名称 | 模式 | 方向 | payload |
|---|---|---|---|---|
| 0x01 | HELLO | 共用 | client→server | JSON `{"magic":"PIERCE","version":2,"client_id":"home","auth":"hmac-sha256","role":"control"\|"work","client_version":"0.1.0","tunnel":"web1"}`；v2 不带 `token`（挑战应答见下两行）。v1 兼容：`{"version":1,...,"token":"..."}`，仅当服务端 `allow_plain_token=true`（默认）时接受。`tunnel` 可选：仅绑定直连模式带；`client_version` 可选：控制台「版本」列展示；`work_conns` 为已废弃兼容字段，客户端恒为 0（为 0 时序列化省略）、服务端忽略 |
| 0x02 | HELLO_OK | 共用 | server→client | JSON `{"session":"<hex16>","heartbeat_sec":15,"pool_target":64}` |
| 0x03 | HELLO_ERR | 共用 | server→client | JSON `{"code":"auth_failed"\|"bad_request"\|"too_many","message":"..."}`，随后断开。v2 版本不支持时 message 含 `unsupported version`，客户端据此降级 v1 |
| 0x04 | CHALLENGE | 共用 | server→client | JSON `{"nonce":"<32 hex>"}`；仅 v2 HELLO 后、HELLO_OK 前，nonce 连接级一次性 |
| 0x05 | AUTH | 共用 | client→server | JSON `{"mac":"<64 hex>"}`；`mac = hex(HMAC-SHA256(key=token UTF-8, msg="pierce-auth-v2\n{client_id}\n{role}\n{nonce}"))`，10s 内回复 |
| 0x14 | PING | 共用 | 双向 | 8 字节任意 |
| 0x15 | PONG | 共用 | 双向 | 原样回填 |
| 0x16 | GOAWAY | 共用 | 双向 | JSON `{"reason":"..."}`，优雅关闭整条连接 |
| 0x20 | CONFIG | 共用 | server→client（仅 control） | JSON `{"tunnels":[{"name":"web1","mode":"https","local":"127.0.0.1:8080"}],"pool_target":64,"pool_max":512,"direct":null,"update":{"version":"v1.5.0","url":"https://github.com/lamp3721/Pierce/releases/download/v1.5.0/pierce-client-v1.5.0-x86_64-unknown-linux-gnu.tar.gz","sha256":"<hex>","size":3208702,"timeout_sec":300}}`（`mode` 缺省 `https`；`pool_target`/`pool_max` 为该客户端生效值，`direct` 为 `true/false` 强制或 `null` 自动——全部由服务端控制台管理；`update` 可选，仅当服务端有未完成的下发更新指令时出现，客户端优先按它执行更新，见 §7.6） |
| 0x21 | STATS | 共用 | client→server（仅 control） | JSON `{"tunnels":{"web1":{"rx_bytes":1,"tx_bytes":1,"dial_errors":0}},"deploy":"bare\|container","target":"linux-x86_64","update":{"state":"idle\|requested\|updating\|updated\|failed","target_version":"v1.5.0","error":""}}`（`deploy`/`target` 是客户端自报的部署形态与平台，旧客户端缺省为空串；`update` 可选：客户端上报自身更新阶段，失败时带 `error`） |
| 0x30 | ATTACH | pool | server→client（work 连接上，**单向**，不等确认） | JSON `{"tunnel":"web1","mode":"https"}` |
| 0x31/0x32 | （保留，已删除 ATTACH_OK/ATTACH_ERR） | — | — | 不再使用；收到即按错模式帧处理（`GOAWAY` 断连） |
| 0x33 | NEED_WORK | pool | server→client（仅 control） | JSON `{"count":4}`，客户端立刻补建 work 连接 |
| 0x10–0x13 | （保留，v1.1 已移除 mux） | — | — | 不再使用；收到即按错模式帧处理（GOAWAY 断连） |

### 1.2 pool 模式（默认）生命周期 —— **直连优先，零握手**

**A. 绑定直连（客户端只有 1 条隧道时自动启用，或 client TOML `direct = true`）**
- 客户端 HELLO 带 `"tunnel":"web1"`；HELLO_OK 后**立即 dial local**，成功即进入「就绪池」（已绑定该隧道）。
- 网关：浏览器连接到达 → 取一条就绪 work 连接 → **直接双向转发（splice），零帧、零握手**。
- 失败（对端已关 / 写错）→ 丢弃该连接，取池中下一条重试一次（仅当首包尚未发出）；无可用则关浏览器连接。
- 补池：客户端预建 `pool_target` 条并逐条预拨 local；local 不可达则关闭并退避，不进入就绪池。
- 空闲 work 连接**不发应用层心跳、不设空闲超时**；存活交给传输层：`SO_KEEPALIVE`（30s 空闲开始探测、10s 间隔、3 次重试；非 windows/apple）让 NAT 映射保持、并在约 1 分钟内发现死对端。

**B. 乐观附着（多隧道客户端）**
- 网关取空闲 work 连接 → 写 `ATTACH{tunnel,mode}` → **不等确认，立刻转发浏览器首包**（不流水线等待）。
- 客户端收 ATTACH → 并行 dial local（超时 5s）→ dial 完成前到达的字节先缓冲（≤64 KiB）→ 成功即 flush 并双向转发；失败（dial 失败/未知隧道）→ 关闭该 work 连接（网关侧表现为 EOF 或 502）。
- **没有 ATTACH_OK / ATTACH_ERR**（0x31/0x32 保留不用）。
- 补池与借不到等待（frp 对照）：服务端空闲池不足时 control 发 `NEED_WORK{count}`（正常补池到 `pool_target`，`idle+inflight ≤ pool_max`）。**借不到 work 连接时最多等 `BORROW_WAIT_TIMEOUT`（默认 5s）**：立即发一次 `NEED_WORK`（绕过 100ms 限流）并在 pool 的 refill 通知上等待；每个新等待者都按当前等待数多要一条新连接（已 pending 的扣除，不重复发、不超 `pool_max`）。等待者超过 `BORROW_MAX_WAITERS`（256）或 `attached + idle >= pool_max` 时不等，直接失败（502 `busy`）；超时仍未拿到则 502 并计 `errors`/`borrow_timeouts`。客户端收到 `NEED_WORK{n}` 立刻补建（受 `pool_max - attached` 限制，不受失败退避影响）；`borrow_waits`/`borrow_timeouts`/`wait_ms_*` 继续按实际等待累计。
- 心跳与重连：control 每 `heartbeat_sec`(15s) PING，`max(2×heartbeat, 20s)`（默认 30s）无 PONG 判死并重连；重连退避 1s→2s→4s→5s（上限 5s）；work 连接失败退避 0.5s→1s→2s→4s→5s（上限 5s）；同 `client_id` 新 control 登录**抢占**旧连接（旧连接收 `GOAWAY{reason:"replaced"}`）；work 连接数超 `pool_max` 回 `HELLO_ERR{code:"too_many"}`。
- 所有 work 连接（空闲 / 就绪 / 已附着）**都不发应用层心跳、不设空闲超时**；存活由 TCP keepalive（30s 空闲开始探测、10s 间隔、3 次重试）负责。控制连接心跳（`heartbeat_sec` 15s、2× 判死）只用于判定客户端在线/离线，与数据连接无关。

**C. HTTP 复用**
- 路径分流（L7）已移除，域名只做整条 1:1 转发；不再有按隧道的 HTTP keep-alive 复用池。明文与 TLS 直通都是一条用户连接借一条 work 连接，随连接结束关闭；keep-alive 由浏览器↔内网端到端保持。

### 1.3 已移除：mux 传输

v1.1 删掉了 mux 实现（一条连接多路复用）：它带来跨连接队头阻塞、大文件饿死小请求、两端用户态分帧拷贝，而我们的场景用连接池就能覆盖并发。
保留 0x10–0x13 帧号不再分配；`transport` / `stream_window` 配置字段已删除。

### 1.4 为什么默认 pool（结论，细节见 docs/archive/design.md）
frp 的 `transport.poolCount` 只在 `tcpMux=false` 时生效（`client/connector.go:141-149`：有 muxSession 时 `Connect()` 直接 `OpenStream()`）；而 frp 的 HTTP 代理每个请求都取一条 work 连接、由客户端现拨内网（`server/proxy/proxy.go:154`、`server/proxy/http.go:109`），内网侧不复用连接。
我们默认 pool 的理由：① 无跨连接 TCP 队头阻塞（丢包只影响一条请求，mux 会把整页 30 个请求一起卡住）；② 大文件下载与页面请求互相不排队（mux 需自研公平调度才能避免饿死）；③ 1:1 裸转发可 splice 零拷贝，mux 两端都要用户态拷贝与分帧；④ 连接池预热带 keep-alive 复用，握手成本为 0；⑤ 一条连接死只影响一条请求。mux 保留给「海量小客户端 / 连接数受限」场景。

---

## 2. 公网入口（public_listen，默认 :80 / :443）

<a id="entry-model"></a>

原则：**Server 端只做「嗅探 → 路由 → 搬字节」**，默认**不解析 HTTP**，也**永不终止业务 TLS**。域名/端口模型与入口分流的完整语义见 **[`docs/model.md`](model.md#model)**（唯一说明），本节是字段与接口侧契约。

接入后按首字节分类：
- `0x16` → TLS：解析 ClientHello 取 **SNI** 与 **ALPN**。
  - ALPN 含 `pierce/1` → **隧道接入**：同一端口兼作隧道入口，TLS 之内跑 §1 协议（这是隧道传输层 TLS，与业务 TLS 无关）。
  - 否则按 SNI 找该域名的 **domain** 记录：有 `tls_upstream` → **原样直通**（端到端加密，证书在内网）；没有则**直接断开**。
- 其它 → 明文 HTTP：读请求行与 `Host` 后找该域名的 **domain** 记录：
  - 命中 domain → 原样转发字节到 `upstream`。
  - 不匹配 → `404` 中文页（写明 Host 与控制台地址）。
- 都不匹配 → 明文 HTTP 回 `404`；TLS 直接断开。

### 公网入口（单组）

公网入口只有一个地址列表 `public_listen`（默认 `["0.0.0.0:80", "0.0.0.0:443"]`，同一端口既接 HTTP 也接 HTTPS，按首字节嗅探）；**入口不按协议分组**，模型与理由见 [`docs/model.md`](model.md#entry)。兼容读入：`[public] listen` 等价 `public_listen`；v3.2 的 `[public] http/https` 与平铺 `public_http_listen` / `public_https_listen` 合并进 `public_listen`（并集、去重、保序）并 warn。运行时端口不得与 `tunnel_listen` / 控制台 `listen` 冲突。

### 域名与端口（`tunnels[].kind`）

只有两条记录：域名路由 `kind=domain` 与端口直连 `kind=port`。没有证书、没有 TLS 终止、没有模式、没有入口类型、没有出站协议。

| kind | 字段 | 语义 |
|---|---|---|
| `domain` | `domains`（必填）、`upstream`（必填）、`tls_upstream`（可选） | 明文 HTTP 按 `Host` 整条转发到 `upstream`；TLS 按 SNI **原样直通**到 `tls_upstream`，不解密 |
| `port` | `bind_port`（必填，1–65535）、`bind_addr`、`proto`（`tcp`\|`udp`）、`upstream` | 独占绑定公开端口，accept 即搬字节；不参与 SNI/Host 路由 |

domain 字段：

| 字段 | 说明 |
|---|---|
| `domains` | 必填；忽略大小写、去端口、支持 `*.example.com`（最长后缀优先，通配按字面比较） |
| `upstream` | 必填；明文 HTTP 的上游，`host:port` 或 `unix:/path` |
| `tls_upstream` | 可选；TLS 直通的上游，`host:port` 或 `unix:/path`；不写 = 该域名不支持 TLS（收到 TLS 直接断开） |
| `upstream_max` | 可选；本隧道的 L7 上游并发配额，1–1024；不写 = 使用数据面默认 128（`PIERCE_UPSTREAM_MAX_PER_TUNNEL`） |

> **端口选择与证书已移除**：`ports`、`http`/`https` 块、`backend`/`tls_verify`/`tls_sni`、`certs`/`default_cert` 全部不存在。请求体带非空 `ports` 返回 `400 ports_removed`；带旧 site 形状返回 `400 invalid_request`。v3.2 遗留的 `ports` 在启动迁移时清空。

约束与校验：
- **同一域名只能属于一条 domain 记录**（忽略大小写、去端口、通配按字面比较；精确与通配分别判定）。冲突返回 `409 conflict`，message 点名占用者的**设备名 + 隧道名**；更新时排除自身。
- 请求体带非空 `paths` → `400 paths_removed`（域名只整条转发到一个上游）；非空 `enabled` 忽略并 `warn`（隧道存在即生效）。
- 旧 site 形状（`http`/`https` 块、`backend`/`tls_verify`/`tls_sni`、`mode`/`local`/`path_prefix`）不再接受：`400 invalid_request`。

### 直通规则
- 明文上游默认 1:1 直通：每条浏览器连接借一条 work 连接，之后**双向裸字节转发**（Linux 优先 splice），不改写任何字节；keep-alive 端到端保持。
- TLS 直通（`tls_upstream`）：读 SNI 命中域名后借一条 work 连接，裸字节转发，**不解密**，证书来自内网。
- 无请求体的幂等请求（GET/HEAD）遇流已死重试一次；101 Upgrade 后该连接退化为裸字节转发。

### `kind=port`（端口映射，独占端口）

- 服务端为该隧道**独占绑定**一个公开端口 `bind_port`（1–65535，缺省监听 `0.0.0.0`，可用 `bind_addr` 指定某个地址）。**不嗅探、不解析、不路由**：accept 到连接 → 借一条 work 连接 → 双向裸字节转发（splice）。这是全系统最快的一条路径。
- `port` 隧道**不参与**公网入口的 SNI/Host 路由；`bind_port` 与入口地址 / 其它隧道端口冲突时，该隧道 `bind_failed`，**不影响**其它隧道。
- **保留端口**：`tunnel_listen`、`public_listen` 里的**所有**地址端口 + 控制台 `listen` 端口，自动推导；`kind=port` 不能占用——API 创建/修改直接 `400 port_reserved`。从列表里删掉某地址，它的端口立刻释放。若绕过 API 下发，`port_errors` 回报 `port_reserved: <port> 是入口地址或控制台端口（tunnel_listen/public_listen/listen 保留），port 模式不能占用`。
- `upstream` 是客户端拨号目标，支持 `host:port`（如 `127.0.0.1:80`、`127.0.0.1:22`）或 `unix:/path`（客户端侧用 UnixStream 连接本地 Unix socket）。
- `proto`（可选，默认 `tcp`）：`tcp` 走 TCP 1:1 端口映射；`udp` 走 UDP 中继。
  - UDP 中继帧：写侧一律用 **`0x41 UDP_DATAGRAM_BIN`**，payload = `[u16 addr_len BE][addr "ip:port"][原始字节]`（server→client 的 `addr` 是公网 peer `src`，client→server 是回包目标 `dst`），不再走 base64/JSON 信封。
  - 读侧兼容旧 `0x40 UDP_DATAGRAM`（`{src|dst, data(base64)}`）；旧客户端不发新帧也能被新端读取，新端写侧只用新帧。
  - 客户端按公网 peer 各建一条 connected UDP socket，收发彻底解耦（不再 send 后等第一个回包）；peer socket 上限 4096，超限丢新 peer 并打日志计数；peer 会话仍随服务端 60 s idle 回收。
- `apply` 热生效：新增/删除隧道或改 `bind_port` → 关旧监听、开新监听，**在途连接不断**。
- 绑定失败（端口占用 / 无权限 <1024 / 非法端口）→ `apply` 仍返回 `ok:true`，但在 `port_errors` 里回报；该隧道统计 `online:false, error:"bind_failed: ..."`（见 §3）。
- 统计：字节、并发连接数；`requests` 记 0。
- 可选限制：`ServerConfig.port_range`（如 `"10000-20000"`）非空时，`bind_port` 必须落在范围内，否则 `port_errors` 回报 `port_not_allowed`。

### 入口列表（tunnel_listen / public_listen）

入口是**两个地址列表**，用途严格分开：

| 列表 | 默认 | 只接受 | 行为 |
|---|---|---|---|
| `tunnel_listen` | `["0.0.0.0:5000"]` | Pierce 客户端 | 首字节 `0x01` → 明文 pierce 帧；`0x16` → TLS 且 ALPN 必须含 `pierce/1`；其它断开。**不路由任何公网流量。** |
| `public_listen` | `["0.0.0.0:80", "0.0.0.0:443"]` | 浏览器/公网 | `0x16` → 按 SNI 走站点模型；其它 → 按明文 HTTP 的 `Host` 路由；不匹配 `404`。同一端口两种协议都接。 |

- 每个列表内的地址行为一致；**同一地址不得同时出现在两个列表**（校验直接报错）。
- `tunnel_listen` 不能为空；`public_listen` 可以为空 `[]`（纯隧道服务器，不占 80/443）。
- 任何地址都不得与控制台 `listen` 端口冲突。
- **绑定是尽力而为（best-effort）**：单地址绑定失败不阻断 `apply`，错误进快照 `server.entry[].error` 并在控制台可见；全部失败也不阻断（控制台仍可改配置）。
- `8443` / `7000` 不再是默认端口，也不再有任何特殊含义：需要就自己加进对应列表。

### 快路径硬要求（“用尽一切办法加快传输速度”）
1. **零握手**：绑定直连 = 0 帧直通；多隧道 = 乐观 ATTACH，不等确认即转发首包。
2. **零拷贝**：Linux 上双向 `splice(2)`（网关：浏览器 socket ↔ work 连接；客户端：work 连接 ↔ local socket），不经用户态缓冲；非 Linux 用 `copy_buf` + 64 KiB 复用缓冲。
3. **socket 调优**：`TCP_NODELAY`、`TCP_QUICKACK`、listen backlog ≥ 4096、`SO_REUSEPORT` 每核一个 accept loop；不写死 SO_SNDBUF/RCVBUF（交给内核自动调优）。
4. **TLS**：隧道传输层 TLS 1.3 + session tickets；业务 TLS 只做 SNI 直通（不解密），明文入口只宣告 `http/1.1`；可选 kTLS（路线图，让加密连接也能 splice）。
5. **不在数据路径上的东西**：不做 HTTP 解析（默认）、Go 控制面不碰字节、统计用原子计数不拿锁、空闲连接不预分配缓冲。
6. **池预热**：启动即建满 `pool_target`；客户端补池与业务转发并行。

### 性能硬要求（“网页打开快”）
- `TCP_NODELAY` 全开；读写缓冲 ≥ 64 KiB 并复用（bytes 池）；大流量用 `copy_buf` / vectored / splice。
- 并发请求的 work 连接选择：取空闲/复用连接（每条连接同一时刻只承载 1 个请求）。
- TLS 会话复用开启（session cache / tickets），减少重复握手。
- 响应体**不整包缓冲**，边收边发；请求体同样流式。
- 工作连接预热：客户端启动即建满 pool，新连接/新请求不付建连 RTT。

---

## 3. 控制口（unix socket，NDJSON，Go ↔ Rust）

一行一个 JSON。

**Go → Rust**
```json
{"op":"apply","config":{ ...ServerConfig... }}       → {"ok":true,"op":"apply","port_errors":{"nas-ssh":"bind_failed: address in use"}}
{"op":"stats"}                                        → {"ok":true,"stats":{ ...StatsSnapshot... }}
{"op":"ping"}                                         → {"ok":true,"pong":true}
{"op":"shutdown"}                                     → {"ok":true}
```
失败：`{"ok":false,"op":"apply","error":{"code":"...","message":"..."}}`

`apply` 是**同步确认**：Go 写入后等待 `op=apply` 回执（3s 超时），写接口据此返回真实结果，不再“先 200 再丢配置”。规则：

- 数据面离线（控制连接为 nil）：仍不报错（配置已落库），但置脏标记 `needsApply`；
- 新连接建立时先发 `apply`（全量配置），发成功即视为补发完成并清脏标记；
- 回执超时（`data plane did not acknowledge apply within 3s`）、回执 `ok:false`（带 `code`/`message`）、或 apply 刚发出连接就断开，都算未确认：置脏标记并向写接口返回错误。

结果对外暴露在 `GET /api/overview` 的 `server.apply`（见 §4）：`{ok,pending,error,port_errors,at}`。

**Rust → Go（主动推送，每 2s）**
```json
{"event":"stats","stats":{ ...StatsSnapshot... }}
{"event":"log","level":"info","msg":"..."}
```

### ServerConfig
```json
{
  "tunnel_listen": ["0.0.0.0:5000"],
  "public_listen": ["0.0.0.0:80", "0.0.0.0:443"],
  "pool_target": 64,
  "pool_max": 512,
  "reuse_max": 64,
  "heartbeat_sec": 15,
  "allow_plain_token": true,
  "clients": [{"id":"home","token":"<随机 32 字节 hex>",
               "pool_target":64,"pool_max":512,"direct":null,
               "update":{"version":"v1.5.0","url":"https://github.com/lamp3721/Pierce/releases/download/v1.5.0/pierce-client-v1.5.0-x86_64-unknown-linux-gnu.tar.gz","sha256":"<hex>","size":3208702,"timeout_sec":300}}],
  "tunnels": [
    {"kind":"domain","name":"nas","client_id":"home",
     "domains":["nas.example.com"],"local":"127.0.0.1:80",
     "tls_upstream":"127.0.0.1:8443"},
    {"kind":"port","name":"nas-ssh","client_id":"home",
     "bind_port":2222,"bind_addr":"0.0.0.0","proto":"tcp","local":"127.0.0.1:22"}
  ],
  "port_range": ""
}
```
`tunnel_listen` / `public_listen` 是两个地址数组（见 §2），Go 直接按 settings 下发，不再做 ingress 开关解析。`allow_plain_token` 来自 `pierced.toml`（`PIERCE_ALLOW_PLAIN_TOKEN`，不是控制台设置项），决定数据面是否继续接受 v1 明文 token HELLO。`clients[]` 可选 `pool_target` / `pool_max`（`number|null`，`null` = 继承全局）与 `direct`（`bool|null`，`null` = 自动判定，`true/false` = 强制开/关绑定直连；控制台「客户端」页管理）。`clients[].update` 可选：仅当该客户端有一条尚未完成的服务端下发更新指令（`requested`/`updating`）时出现，字段固定为 `version`/`url`/`sha256`/`size`/`timeout_sec`；客户端完成（版本等于 `version`）、上报失败或超时后该字段不再下发。`port_range` 可为 `null` 或缺省。`apply` 必须**热生效**：新增/删除/改入口地址、端口、域名都无需重启进程。

`tunnels[]` 是路由条目（见 `docs/model.md` §4）：一条 domain 就是一条——`kind=domain`、`domains`、`local`（明文上游）与可选 `tls_upstream`；端口映射保持单条 `kind=port`，带 `bind_port`/`bind_addr`/`proto`/`local`。线路由**不带 `side`/`backend`/`ports`/`paths`/`enabled`/证书字段**：域名路由在所有已绑定的 `public_listen` 端口上生效。数据面按条目名回报统计（与隧道名一致）。客户端视图**不单独下发**：数据面从同一份路由条目自行生成 `{name, local}`。

### StatsSnapshot
```json
{
  "ts": 1767225600,
  "uptime_sec": 1234,
  "entry": [
    {"addr": "0.0.0.0:5000", "role": "tunnel", "listening": true,  "error": ""},
    {"addr": "0.0.0.0:80",   "role": "public", "listening": true,  "error": ""},
    {"addr": "0.0.0.0:443",  "role": "public", "listening": false, "error": "bind_failed: address in use"}
  ],
  "relay": {
    "splice_mode": "auto",
    "splice_enabled": false,
    "pipe_capacity": 8192,
    "splice_conns": 0,
    "copy_conns": 1234
  },
  "active_streams": 3,
  "rejected": 0,
  "clients": {
    "home": {"online": true, "remote_addr":"1.2.3.4:5555", "connected_at":1767225000,
             "work_conns":4, "idle_conns":3, "ready_conns":0, "reuse_conns":2,
             "borrow_hits":1280, "borrow_waits":3, "borrow_timeouts":0,
             "wait_ms_avg":0.8, "wait_ms_max":4.2, "version":"0.1.0",
             "deploy":"bare", "target":"linux-x86_64",
             "update":{"state":"updating","target_version":"v1.5.0","error":""}}
  },
  "tunnels": {
    "web1": {"rx_bytes":1024,"tx_bytes":2048,"requests":12,"errors":0,"busy":0,"active_streams":1,"online":true,"error":"",
             "reuse_hits":199,"reuse_misses":1,"splice_conns":0,"copy_conns":12,
             "waiters":0,"wait_ms_max":0,"wait_timeouts":0,"starve_events":0,"starved":false,"starve_since_ms":0},
    "nas-ssh": {"rx_bytes":0,"tx_bytes":0,"requests":0,"errors":0,"busy":0,"active_streams":0,"online":false,"error":"bind_failed: address in use",
                "reuse_hits":0,"reuse_misses":0,"splice_conns":0,"copy_conns":0,
                "waiters":0,"wait_ms_max":0,"wait_timeouts":0,"starve_events":0,"starved":false,"starve_since_ms":0}
  }
}
```
`rx_bytes` = 从浏览器/公网收进；`tx_bytes` = 发回公网。

- `rejected`（快照顶层）= 累计因下游连接上限（`max_public_conns`）被拒的公网连接数（不摊进 relay/隧道计数）。
- `busy`（每隧道）= 该隧道因每隧道上游配额耗尽而返回 **503** 的次数（与 `errors` 分开计，`502` 仍只记 `errors`）。
- `waiters` = 该隧道当前等 work 连接的请求数；`wait_ms_max` = 已观察到的最大等待毫秒。
- `wait_timeouts` = 该隧道累计 borrow 超时次数；`starve_events` = 累计连接池饥饿事件数。
- `starved` = 该隧道最近处于饥饿状态：有请求等待超过 **2×borrow 超时（默认 10s）**，或发生过 borrow 超时；`starve_since_ms` = 最久等待者已经等了多少毫秒（没有等待者时 = 最近一次超时的等待时长，成功借到连接后清零）。
- 以上五个字段（连同 `busy`/`rejected`）都允许缺省：旧数据面不发时按 `0`/`false` 处理，控制台照常渲染。

`stats.tunnels` 的键是**路由条目名**（与隧道名一致）；没有 `#https` 后缀，也不需要归并。

---

## 4. REST API（Go，前缀 `/api`，JSON，除 `/api/health` 与登录外都要 `Authorization: Bearer <jwt>`）

错误统一 `{"error":{"code":"...","message":"..."}}` + 合适状态码（400/401/404/409/500）。

| 方法 | 路径 | 请求 | 响应 |
|---|---|---|---|
| POST | `/api/auth/login` | `{username,password}` | `{token, user:{username}}` |
| GET | `/api/auth/me` | | `{user:{username}}` |
| GET | `/api/overview` | | 见下 |
| GET | `/api/stats/history` | `?hours=24\|168\|720&tunnel=<name>` | 历史流量小时桶（见 §7.8） |
| GET | `/api/tunnels` | | `{tunnels:[Tunnel]}` |
| POST | `/api/tunnels` | Tunnel 输入（`kind=domain` 或 `kind=port`，见 `docs/model.md` §1；旧 site 形状 → 400；非空 `ports` → 400 `ports_removed`） | `Tunnel` 201（可选 `port_errors`，见下） |
| PUT | `/api/tunnels/{id}` | Tunnel 输入 | `Tunnel`（可选 `port_errors`） |
| DELETE | `/api/tunnels/{id}` | | 204 |
| GET | `/api/clients` | | `{clients:[Client]}` |
| POST | `/api/clients` | `{name}` | `{client:Client, token:"..."}` 201（token 只此一次返回） |
| PUT | `/api/clients/{id}` | `{pool_target?:number\|null, pool_max?:number\|null, direct?:boolean\|null}` | `{client:Client}` 200；null/缺省 = 继承全局 / 自动；保存即 `apply` 下发 CONFIG |
| POST | `/api/clients/{id}/update` | | 下发客户端更新：202 `{version, requested, skipped}`；在线客户端是容器部署 → 409 `container_deploy`（message 说明更新镜像重建容器）；target 不匹配 → 400 `target_mismatch`（message 点名两侧 target）；`update_dir` 为空/无本 target 包 409 `update_disabled`；base 为回环/未指定 409 `update_base_unreachable`；其它本地包错误 502 `client_package_failed` |
| POST | `/api/clients/update` | 可选 `{ids?:string[]}`（缺省 = 全部在线客户端） | 202 `{version, requested, skipped:[{id,reason,message}]}`：在线容器 `container`、target 不一致 `target_mismatch`、离线 `offline`、显式 id 不存在 `not_found`，每条都带说明；错误码同 `/api/clients/{id}/update` |
| DELETE | `/api/clients/{id}/update` | | 取消未开始的指令 204；客户端已开始更换 409 `update_in_progress` |
| DELETE | `/api/clients/{id}` | | 204 |
| GET | `/api/settings` | | `{settings:Settings}` |
| PUT | `/api/settings` | Settings 的子集（缺省字段不变） | `{settings:Settings}`，保存后立即 `apply` 热生效 |
| GET | `/api/version` | | `{version:VersionStatus}`（本地安装状态） |
| POST | `/api/auth/password` | `{old_password,new_password}` | 204 |
| GET | `/api/logs` | `?limit=&level=&since=`（limit 默认 200、上限 2000；level = debug\|info\|warn\|error，按「>="过滤；since = Unix 秒） | `{lines:[{ts,level,source,msg}]}`，按时间正序（受保护） |
| GET | `/api/logs/follow` | `?level=` | SSE，`event: log`（data = 单行 `{ts,level,source,msg}`）：先回放最近 200 行，之后实时推送，20s 一次注释心跳（受保护） |
| GET | `/api/events` | | SSE，`event: stats`（data = Overview，每 2s）与 `event: version`（data 同 `GET /api/version`，状态变化时推送） |
| GET | `/api/health` | | `{ok:true}` |

写接口（隧道 / 客户端 / 设置的创建、修改、删除）保存后立即 `apply` 并**等数据面确认**：

- 数据面离线：不算失败，仍返回 200/201/204（配置已落库，重连自动补发）；
- 数据面连上但未回执/回执 `ok:false`：`502` + `{"error":{"code":"apply_failed","message":"配置已保存，但数据面未确认生效：…"}}`；
- 回执里的 `port_errors` 非空**不算失败**：仍 200/201，隧道写接口响应体额外带 `port_errors:{隧道名:原因}`（其余接口看 `server.apply.port_errors`）。

公开路由（**不带 JWT**，客户端下载更新包用）：

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/update/manifest.json` | 由 `update_dir` 里的发布包实时生成 manifest（§7.1 schema），不落盘；无包 → 404 |
| GET | `/update/{path}` | 提供 `update_dir` 内的 `.tar.gz` / `.json` / `.txt`；拒绝 `..`、绝对路径与其它扩展名，越界或不存在的文件 → 404 |

```ts
Tunnel = { id:string, name:string, client_id:string, kind:"domain"|"port",
           created_at:number, updated_at:number,
           domains:string[],                                  // kind=domain；kind=port 为 []
           upstream?:string,                                  // domain 明文上游 / port 拨号目标
           tls_upstream?:string,                              // domain 的 TLS 直通上游（无则不支持 TLS）
           upstream_max?:number,                              // domain 的 L7 上游并发配额覆盖（缺省 128）
           bind_port?:number, bind_addr?:string, proto?:"tcp"|"udp",   // kind=port
           stats?:{rx_bytes:number,tx_bytes:number,requests:number,errors:number,busy:number,active_streams:number,online:boolean,
                   error:string,reuse_hits:number,reuse_misses:number,splice_conns:number,copy_conns:number,
                   waiters:number,wait_ms_max:number,wait_timeouts:number,starve_events:number,starved:boolean,
                   starve_since_ms:number} }
```
一条路由一行，`stats` 与写接口响应的 `port_errors` 直接用隧道名。
Client = { id:string, name:string, online:boolean, remote_addr:string, connected_at:number|null,
           work_conns:number, idle_conns:number, ready_conns:number, reuse_conns:number,
           borrow_hits:number, borrow_waits:number, borrow_timeouts:number,
           wait_ms_avg:number, wait_ms_max:number, version:string, created_at:number,
           deploy:string, target:string,   // 客户端上报的部署形态（container|bare）与 target；旧客户端为空串
           pool_target:number|null, pool_max:number|null, direct:boolean|null,   // 每客户端下发覆盖（null = 继承全局 / 自动）
           update?:{state:"idle"|"requested"|"updating"|"updated"|"failed",
                    target_version:string, error:string,
                    requested_at:number, updated_at:number} }   // 服务端下发更新指令状态（无记录时省略）
Cert   = { id:string, domain:string, not_after:number|null, created_at:number }
Settings = { tunnel_listen:string[], public_listen:string[],
             pool_target:number, pool_max:number, reuse_max:number,
             port_range:string, heartbeat_sec:number,
             update_dir:string,        // 更新包目录（上传落盘 + 客户端下载源；绝对路径）
             update_base_url:string,   // 对外基础 URL，可空（空 = 按请求 scheme+Host 推导）
             update_keep_backups:number }  // 二进制备份个数，0–10
VersionStatus = { state:"idle"|"installing"|"updated"|"failed"|"rolled_back",
                  stage?:"validating"|"installing"|"restarting"|"pushing",  // 进行中阶段；终态清空
                  current_version:string,
                  latest_version:string,          // update_dir 里本 target 的最新 server 包
                  latest_client_version:string,   // update_dir 里最新的 client 包
                  last_updated_at:number, last_error:string, note:string }
Overview = { server:{uptime_sec:number,
                     entry:[{addr:string, role:"tunnel"|"public", listening:boolean, error:string}],
                     relay:{splice_mode:"auto"|"force"|"off",splice_enabled:boolean,pipe_capacity:number,splice_conns:number,copy_conns:number},
                     apply:{ok:boolean, pending:boolean, error:string,
                            port_errors:{[tunnel_name:string]:string}, at:number},   // 最近一次 apply 的结果（at = Unix 秒，0 = 尚未 apply 过）
                     clients_online:number, clients_total:number, tunnels_total:number,
                     tunnels_enabled:number, active_streams:number, rejected:number, rx_bps:number, tx_bps:number},   // tunnels_enabled 恒等于 tunnels_total（没有停用状态）
             totals:{rx_bytes:number, tx_bytes:number, requests:number, errors:number},
             series:[{t:number, rx_bps:number, tx_bps:number, reqs:number}],   // 最近 60 点，2s 间隔
             tunnels:[Tunnel] }
```

静态资源：`GET /` 及非 `/api` 路径返回 `web/dist`（SPA 回退 index.html）。

**配置的唯一入口是控制台**：`pierced.toml` 只放启动所需的最小项（`listen`、`data_dir`、`rust_bin`、`web_dir`、首次启动的 `admin_*`）；
其余运行参数（`tunnel_listen`、`public_listen`、池参数、`port_range`、`heartbeat_sec`、以及更新设置 `update_dir`/`update_base_url`/`update_keep_backups`）在控制台「设置」里改，写 SQLite 后立刻生效：前一组热 `apply` 到数据面，更新设置直接 `Configure` 到本地安装器。
`pierced.toml` 里的同名字段只作为首次启动的默认值（settings 表为空时采用）。

---

## 5. 配置文件

> `pierced` 不传 `--config` 也能启动：首次启动会在默认路径（`./pierced.toml`，或 `PIERCE_CONFIG` 指定的路径）自动生成带中文注释的默认配置（`Default()` 叠加 `PIERCE_*` 后的值，权限 600）。**已存在的文件永远不会被覆盖或重写**；Docker 镜像里预置的 `/etc/pierce/pierced.toml` 同样原样保留。

### 路径解析规则（发布包自包含，不依赖工作目录）

发布包布局：`pierced`、`pierce-server`、`web/`、`pierced.toml.example` 全在同一个解压目录。所有默认路径都落在**这个目录内**，与当前工作目录（cwd）无关：

| 路径 | 基准目录 | 默认 |
|---|---|---|
| `--config` 相对路径 / 未传 / `PIERCE_CONFIG` 相对路径 | `pierced` 可执行文件所在目录（`os.Executable()` 解析符号链接后取目录） | `<exeDir>/pierced.toml` |
| `data_dir` 相对路径 | **配置文件所在目录** | `./data` → `<configDir>/data` |
| `web_dir` 相对路径 | 同上 | `./web` → `<configDir>/web` |
| `rust_bin` 相对路径 | 同上 | `./pierce-server` → `<configDir>/pierce-server` |

- 绝对路径一律原样使用（显式配置优先）；不会因为 cwd 不同而改写到别处。
- `rust_bin` 的绝对路径若不存在，只在 `pierced` 同目录找同名文件（`basename`），找到就用并打 `warn`（说明配置值与实际路径）；仍找不到则启动失败，错误同时给出配置值和同目录尝试的完整路径。**不会去其它目录搜索。**
- 默认配置（无 `--config`、无 `PIERCE_CONFIG`）只写到 `<exeDir>/pierced.toml`；已存在则永不覆盖。
- 交给数据面前统一转绝对路径，避免子进程工作目录不同导致找不到文件。

开发仓库里 `go/pierced.toml` 用相对路径（`../rust/target/release/pierce-server`、`../web/dist`），它们按该文件所在的 `go/` 解析，与发布包规则一致。

### 隧道模型迁移（自动、幂等、留痕）

`tunnels` 表现有两个原语：`kind=domain|port`。启动时（`store.Open` 之后、API 起来之前）执行一次迁移，把 v2 行与已移除的 v3 site 行转成 domain/port，规则见下表：

| 现在 | 迁移成 |
|---|---|
| v2 `mode=port` / 已是 `kind=port` | `kind=port`，`upstream=local`（`bind_port`/`bind_addr`/`proto` 原样） |
| v2 `mode=http` | `kind=domain`：`upstream=local`；旧 `path_prefix` 丢弃并 `warn`（路径分流已移除） |
| v2 `mode=https`（边缘终止） | `kind=domain`：`upstream=local`；`warn` 提示 TLS 终止已移除，需要 HTTPS 请写 `tls_upstream` 或用端口映射 |
| v2 `mode=tcp`（SNI 直通） | `kind=domain`：`tls_upstream=local`（无明文上游） |
| 现有 site 的 `http` 块 | `kind=domain`：`upstream` 保留；旧 `paths` 清空并记录条数 |
| 现有 site 的 `https backend=tls` | `tls_upstream`，与同域的 http 合并成一条 |
| 现有 site 的 `https backend=plain` | **丢弃**并 `warn`：HTTPS 请在内网服务启用 TLS 后写 `tls_upstream`，或用端口映射 |
| 只有 `https(plain)` 的 site | 删除并 `warn`（无法在不终止的前提下保留） |
| 同域多条互补记录（http + tcp） | 合并成一条 domain；冲突（同域不同上游）保留先迁移者，另一条删除并 `warn` |
| 旧 `enabled=false` 的隧道 | 删除并 `warn`（列出名称：停用状态已移除，需要恢复请重建） |
| 证书 / `default_cert` | 停止使用；`data_dir/certs` 文件保留不删，API/快照不再涉及 |

- 每条迁移写一行日志（迁移/合并/丢弃/删除各一条）；遗留 `ports` / `paths` 一并清空并记录条数。
- 只跑一次：成功后把 `settings.schema_version` 写成 `5`；后续启动看到版本号且没有残留旧形状就跳过。迁移中断留下的旧行会重跑修复，已转换的行不会被二次转换。
- 迁移完成后行不再写 `mode`/`local`/`path_prefix`（更新时也会清空这三列）。

### `go/pierced.toml`（`pierced --config`，字段也支持同名环境变量 `PIERCE_*`）
```toml
listen          = "0.0.0.0:8080"   # 控制台 + API
data_dir        = "./data"          # SQLite、控制口 socket、更新包等运行数据
rust_bin        = "./pierce-server"
tunnel_listen   = ["0.0.0.0:5000"]              # 客户端接入（只收 pierce 客户端）
admin_user      = "admin"
admin_password  = "admin123"        # 首次启动写入 SQLite（bcrypt），之后改密码走 API
pool_target     = 64
pool_max        = 512
reuse_max       = 64            # 每隧道复用连接上限（旧名 http_idle_per_tunnel 仍可读，warn 后按新名生效）
port_range      = ""            # kind=port 允许的端口范围（如 "10000-20000"，留空 = 不限制）
heartbeat_sec   = 15
web_dir         = "../web/dist"

# 公网入口：同一端口 http/https 都接（按首字节判定）
public_listen = ["0.0.0.0:80", "0.0.0.0:443"]

# 是否继续接受 v1 明文 token HELLO（旧客户端兼容，默认 true）
allow_plain_token = true

# 更新配置（控制台上传的更新包落盘到这里；键名去掉 update_ 前缀。
# 旧的平铺 update_* 键仍向后兼容，同一项两处都写时本表优先并打 warn）
[update]
dir               = "./update"   # 更新包目录（上传落盘 + 客户端下载源）；留空 = 关闭
base_url          = ""           # 对外基础 URL；留空按请求 scheme+Host 推导
keep_backups      = 1            # 保留多少版 .bak，0-10
```

> **池设置收口**：`pool_low` 已删除（只作为早期水位提示，实际补池按 `pool_target` 对账，旧值一律忽略，不报错）。`http_idle_per_tunnel` 改名为 `reuse_max`（每隧道复用连接上限，默认 64）：TOML / `PIERCE_*` / SQLite settings / JSON 全部用新名，下发给数据面的 `ServerConfig` 也用 `reuse_max`；旧键读取时接受并打一条 `warn`、写回一律新名（两者同时存在时新名优先），不存在任何迁移报错。

### 从 v2.0 旧入口配置迁移（v2.1 破坏性变更）

旧字段 `gateway_listen` / `ingress_enabled` / `ingress_http_listen` / `ingress_https_listen` 与旧的**字符串** `tunnel_listen` 已删除。升级时 `pierced` 会自动迁移一次（TOML / `PIERCE_*` / SQLite settings 三处同规则、幂等、迁完删旧键），并打 `warn`：

| 旧值 | 迁移后 |
|---|---|
| 旧 `tunnel_listen`（如 `0.0.0.0:7000`） | **不沿用**，换成新默认 `["0.0.0.0:5000"]`；warn 提示把客户端 `server` 改成 `<host>:5000` |
| `gateway_listen`（如 `0.0.0.0:8443`） | 并入 `public_listen`；warn 提示「若仍有客户端用 `tls=true` 连该端口，请把它加入 `tunnel_listen` 或把客户端改到 5000」 |
| `ingress_enabled=true` 时的 `ingress_http_listen` / `ingress_https_listen` | 并入 `public_listen`；`ingress_enabled=false` 时不并入 |

迁移后**旧键不再生效**；新风格数组若已存在则优先，旧键只被删除。

### `pierce-client` 的 TOML（接入信息 + 服务端下发的运行配置）
- **接入信息（bootstrap，本地 WebUI 唯一编辑的部分）**：`server`、`client_id`、`token`、`auth`、`tls`、`ca_file`；客户端更新由服务端下发，本地只保留 `update_keep_backups`（替换后保留的备份数）。旧配置里的 `update_url` / `update_interval_sec` / `update_timeout_sec` 会被忽略。
- **WebUI 的 token 展示**：`GET /api/config` 不再返回明文 token，只回 `token_set`（是否已设置）与 `token_hint`（首 4 末 4，长度 ≤8 全打码）；页面 token 为密码框，`PUT` 空串表示保留原值，显式清空用 `clear_token:true`。配置文件与 `update_state.json` 等写盘文件为 0600。WebUI 默认监听 `127.0.0.1:8081`，远程配置请用 SSH 隧道或显式 `--webui-listen`。
- **运行配置（服务端所有、下发并写回）**：`[[tunnels]]`、`pool`、`pool_max`、`direct`——客户端收到 `CONFIG` 后热生效，并原子写回本文件；断线/重启时用文件里上次下发的值兜底。本地 WebUI 不再编辑这些字段（只读展示）。
```toml
server    = "127.0.0.1:5000"   # 服务端 tunnel_listen 端口；tls = true 时走 TLS + ALPN pierce/1
client_id = "home"
token     = "..."
auth      = "hmac"       # hmac（v2 挑战应答，默认）/ token（v1 明文 token）
tls       = false        # true 时用 TLS 连接 server，ALPN 声明 pierce/1
# ca_file = "/path/ca.pem"  # 可选：校验服务端证书（缺省不校验，适配自签）
pool      = 64           # 空闲池目标
pool_max  = 512
# direct  = false         # 可选：强制/关闭绑定直连（缺省自动判定）
# 客户端更新由服务端控制台下发；本地只保留替换后的备份数
update_keep_backups = 1
[[tunnels]]
name  = "web1"
mode  = "https"     # http | https | tcp | port
local = "127.0.0.1:8080"
```

---

## 6. 仓库布局
```
/workspace/pierce
├─ README.md  Makefile
├─ docs/            contracts.md(本文件)  protocol.md  model.md  ops.md  e2e.md  stability-soak.md  README.md  shots/  archive/
├─ rust/            pierce-server / pierce-client（单 crate，lib + 两个 bin）
├─ go/              module pierce/pierced
├─ web/             Vite + React + TS
├─ scripts/         e2e.sh · bench.sh · bench/（基线测量辅助）
├─ deploy/          pierced.toml.example · pierced.docker.toml · client.toml.example · pierce.service（systemd 示例）
├─ Dockerfile.server · Dockerfile.client · docker-compose.yml
├─ .github/workflows/  ci.yml · docker.yml · release.yml
└─ reference/frp/   frp 上游源码（只读参考，不入库）
```

---

## 7. 更新（控制台上传包，本地安装）

产品**不再从 GitHub / 远程清单自动下载**。唯一入口是控制台的 `POST /api/update/upload`：包落到 `update_dir`，服务端安装 server 包，或把 client 包下发给客户端。发布流水线仍会生成 GitHub release 资产与 `manifest.json`，但那只供人工下载，产品不读取。

### 7.1 更新包清单（包内 `manifest.json`）

压缩包根目录（或唯一顶层目录）必须有：

```json
{"package":"pierce","kind":"server","version":"v3.5.0","target":"linux-x86_64","files":["pierce-server","pierced","pierce-server-init"]}
```

- `kind`：`server` 只能更新服务端；`client` 只能更新客户端。
- `target`：发布清单 target id（`linux-x86_64`、`linux-aarch64`…），必须等于本机 target。
- `version`：`vX.Y.Z`。服务端包必须比当前服务端版本**新**；客户端包必须**不旧于**当前客户端版本（**相等允许**，用于重装或把同版本推给更旧的客户端，只有更旧才拒绝）。
- 必需文件：server `pierce-server` + `pierced`（`pierce-server-init` 可选）；client `pierce-client`（`pierce-client-init` 可选）。

### 7.2 配置项（`pierced.toml` / `PIERCE_*`）

更新参数写在 `[update]` 表里（键名去掉 `update_` 前缀；旧平铺 `update_*` 键仍兼容，表优先并 warn；未知键报错）：

| `[update]` 键 | 默认 | 说明 |
|---|---|---|
| `dir` | `./update` | 更新包目录（上传落盘 + 客户端下载源；相对路径按配置文件目录解析）；留空 = 关闭 |
| `base_url` | `""` | 对外可达的基础 URL（如 `http://<公网IP或域名>:8080`），用于拼 `<base>/update/<包名>`；留空按请求 scheme + Host 推导 |
| `keep_backups` | `1` | 保留 `pierce-server.bak` / `pierced.bak-<版本>` 的个数，`0–10`，默认保留上一版用于回滚 |

对应环境变量：`PIERCE_UPDATE_DIR`、`PIERCE_UPDATE_BASE_URL`、`PIERCE_UPDATE_KEEP_BACKUPS`。`update_url` / `update_interval_sec` / `update_timeout_sec` / `update_stall_timeout_sec` / `update_check_insecure` 已删除，不再读取。

### 7.3 上传接口与安装流程

`POST /api/update/upload`（登录必需），`multipart/form-data`：`kind=server|client`、`file`（`.zip` / `.tar.gz` / `.tgz` / `.tar`，≤256 MiB）。

校验顺序（失败一律 400）：

1. 能解压、找到 `manifest.json`、版本格式合法、必需文件齐全 → `bad_package`；
2. `kind` 与请求一致 → `wrong_package_kind`；
3. `target` 合法且等于本机 target → `wrong_target`；
4. 版本门槛 → `version_not_newer`：服务端包必须比当前服务端版本新（相等也拒绝）；客户端包允许 `version >= current`（相等允许，只有更旧才拒绝，message 为 `package version X is older than the current client version Y; upload a newer package`）。
- 正在安装或已有上传在处理 → **409 `update_in_progress`**；超过 256 MiB → **413 `payload_too_large`**。

通过后统一转成 `.tar.gz`（保留可执行位），按 `pierce-server-<version>-<target>.tar.gz` / `pierce-client-…` 存进 `update_dir`（临时文件 0600 + rename、同名覆盖）。`update_dir` 为空时自动使用 `<data_dir>/update` 并写回设置（响应 `note` 说明）。

**server 包安装**（`InstallLocal`）：
1. 扫描 `update_dir` 里本 target 的最新 server 包，与当前版本比较；不新则 `idle`（`latest_version` 仍回显）；
2. 从本地包拷贝到二进制同目录临时目录，校验 `sha256`/`size`；
3. 安装 `pierce-server`（旧文件改名为 `.bak`，按 `keep_backups` 轮转），暂存 `pierced`；
4. 包内带 `web/` 时安装控制台：解出到 `<web_dir>.new-<version>`，校验 `index.html` 后原子切换（旧目录 → `<web_dir>.bak-<version>`）。`web_dir` 不存在/挂载点/只读/缺 `index.html` 时 warn 跳过，不阻断二进制更新；
5. 重启数据面；成功 → `updated`；若包内有 `pierced`，备份旧控制面、原子替换、写 `<data_dir>/update_pending.json`（`{old_version,new_version,backup,web_backup?,state:"pending",at}`）并退出码 **76**，由 `pierce-server-init` 重启/健康检查；
6. 健康闸门失败 → 还原 `pierced` 与 `web_backup`，写 `rolled_back`；健康通过 → 删除 `web_backup` 并按 `keep_backups` 清理二进制备份。数据面健康检查失败则由控制面进程还原 `pierce-server` 与 web 后重试。

**202 响应**：

```json
{"upload":{"kind":"server","version":"v3.5.0","target":"linux-x86_64",
           "sha256":"<hex>","size":12345,"filename":"pierce-server-v3.5.0-linux-x86_64.tar.gz",
           "triggered":true,"state":"installing","stage":"installing",
           "note":"update_dir was empty; stored packages in /data/update"}}
```

`state` / `stage` 是**响应返回时刻**更新器的当前值，让控制台立刻显示「已触发，正在安装/重启/下发」，随后再用 `/api/version` 或 SSE `event: version` 刷新。

client 包额外带 `pushed`（真正下发的数量）与 `skipped:[{id,reason,message}]`（每一项说明未下发原因：`container` / `target_mismatch` / `offline`）；`warning` 在 base 不可达等「包已保存但未下发」时出现。

### 7.4 状态（`/api/version` 与 SSE）

`GET /api/version` → `{version: Status}`，SSE 用同一结构：

```json
{"state":"idle|installing|updated|failed|rolled_back",
 "stage":"validating|installing|restarting|pushing",   // 仅进行中出现；终态省略
 "current_version":"v3.5.0",
 "latest_version":"v3.6.0",
 "latest_client_version":"v3.5.0",
 "last_updated_at":0,
 "last_error":"",
 "note":""}
```

- `stage` 说明当前卡在哪一步，取值：
  - `validating`：上传包正在解包/校验（上传请求处理期间）；
  - `installing`：正在替换二进制 / web；
  - `restarting`：已替换完、请求重启，等待启动器拉起与健康闸门；
  - `pushing`：客户端包已落盘，正在向在线客户端下发。
  到达终态（`idle` / `updated` / `failed` / `rolled_back`）时清空（JSON 中省略）。
- `latest_version` / `latest_client_version` 只来自 `update_dir` 的本地包；没有则为空串。
- 已删除 `check_url`、`last_checked_at`、`checking` 状态；也删除了 `POST /api/version/check`（更新只由上传触发）。

### 7.5 客户端更新下发（本地包）

`pierced` 只从 `update_dir` 里本 target 的 `pierce-client-<version>-<target>.tar.gz` 构造指令，**没有远程回落**：

- 下发前逐客户端校验：容器部署（`deploy=container`）**不下发**，reason `container`，message 提示更新镜像并重建容器；客户端 `target` 与包 target 不一致 → reason `target_mismatch`，message 点名两侧；离线 → `offline`。旧客户端未上报 `deploy`/`target` 时视为未知、不因此拒绝。
- `POST /api/clients/{id}/update`（离线客户端也保存指令）/ `POST /api/clients/update`（默认只发在线客户端，显式 ids 可离线保存）→ 202 `{version, requested, skipped:[{id,reason,message}]}`；单客户端在线且容器 → 409 `container_deploy`，target 不匹配 → 400 `target_mismatch`。
- 指令 `clients[].update = {version,url,sha256,size,timeout_sec}`：`url` = `<update_base_url>/update/<包名>`，sha/size 本地算；`timeout_sec` 不再来自配置，基值 **600s**，按包大小约每 MiB 加 1s，上限 **3600s**（`ClientDirectiveTimeout`）。
- `update_dir` 为空/无本 target 客户端包 → 409 `update_disabled`；base 为回环/未指定 → 409 `update_base_unreachable`（message 点名 host 并提示设置 `update_base_url`）。
- 上传 client 包后自动对当前在线客户端批量下发一次；离线客户端可用上面的接口再补发。

### 7.6 自托管下载（`update_dir`）

`update_dir` 同时是本服务的下载源：

- `GET /update/manifest.json`：实时扫描目录生成 **schema 2** 清单（不落盘），`server_version` / `client_version` 分别取本地包最高版本，`url_base` = `<update_base_url 或请求推导>/update`；目录为空 → 404。
- `GET /update/<name>`（公开、免 JWT）：只允许 `.tar.gz` / `.json` / `.txt`，拒绝 `..` 与绝对路径。
- `update_base_url` 必须是客户端可达的地址；回环/未指定时客户端下发与清单接口返回 409 `update_base_unreachable`。

### 7.7 发布资产

`release.yml` 仍为每个平台生成服务端/客户端 tar.gz，并在包内写 `manifest.json`（kind/version/target/files）与控制台 `web/`；同时生成 GitHub `manifest.json` 便于人工下载。产品不再读取 GitHub 清单，更新只走 §7.3 的上传入口。

### 7.8 历史流量（`/api/stats/history` 与 stats 文件）

数据面把**累计计数**每 60 s 追加到 `<data_dir>/stats-history/stats-YYYYMMDD.jsonl`（UTC 日轮转，一天一个文件）：

```json
{"ts":1767225600,"tunnels":{"web1":{"rx":1024,"tx":2048,"req":12,"err":0,"busy":0}},
 "srv":{"rejected":0,"borrow_timeouts":0,"conns":33}}
```

- `rx` / `tx` / `req` / `err` / `busy` 为**累计值**，消费端按行间差值算增量；隧道删除/重建导致计数回落时按重置处理（差值 clamp ≥0）。
- 保留 30 天：每日轮转时删除过期文件；`PIERCE_STATS=0` 时数据面不写（无计数可写）。

`GET /api/stats/history`（登录必需）：

- `hours` ∈ `24` / `168` / `720`，默认 `24`；其它值 → `400 invalid_request`。
- `tunnel` 可选，按隧道名过滤。
- 仅读取覆盖窗口的日文件（含前一日以取得首个差值的基线）；缺失或损坏的行/文件跳过，不报错。

```json
{"buckets":[{"hour":"2027-01-03T00:00:00Z","rx":123,"tx":456,"requests":7,"errors":0,"busy":0}],
 "tunnels":{"web1":[{"hour":"2027-01-03T00:00:00Z","rx":123,"tx":456,"requests":7,"errors":0,"busy":0}]}}
```

- `buckets` 是窗口内所有隧道的合计，按 UTC 整点桶；`tunnels` 是每条隧道的同构小时序列，长度与 `buckets` 对齐（无样本的桶补 0）。
- 顶层桶的 `rx`/`tx`/`requests`/`errors`/`busy` 都是**增量**；`tunnel=<name>` 时 `buckets` 只合计该隧道。
