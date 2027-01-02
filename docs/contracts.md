# Pierce v1 接口契约（四方共同遵守，改动必须由 lead 更新本文件）

Pierce = 域名式内网穿透。
服务端有两类入口，**互不相通**：`tunnel_listen`（默认 `:5000`）只接受 Pierce 客户端；
`public_listen`（默认 `:80` 与 `:443`）只接受浏览器/公网流量，每个入口按连接首字节嗅探同时接 HTTP 与 HTTPS，再按 **Host / SNI** 路由到内网服务。

技术栈：Rust 数据面（**两个独立二进制**：服务端 `pierce-server`、客户端 `pierce-client`，参考 frps / frpc）、Go 控制面 `pierced`、React 控制台 `pierce-console`。

**产物与镜像是分开的**：服务端包/镜像 = `pierce-server-init` + `pierced` + `pierce-server` + 控制台产物；客户端包/镜像 = `pierce-client` 一个二进制。

> **v3 权威**：站点/端口模型、v2→v3 迁移与 `apply` 线格式以 **`docs/spec-v3.md`** 为唯一契约来源；本文件 §2/§3/§4/§5 是其控制面侧摘要。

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
| 0x02 | HELLO_OK | 共用 | server→client | JSON `{"session":"<hex16>","heartbeat_sec":15,"pool_target":32}` |
| 0x03 | HELLO_ERR | 共用 | server→client | JSON `{"code":"auth_failed"\|"bad_request"\|"too_many","message":"..."}`，随后断开。v2 版本不支持时 message 含 `unsupported version`，客户端据此降级 v1 |
| 0x04 | CHALLENGE | 共用 | server→client | JSON `{"nonce":"<32 hex>"}`；仅 v2 HELLO 后、HELLO_OK 前，nonce 连接级一次性 |
| 0x05 | AUTH | 共用 | client→server | JSON `{"mac":"<64 hex>"}`；`mac = hex(HMAC-SHA256(key=token UTF-8, msg="pierce-auth-v2\n{client_id}\n{role}\n{nonce}"))`，10s 内回复 |
| 0x14 | PING | 共用 | 双向 | 8 字节任意 |
| 0x15 | PONG | 共用 | 双向 | 原样回填 |
| 0x16 | GOAWAY | 共用 | 双向 | JSON `{"reason":"..."}`，优雅关闭整条连接 |
| 0x20 | CONFIG | 共用 | server→client（仅 control） | JSON `{"tunnels":[{"name":"web1","mode":"https","local":"127.0.0.1:8080"}],"pool_target":32,"pool_max":128,"direct":null,"update":{"version":"v1.5.0","url":"https://github.com/lamp3721/Pierce/releases/download/v1.5.0/pierce-client-v1.5.0-x86_64-unknown-linux-gnu.tar.gz","sha256":"<hex>","size":3208702,"timeout_sec":300}}`（`mode` 缺省 `https`；`pool_target`/`pool_max` 为该客户端生效值，`direct` 为 `true/false` 强制或 `null` 自动——全部由服务端控制台管理；`update` 可选，仅当服务端有未完成的下发更新指令时出现，客户端优先按它执行更新，见 §7.6） |
| 0x21 | STATS | 共用 | client→server（仅 control） | JSON `{"tunnels":{"web1":{"rx_bytes":1,"tx_bytes":1,"dial_errors":0}},"update":{"state":"idle\|requested\|updating\|updated\|failed","target_version":"v1.5.0","error":""}}`（`update` 可选：客户端上报自身更新阶段，失败时带 `error`） |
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
- 客户端收 ATTACH → 并行 dial local（超时 5s）→ dial 完成前到达的字节先缓冲（≤64 KiB）→ 成功即 flush 并双向转发；失败（dial 失败/未知隧道）→ 关闭该 work 连接（网关侧表现为 EOF：L7 回 502，直通模式关浏览器连接）。
- **没有 ATTACH_OK / ATTACH_ERR**（0x31/0x32 保留不用）。
- 补池：服务端空闲池 < `pool_low`(8) → control 发 `NEED_WORK{count}`（`count = pool_target - idle`，去抖 ≤1 次/秒，`idle+inflight ≤ pool_max`）；客户端本地也保证空闲池 ≥ `pool_target`。
- 心跳与重连：control 每 `heartbeat_sec`(15s) PING，45s（3×）无 PONG 判死并重连；重连退避 1s→2s→…→30s；同 `client_id` 新 control 登录**抢占**旧连接（旧连接收 `GOAWAY{reason:"replaced"}`）；work 连接数超 `pool_max` 回 `HELLO_ERR{code:"too_many"}`。
- 所有 work 连接（空闲 / 就绪 / 已附着）**都不发应用层心跳、不设空闲超时**；存活由 TCP keepalive（30s 空闲开始探测、10s 间隔、3 次重试）负责。控制连接心跳（`heartbeat_sec` 15s、3× 判死）只用于判定客户端在线/离线，与数据连接无关。

**C. HTTP 复用（仅站点配了 `http.paths` 的 L7 转发）**
- 网关对该隧道维护「已附着、内网侧 keep-alive 仍有效」的连接池（上限 `http_idle_per_tunnel` 默认 32，空闲 60s 回收）。响应结束且内网侧未关闭（HTTP/1.1 默认长连接或 `Connection: keep-alive`）→ work 连接回该隧道复用池，**下一个请求直接复用，内网 TCP 都不重拨**。
- `backend=plain` / `backend=tls` 是 1:1 直通：一条用户连接借一条 work 连接，随该连接结束而关闭，不回池；keep-alive 由浏览器↔内网端到端保持，不需要这层池。

### 1.3 已移除：mux 传输

v1.1 删掉了 mux 实现（一条连接多路复用）：它带来跨连接队头阻塞、大文件饿死小请求、两端用户态分帧拷贝，而我们的场景用连接池就能覆盖并发。
保留 0x10–0x13 帧号不再分配；`transport` / `stream_window` 配置字段已删除。

### 1.4 为什么默认 pool（结论，细节见 docs/design.md）
frp 的 `transport.poolCount` 只在 `tcpMux=false` 时生效（`client/connector.go:141-149`：有 muxSession 时 `Connect()` 直接 `OpenStream()`）；而 frp 的 HTTP 代理每个请求都取一条 work 连接、由客户端现拨内网（`server/proxy/proxy.go:154`、`server/proxy/http.go:109`），内网侧不复用连接。
我们默认 pool 的理由：① 无跨连接 TCP 队头阻塞（丢包只影响一条请求，mux 会把整页 30 个请求一起卡住）；② 大文件下载与页面请求互相不排队（mux 需自研公平调度才能避免饿死）；③ 1:1 裸转发可 splice 零拷贝，mux 两端都要用户态拷贝与分帧；④ 连接池预热带 keep-alive 复用，握手成本为 0；⑤ 一条连接死只影响一条请求。mux 保留给「海量小客户端 / 连接数受限」场景。

---

## 2. 公网入口（public_listen，默认 :80 / :443）

原则：**边缘只做「嗅探 → 路由 → 搬字节」**，默认**不解析 HTTP**。终止 TLS 由站点的 `https.backend` 决定，L7 解析只在站点配了 `http.paths` 时启用。v3 的站点/端口模型以 **`docs/spec-v3.md`** 为唯一权威，本节是控制面侧摘要。

接入后按首字节分类：
- `0x16` → TLS：解析 ClientHello 取 **SNI** 与 **ALPN**。
  - ALPN 含 `pierce/1` → **隧道接入**：同一端口兼作隧道入口，TLS 之内跑 §1 协议（握手证书用 `default_cert`；未配置时服务端启动自动生成自签证书）。ALPN 优先级：`pierce/1` > `h2` > `http/1.1`。
  - 否则按 SNI 找该域名的 **site**：
    - `https.backend=tls` → **SNI 直通**（端到端加密，证书在内网）：借一条 work 连接，裸字节双向转发。
    - `https.backend=plain` → 用该域名托管证书**终止 TLS**，转明文转发；有 `https.paths` 则 L7。
    - 该域名**没有 `https` 块但有 `http` 块** → 用该域名托管证书（没有则 `default_cert`）终止后按 `Host` 落到 `http` 块（v3.0 行为，恢复）。这就是「TLS 流量也可以从任意公网入口入站」在隧道层的体现。
  - 无此域名 → `default_cert` 有则终止后按 `Host` 路由，否则断开。
- 其它 → 明文 HTTP：读请求行与 `Host` 后找该域名的 site 的 **`http` 块**：
  - 有 `http.paths` → 按最长前缀 L7 转发（补 `X-Forwarded-*`）；否则原样转发字节。
  - **该域名只有 `https` 块 → 明文回 `404`**（不再「回落 tcp」）。
- 都不匹配 → 明文 HTTP 回 `404`；TLS 直接断开。

### 公网入口（单组，v3.3）

公网入口只有一个地址列表 `public_listen`（设置里可改端口、可加地址）：

| 列表 | 默认 | 语义 |
|---|---|---|
| `public_listen` | `["0.0.0.0:80", "0.0.0.0:443"]` | 浏览器/公网入口；同一端口既接 HTTP 也接 HTTPS（按连接首字节嗅探） |

入口不按协议分组：每个地址都同时接受明文与 TLS 连接，入站后再落到站点的 `http` 块或 `https` 块。TOML 里既可以直接写平铺 `public_listen = [...]`，也兼容 `[public]` 表：`listen` 等价 `public_listen`，v3.2 的 `http` / `https` 会合并进 `public_listen`（并集、去重、保序）并 warn。旧的平铺 `public_http_listen` / `public_https_listen` 同样合并兼容。运行时端口不得与 `tunnel_listen` / 控制台 `listen` 冲突。

### 站点与端口（`tunnels[].kind`）

隧道是**一个对外暴露单元**：域名站点 `kind=site`（一条记录同时管 80 与 443）或端口映射 `kind=port`（独占端口）。没有「边缘动作」可选，语义由「公网入口协议 × 内网协议（`backend`）」推导。

| kind | 字段 | 语义 |
|---|---|---|
| `site` | `domains`（必填）、`http{upstream,ports[],paths[]}`、`https{upstream,backend,ports[]}` | 至少一个入口块；两块都写就是 80 和 443 都通，**一条记录** |
| `port` | `bind_port`（必填，1–65535）、`bind_addr`、`proto`（`tcp`\|`udp`）、`upstream` | 独占绑定公开端口，accept 即搬字节；不参与 SNI/Host 路由 |

站点字段：

| 字段 | 说明 |
|---|---|
| `domains` | 必填；忽略大小写、去端口、支持 `*.example.com`（最长后缀优先，通配按字面比较） |
| `http.upstream` | 明文入口的上游，`host:port` 或 `unix:/path` |
| `http.ports` | 可选；从 `public_listen` 里选端口，空 = 全部入口端口；build 时展开成显式列表 |
| `http.paths[]` | 可选；`{prefix, upstream}`，按最长前缀 L7 分流，每项可有自己的上游 |
| `http.backend` | 出站协议：`plain`（默认，明文到内网）或 `tls`（边缘重新发起 TLS） |
| `http.tls_verify` | 仅 `backend=tls`；默认 `true` 校验内网证书，`false` 关闭（自签上游） |
| `http.tls_sni` | 仅 `backend=tls`；合法主机名，SNI 覆盖（上游是 IP 或证书名不一致时用） |
| `https.upstream` | TLS 入口的上游；`backend=tls` 时是内网 TLS 端口，`plain` 时是内网明文端口 |
| `https.backend` | `tls`（SNI 直通，证书在内网）或 `plain`（边缘用托管证书终止）；缺省 `tls` |
| `https.ports` | 可选；从 `public_listen` 里选端口，空 = 全部入口端口；build 时展开成显式列表 |
| `https.paths[]` | 仅 `backend=plain` 有意义；同 `http.paths`（透传忽略） |

**语义推导**：

| 公网入口 | `https.backend` | 边缘做什么 |
|---|---|---|
| 明文 HTTP | `plain` | 原样转发字节；有 `paths` 时 L7 解析并补 `X-Forwarded-*` |
| 明文 HTTP | `tls` | L7 解析后**重新加密**到内网（`tls_sni` / `tls_verify` 生效） |
| TLS | `plain` | 用该域名的托管证书**终止** TLS，转明文；有 `paths` 时 L7 |
| TLS | `tls` | SNI 命中后**直通**，不解密，证书留在内网 |

约束与校验（创建/更新命中 → `409 conflict`）：
- **同一域名只能属于一个 site**（忽略大小写、去端口、通配按字面比较）。跨 site 冲突 message 点名占用者；同域的多条路径请写进该站点的 `http.paths`，同域的 443 透传请写进该站点的 `https.backend=tls`。更新时排除自身。
- `https.backend=plain` 要求该域名有托管证书；缺证书 → 该站点的 TLS 入口不进路由，`port_errors` / 隧道 `error` 说明原因。
- v2 的「同域同类同 `path_prefix` 重复占路」校验已删除：模型里同一域名只有一条 site，路径冲突在 `http.paths` 内部表达（`paths` 内同一前缀重复 → 400）。
- v2 形状（`mode`/`local`/`path_prefix`）不再接受：`POST/PUT /api/tunnels` 返回 `400 invalid_request`，message 指向 `docs/spec-v3.md`。

### `backend=tls` / `backend=plain`（直通）规则
- 每条浏览器连接借一条 work 连接（绑定直连：就绪池取 → 直接转发；多隧道：空闲池取 → 发 ATTACH 后**不等确认**立即转发），之后**双向裸字节转发**（Linux 优先 splice），不改写任何字节。
- keep-alive 由浏览器 ↔ 内网端到端保持：浏览器连接开着，work 连接就跟着复用；任一侧关闭/出错 → 关闭 work 连接（客户端自动补池）。
- 不设空闲超时（长连接由两端自行决定生命周期）。
- 统计：只统计字节与并发连接数；`requests` 记 0。

### L7 规则（站点有 `http.paths`）
- 终止浏览器侧连接（h1 keep-alive 或 h2），向该路径的上游借 work 连接并**以 HTTP/1.1 转发**：补 `X-Forwarded-For` / `X-Forwarded-Proto` / `X-Forwarded-Host` / `Via: pierce`，去 hop-by-hop 头；响应流式回传，保留状态码与头。
- 复用池：响应结束且内网侧未关（HTTP/1.1 默认长连接或 `Connection: keep-alive`）→ work 连接回该隧道复用池（上限 `http_idle_per_tunnel`=32，空闲 60s 回收），下个请求直接复用，不重拨内网。
- 无请求体的幂等请求（GET/HEAD）遇流已死重试一次；101 Upgrade 后该连接退化为裸字节转发。

### `kind=port`（端口映射，独占端口）

- 服务端为该隧道**独占绑定**一个公开端口 `bind_port`（1–65535，缺省监听 `0.0.0.0`，可用 `bind_addr` 指定某个地址）。**不嗅探、不解析、不路由**：accept 到连接 → 借一条 work 连接 → 双向裸字节转发（splice）。这是全系统最快的一条路径。
- `port` 隧道**不参与**公网入口的 SNI/Host 路由；`bind_port` 与入口地址 / 其它隧道端口冲突时，该隧道 `bind_failed`，**不影响**其它隧道。
- **保留端口**：`tunnel_listen`、`public_listen` 里的**所有**地址端口 + 控制台 `listen` 端口，自动推导；`kind=port` 不能占用——API 创建/修改直接 `400 port_reserved`。从列表里删掉某地址，它的端口立刻释放。若绕过 API 下发，`port_errors` 回报 `port_reserved: <port> 是入口地址或控制台端口（tunnel_listen/public_listen/listen 保留），port 模式不能占用`。
- `upstream` 是客户端拨号目标，支持 `host:port`（如 `127.0.0.1:80`、`127.0.0.1:22`）或 `unix:/path`（客户端侧用 UnixStream 连接本地 Unix socket）。
- `proto`（可选，默认 `tcp`）：`tcp` 走 TCP 1:1 端口映射；`udp` 走 UDP 中继。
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
4. **TLS**：TLS 1.3 + session tickets；`backend=plain` 只宣告 `http/1.1`；可选 kTLS（路线图，让加密连接也能 splice）。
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
  "pool_target": 32,
  "pool_low": 8,
  "pool_max": 128,
  "http_idle_per_tunnel": 32,
  "heartbeat_sec": 15,
  "allow_plain_token": true,
  "default_cert": {"cert_file":"/abs/a.crt","key_file":"/abs/a.key"},
  "certs": [{"domain":"app.example.com","cert_file":"/abs/a.crt","key_file":"/abs/a.key"}],
  "clients": [{"id":"home","token":"<随机 32 字节 hex>",
               "pool_target":64,"pool_max":128,"direct":null,
               "update":{"version":"v1.5.0","url":"https://github.com/lamp3721/Pierce/releases/download/v1.5.0/pierce-client-v1.5.0-x86_64-unknown-linux-gnu.tar.gz","sha256":"<hex>","size":3208702,"timeout_sec":300}}],
  "tunnels": [
    {"kind":"site","name":"nas","client_id":"home","enabled":true,
     "domains":["nas.example.com"],"side":"http","backend":"plain","ports":[80],
     "local":"127.0.0.1:80","paths":[{"prefix":"/api","local":"127.0.0.1:8080"}]},
    {"kind":"site","name":"edge","client_id":"home","enabled":true,
     "domains":["edge.example.com"],"side":"http","backend":"tls","ports":[80],
     "local":"127.0.0.1:8443","tls_verify":false,"tls_sni":"edge.internal"},
    {"kind":"site","name":"nas#https","client_id":"home","enabled":true,
     "domains":["nas.example.com"],"side":"https","backend":"tls","ports":[443],
     "local":"127.0.0.1:443"},
    {"kind":"port","name":"nas-ssh","client_id":"home","enabled":true,
     "bind_port":2222,"bind_addr":"0.0.0.0","proto":"tcp","local":"127.0.0.1:22"}
  ],
  "port_range": ""
}
```
`tunnel_listen` / `public_listen` 是两个地址数组（见 §2），Go 直接按 settings 下发，不再做 ingress 开关解析。`allow_plain_token` 来自 `pierced.toml`（`PIERCE_ALLOW_PLAIN_TOKEN`，不是控制台设置项），决定数据面是否继续接受 v1 明文 token HELLO。`clients[]` 可选 `pool_target` / `pool_max`（`number|null`，`null` = 继承全局）与 `direct`（`bool|null`，`null` = 自动判定，`true/false` = 强制开/关绑定直连；控制台「客户端」页管理）。`clients[].update` 可选：仅当该客户端有一条尚未完成的服务端下发更新指令（`requested`/`updating`）时出现，字段固定为 `version`/`url`/`sha256`/`size`/`timeout_sec`；客户端完成（版本等于 `version`）、上报失败或超时后该字段不再下发。`default_cert` / `certs` / `port_range` 可为 `null` 或缺省。`apply` 必须**热生效**：新增/删除/改入口地址、端口、域名、证书都无需重启进程。

`tunnels[]` 是**线路由条目**（站点展开后的形态，见 spec §8.1）：一条 `site` 展开成 1–2 条——明文侧 `name=<站点名>`、`side=http`、`backend=plain|tls`，TLS 侧 `name=<站点名>#https`、`side=https`、`backend=tls|plain`；条目名同时以 `tunnel` 字段给出同一值（新旧读者兼容）。两边的 `ports` 与站点里的 `http.ports` / `https.ports` **原样一致**（空/缺省 = 该 side 的全部入口端口，数据面按 accept 到的本机端口过滤），`paths[]` 每项带自己的 `local`，为空时用条目自身的 `local`。`side=http` + `backend=tls` 表示边缘向内网重新发起 TLS（此时可选 `tls_verify` 默认 `true`、`tls_sni`）；`side=https` + `backend=tls` 仍是 SNI 直通。`kind=port` 保持单条，带 `bind_port`/`bind_addr`/`proto`/`local`。数据面按条目名回报统计（`<站点名>` 与 `<站点名>#https`）。客户端视图**不单独下发**：数据面从同一份线路由条目自行生成 `{name, local}`（spec §8.2），客户端不认 kind/side；L7 跨上游时由数据面在 `ATTACH` 里带可选 `upstream`（spec §8.3）。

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
             "update":{"state":"updating","target_version":"v1.5.0","error":""}}
  },
  "tunnels": {
    "web1": {"rx_bytes":1024,"tx_bytes":2048,"requests":12,"errors":0,"busy":0,"active_streams":1,"online":true,"error":"",
             "reuse_hits":199,"reuse_misses":1,"splice_conns":0,"copy_conns":12},
    "nas-ssh": {"rx_bytes":0,"tx_bytes":0,"requests":0,"errors":0,"busy":0,"active_streams":0,"online":false,"error":"bind_failed: address in use",
                "reuse_hits":0,"reuse_misses":0,"splice_conns":0,"copy_conns":0}
  }
}
```
`rx_bytes` = 从浏览器/公网收进；`tx_bytes` = 发回公网。

- `rejected`（快照顶层）= 累计因下游连接上限（`max_public_conns`）被拒的公网连接数（不摊进 relay/隧道计数）。
- `busy`（每隧道）= 该隧道因每隧道上游配额耗尽而返回 **503** 的次数（与 `errors` 分开计，`502` 仍只记 `errors`）。
- 两个字段都允许缺省（旧数据面不发时按 `0` 处理）。

`stats.tunnels` 的键是**线路由条目名**：站点明文侧 `<站点名>`、TLS 侧 `<站点名>#https`；`GET /api/tunnels` 会把两份归并回站点（求和、`online` 取或、`error` 合并，`busy` 同样是两侧求和），控制台看不到后缀。

---

## 4. REST API（Go，前缀 `/api`，JSON，除 `/api/health` 与登录外都要 `Authorization: Bearer <jwt>`）

错误统一 `{"error":{"code":"...","message":"..."}}` + 合适状态码（400/401/404/409/500）。

| 方法 | 路径 | 请求 | 响应 |
|---|---|---|---|
| POST | `/api/auth/login` | `{username,password}` | `{token, user:{username}}` |
| GET | `/api/auth/me` | | `{user:{username}}` |
| GET | `/api/overview` | | 见下 |
| GET | `/api/tunnels` | | `{tunnels:[Tunnel]}` |
| POST | `/api/tunnels` | Tunnel 输入（`kind=site` 或 `kind=port`，见 spec-v3 §2；v2 形状 `mode/local/path_prefix` → 400） | `Tunnel` 201（可选 `port_errors`，见下） |
| PUT | `/api/tunnels/{id}` | Tunnel 输入 | `Tunnel`（可选 `port_errors`） |
| DELETE | `/api/tunnels/{id}` | | 204 |
| GET | `/api/clients` | | `{clients:[Client]}` |
| POST | `/api/clients` | `{name}` | `{client:Client, token:"..."}` 201（token 只此一次返回） |
| PUT | `/api/clients/{id}` | `{pool_target?:number\|null, pool_max?:number\|null, direct?:boolean\|null}` | `{client:Client}` 200；null/缺省 = 继承全局 / 自动；保存即 `apply` 下发 CONFIG |
| POST | `/api/clients/{id}/update` | | 下发客户端更新：202 `{version, requested, skipped}`；`update_url` 为空 409 `update_disabled`；本地包但 base 为回环/未指定 409 `update_base_unreachable`；拉清单失败 502 `manifest_failed`（message 带原因） |
| POST | `/api/clients/update` | 可选 `{ids?:string[]}`（缺省 = 全部在线客户端） | 202 `{version, requested, skipped:[{id,reason}]}`（离线缺省跳过 `offline`；显式 id 不存在 `not_found`）；错误码同 `/api/clients/{id}/update` |
| DELETE | `/api/clients/{id}/update` | | 取消未开始的指令 204；客户端已开始更换 409 `update_in_progress` |
| DELETE | `/api/clients/{id}` | | 204 |
| GET | `/api/certs` | | `{certs:[Cert]}` |
| POST | `/api/certs` | `{domain, cert_pem, key_pem}` | `Cert` 201 |
| DELETE | `/api/certs/{id}` | | 204 |
| GET | `/api/settings` | | `{settings:Settings}` |
| PUT | `/api/settings` | Settings 的子集（缺省字段不变） | `{settings:Settings}`，保存后立即 `apply` 热生效 |
| GET | `/api/version` | | `{version:VersionStatus}`（自动更新状态） |
| POST | `/api/version/check` | | 手动立即检查清单：202 `{version:VersionStatus, accepted:boolean}`；自动更新关闭时 409 `update_disabled` |
| POST | `/api/auth/password` | `{old_password,new_password}` | 204 |
| GET | `/api/logs` | `?limit=&level=&since=`（limit 默认 200、上限 2000；level = debug\|info\|warn\|error，按「>="过滤；since = Unix 秒） | `{lines:[{ts,level,source,msg}]}`，按时间正序（受保护） |
| GET | `/api/logs/follow` | `?level=` | SSE，`event: log`（data = 单行 `{ts,level,source,msg}`）：先回放最近 200 行，之后实时推送，20s 一次注释心跳（受保护） |
| GET | `/api/events` | | SSE，`event: stats`（data = Overview，每 2s）与 `event: version`（data 同 `GET /api/version`，状态变化时推送） |
| GET | `/api/health` | | `{ok:true}` |

写接口（隧道 / 客户端 / 证书 / 设置的创建、修改、删除）保存后立即 `apply` 并**等数据面确认**：

- 数据面离线：不算失败，仍返回 200/201/204（配置已落库，重连自动补发）；
- 数据面连上但未回执/回执 `ok:false`：`502` + `{"error":{"code":"apply_failed","message":"配置已保存，但数据面未确认生效：…"}}`；
- 回执里的 `port_errors` 非空**不算失败**：仍 200/201，隧道写接口响应体额外带 `port_errors:{隧道名:原因}`（其余接口看 `server.apply.port_errors`）。

公开路由（**不带 JWT**，客户端下载更新包用）：

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/update/manifest.json` | 由 `update_dir` 里的发布包实时生成 manifest（§7.1 schema），不落盘；无包 → 404 |
| GET | `/update/{path}` | 提供 `update_dir` 内的 `.tar.gz` / `.json` / `.txt`；拒绝 `..`、绝对路径与其它扩展名，越界或不存在的文件 → 404 |

```ts
Tunnel = { id:string, name:string, client_id:string, kind:"site"|"port",
           enabled:boolean, created_at:number, updated_at:number,
           domains:string[],                                  // kind=site；kind=port 为 []
           http?:{ upstream:string, ports?:number[],          // kind=site 的明文入口
                   paths?:{prefix:string, upstream:string}[] },
           https?:{ upstream:string, backend:"tls"|"plain",   // kind=site 的 TLS 入口
                    ports?:number[] },
           bind_port?:number, bind_addr?:string, proto?:"tcp"|"udp",   // kind=port
           upstream?:string,                                  // kind=port 的拨号目标
           stats?:{rx_bytes:number,tx_bytes:number,requests:number,errors:number,busy:number,active_streams:number,online:boolean,
                   error:string,reuse_hits:number,reuse_misses:number,splice_conns:number,copy_conns:number} }
```
站点是一行：`stats` 已把数据面的 `<name>` 与 `<name>#https` 两份按字节/请求/连接求和、`online` 取或、`error` 合并，控制台看不到 `#https` 后缀（`server.apply.port_errors` 与写接口响应的 `port_errors` 键也同样归并回站点名）。
Client = { id:string, name:string, online:boolean, remote_addr:string, connected_at:number|null,
           work_conns:number, idle_conns:number, ready_conns:number, reuse_conns:number,
           borrow_hits:number, borrow_waits:number, borrow_timeouts:number,
           wait_ms_avg:number, wait_ms_max:number, version:string, created_at:number,
           pool_target:number|null, pool_max:number|null, direct:boolean|null,   // 每客户端下发覆盖（null = 继承全局 / 自动）
           update?:{state:"idle"|"requested"|"updating"|"updated"|"failed",
                    target_version:string, error:string,
                    requested_at:number, updated_at:number} }   // 服务端下发更新指令状态（无记录时省略）
Cert   = { id:string, domain:string, not_after:number|null, created_at:number }
Settings = { tunnel_listen:string[], public_listen:string[],
             pool_target:number, pool_low:number, pool_max:number, http_idle_per_tunnel:number,
             port_range:string, heartbeat_sec:number,
             update_dir:string,        // 自托管更新包目录（绝对路径；相对路径按配置文件目录解析后落库）
             update_base_url:string,   // 对外基础 URL，可空（空 = 按请求 scheme+Host 推导）
             update_url:string,        // 清单 URL，可空（空 = 关闭）；非空必须 https
             update_interval_sec:number,      // 检查周期，60–86400
             update_timeout_sec:number,       // 总超时（清单/校验/健康检查），1–3600
             update_stall_timeout_sec:number, // 下载静默超时，1–600
             update_keep_backups:number,      // 备份个数，0–10
             update_check_insecure:boolean }  // 跳过 TLS 校验；只影响更新下载/清单
VersionStatus = { state:"idle"|"checking"|"updating"|"updated"|"failed"|"rolled_back",
                  current_version:string, latest_version:string,   // 服务端版本
                  latest_client_version:string,                     // 当前可下发的客户端版本（无则空串）
                  last_checked_at:number, last_updated_at:number,
                  last_error:string, note:string, check_url:string }
Overview = { server:{uptime_sec:number,
                     entry:[{addr:string, role:"tunnel"|"public", listening:boolean, error:string}],
                     relay:{splice_enabled:boolean,pipe_capacity:number,splice_conns:number,copy_conns:number},
                     apply:{ok:boolean, pending:boolean, error:string,
                            port_errors:{[tunnel_name:string]:string}, at:number},   // 最近一次 apply 的结果（at = Unix 秒，0 = 尚未 apply 过）
                     clients_online:number, clients_total:number, tunnels_total:number,
                     tunnels_enabled:number, active_streams:number, rejected:number, rx_bps:number, tx_bps:number},   // rejected = 因下游连接上限被拒的累计数
             totals:{rx_bytes:number, tx_bytes:number, requests:number, errors:number},
             series:[{t:number, rx_bps:number, tx_bps:number, reqs:number}],   // 最近 60 点，2s 间隔
             tunnels:[Tunnel] }
```

静态资源：`GET /` 及非 `/api` 路径返回 `web/dist`（SPA 回退 index.html）。

**配置的唯一入口是控制台**：`pierced.toml` 只放启动所需的最小项（`listen`、`data_dir`、`rust_bin`、`web_dir`、首次启动的 `admin_*`）；
其余运行参数（`tunnel_listen`、`public_listen`、池参数、`port_range`、`heartbeat_sec`、以及整块更新设置 `update_dir`/`update_base_url`/`update_url`/`update_interval_sec`/`update_timeout_sec`/`update_stall_timeout_sec`/`update_keep_backups`/`update_check_insecure`）在控制台「设置」里改，写 SQLite 后立刻生效：前一组热 `apply` 到数据面，更新设置直接 `Configure` 到更新器（URL/目录/周期/超时/静默超时/备份数/TLS 校验全部即时生效，开关更新源会自动起停检查循环）。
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

### v2 → v3 隧道模型迁移（自动、幂等、留痕）

`tunnels` 表的 v3 结构是 `kind` + 两个入口块（JSON 列），v2 的 `mode` / `local` / `path_prefix` 平铺列只保留给迁移读取。`pierced` 启动时（`store.Open` 之后、API 起来之前）执行一次迁移，规则见 spec §4：

| v2 | v3 |
|---|---|
| `mode=port` | `kind=port`，`upstream=local`（`bind_port`/`bind_addr`/`proto` 原样） |
| `mode=https` / `mode=http` | `kind=site`：`http.upstream=local` + `https{upstream=local, backend=plain}`；`mode=http` 的 `path_prefix` 迁成 `http.paths=[{prefix, upstream=local}]` |
| `mode=tcp` | `kind=site`：`https{upstream=local, backend=tls}`，无 `http` 块 |
| 同域 `https` + `tcp` 两条 | 合并成一条 site（`http` 来自明文那条，`https` 来自 tcp、`backend=tls`）；合并掉的记录删除 |
| 同域两条都带 https 块（无法合并） | 保留先迁移的那条，另一条停用并释放域名（`enabled=false, domains=[]`），日志 warn |

- 每条迁移写一行日志：`tunnel web1 migrated: mode=https -> site(http+https/plain)`；合并写 `tunnel tls1 merged into site web1: mode=tcp -> https/tls`。
- 只跑一次：成功后把 `settings.schema_version` 写成 `4`；后续启动看到版本号且没有残留 v2 行就直接跳过。若有残留 v2 行（迁移中断）会重跑修复，已转换的行不会被二次转换。
- 迁移完成后 v3 行不再写 `mode`/`local`/`path_prefix`（更新时也会清空这三列）。

### `go/pierced.toml`（`pierced --config`，字段也支持同名环境变量 `PIERCE_*`）
```toml
listen          = "0.0.0.0:8080"   # 控制台 + API
data_dir        = "./data"          # SQLite、证书、控制口 socket
rust_bin        = "./pierce-server"
tunnel_listen   = ["0.0.0.0:5000"]              # 客户端接入（只收 pierce 客户端）
admin_user      = "admin"
admin_password  = "admin123"        # 首次启动写入 SQLite（bcrypt），之后改密码走 API
pool_target     = 32
pool_low        = 8
pool_max        = 128
http_idle_per_tunnel = 32
port_range      = ""            # kind=port 允许的端口范围（如 "10000-20000"，留空 = 不限制）
heartbeat_sec   = 15
web_dir         = "../web/dist"

# 公网入口：同一端口 http/https 都接（按首字节判定）
public_listen = ["0.0.0.0:80", "0.0.0.0:443"]

# 是否继续接受 v1 明文 token HELLO（旧客户端兼容，默认 true）
allow_plain_token = true

# 更新配置（专用 [update] 表；键名去掉 update_ 前缀。旧的平铺 update_* 键仍向后兼容，
# 同一项两处都写时本表优先并打 warn）
[update]
url               = "https://github.com/lamp3721/Pierce/releases/latest/download/manifest.json"
dir               = "./update"   # 自托管更新包目录（相对本配置所在目录）；留空 = 关闭自托管
base_url          = ""           # 对外基础 URL；留空按请求 scheme+Host 推导
interval_sec      = 3600         # 检查周期，60-86400
timeout_sec       = 300          # 清单/校验/健康检查总超时，1-3600
stall_timeout_sec = 60           # 下载静默（无字节）超时，1-600
keep_backups      = 1            # 保留多少版 .bak，0-10
insecure          = false        # true = 跳过更新下载/清单的 TLS 校验（仅自签测试）
```

### 从 v2.0 旧入口配置迁移（v2.1 破坏性变更）

旧字段 `gateway_listen` / `ingress_enabled` / `ingress_http_listen` / `ingress_https_listen` 与旧的**字符串** `tunnel_listen` 已删除。升级时 `pierced` 会自动迁移一次（TOML / `PIERCE_*` / SQLite settings 三处同规则、幂等、迁完删旧键），并打 `warn`：

| 旧值 | 迁移后 |
|---|---|
| 旧 `tunnel_listen`（如 `0.0.0.0:7000`） | **不沿用**，换成新默认 `["0.0.0.0:5000"]`；warn 提示把客户端 `server` 改成 `<host>:5000` |
| `gateway_listen`（如 `0.0.0.0:8443`） | 并入 `public_listen`；warn 提示「若仍有客户端用 `tls=true` 连该端口，请把它加入 `tunnel_listen` 或把客户端改到 5000」 |
| `ingress_enabled=true` 时的 `ingress_http_listen` / `ingress_https_listen` | 并入 `public_listen`；`ingress_enabled=false` 时不并入 |

迁移后**旧键不再生效**；新风格数组若已存在则优先，旧键只被删除。

### `pierce-client` 的 TOML（接入信息 + 服务端下发的运行配置）
- **接入信息（bootstrap，本地 WebUI 唯一编辑的部分）**：`server`、`client_id`、`token`、`auth`、`tls`、`ca_file`；自检更新兜底 `update_url` / `update_interval_sec` / `update_timeout_sec` / `update_keep_backups`（`update_url` 留空 = 关闭自检，默认空）。
- **WebUI 的 token 展示**：`GET /api/config` 不再返回明文 token，只回 `token_set`（是否已设置）与 `token_hint`（首 4 末 4，长度 ≤8 全打码）；页面 token 为密码框，`PUT` 空串表示保留原值，显式清空用 `clear_token:true`。配置文件与 `update_state.json` 等写盘文件为 0600。WebUI 默认监听 `127.0.0.1:8081`，远程配置请用 SSH 隧道或显式 `--webui-listen`。
- **运行配置（服务端所有、下发并写回）**：`[[tunnels]]`、`pool`、`pool_max`、`direct`——客户端收到 `CONFIG` 后热生效，并原子写回本文件；断线/重启时用文件里上次下发的值兜底。本地 WebUI 不再编辑这些字段（只读展示）。
```toml
server    = "127.0.0.1:5000"   # 服务端 tunnel_listen 端口；tls = true 时走 TLS + ALPN pierce/1
client_id = "home"
token     = "..."
auth      = "hmac"       # hmac（v2 挑战应答，默认）/ token（v1 明文 token）
tls       = false        # true 时用 TLS 连接 server，ALPN 声明 pierce/1
# ca_file = "/path/ca.pem"  # 可选：校验服务端证书（缺省不校验，适配自签）
pool      = 32           # 空闲池目标
pool_max  = 128
# direct  = false         # 可选：强制/关闭绑定直连（缺省自动判定）
# 客户端自检更新（兜底；留空 update_url 即关闭自检）
update_url          = ""
update_interval_sec = 3600   # 最小 60
update_timeout_sec  = 300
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
├─ docs/            contracts.md(本文件)  spec.md  design.md  protocol.md  frp-analysis.md  e2e.md  shots/  audit/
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

## 7. 版本清单与自动更新（v1.4）

### 7.1 版本清单 manifest.json

Release 工作流在发布时生成并随 Release 资产上传，稳定 URL：

```
https://github.com/lamp3721/Pierce/releases/latest/download/manifest.json
```

精确 schema（字段名固定）。**发布清单为 schema 2（双版本号）**：

```json
{
  "schema": 2,
  "server_version": "v2.4.0",
  "client_version": "v2.3.0",
  "published_at": "2027-01-01T00:00:00Z",
  "min_supported": "v0.1.0",
  "notes": "一句话说明",
  "url_base": "https://github.com/lamp3721/Pierce/releases/download/v2.4.0",
  "targets": [
    {
      "id": "linux-x86_64",
      "server": {
        "name": "pierce-server-v2.4.0-x86_64-unknown-linux-gnu.tar.gz",
        "sha256": "<hex>",
        "size": 0
      },
      "client": {
        "name": "pierce-client-v2.3.0-x86_64-unknown-linux-gnu.tar.gz",
        "sha256": "<hex>",
        "size": 0
      },
      "docker": {
        "server_image": "ghcr.io/lamp3721/pierce-server",
        "client_image": "ghcr.io/lamp3721/pierce-client",
        "tag": "v2.4.0"
      }
    }
  ]
}
```

说明：清单中只有 `server` 与 `client` 两个包条目——`pierced` 已打进服务端包 `pierce-server-*.tar.gz`，不再单独发布或列在清单里；`server` 供服务端自动更新，`client` 供客户端自动更新。`sha256`/`size` 与同一 Release 中实际可下载的 tar.gz 资产一致。

**双版本号**：`server_version` = 发布 tag（`v*`，即 `pierced` / `pierce-server` 的版本，驱动服务端自更新）；`client_version` = `go/internal/version.ClientVersion`（`pierce-client` 的版本，只有客户端代码变化才 bump，驱动客户端下发指令）。两者互相独立：一次只改服务端的发布可以沿用旧的 `client_version`，客户端包名仍是 `pierce-client-<client_version>-<target>.tar.gz`。

**解析与兼容**：
- 生成端固定输出 schema 2。**不要**改回 schema 1 双字段：只认 schema 1 的旧端（v2.3.x）会只替换
  pierce-server 而留下旧版 pierced，造成控制面/数据面版本错配（半更新），比明确报 unsupported 更糟。
- 解析端兼容 schema 1，便于回滚到旧清单/读历史清单：
  - schema 1 带 `server_version` / `client_version` 时优先用专用字段，缺失则各自回落到 `version`；
    `version` 留空但 `server_version` 非空同样接受（`client_version` 回落到 `version`，即空串）。
  - schema 1 只带单个 `version` 时，两个版本都取 `version`。
  - schema 2 两个专用字段必填，缺任一直接报错；其它 `schema` 值一律报错。
- 服务端自更新只比较 `server_version`；客户端下发只使用 `client_version`。

解析规则：只取 `manifest.targets` 中 `id` 匹配本机的项（Linux amd64 → `linux-x86_64`，arm64 → `linux-aarch64`）；找不到 target → 状态 `failed`，记录错误并告警，不更新、不改二进制。下载地址 = `url_base` 去掉末尾 `/` 后拼 `/` + `server.name`。

### 7.2 配置项（`pierced.toml` / `PIERCE_*`）

更新参数写在专门的 `[update]` 表里，键名去掉 `update_` 前缀；**旧的平铺 `update_*` 键继续可用**（环境变量 `PIERCE_UPDATE_*` 不变），同一项两处都写时 `[update]` 表优先并打一条 warn 提示迁移。表里出现未知键会直接报错并列出合法键。

| `[update]` 键 | 默认 | 说明 |
|---|---|---|
| `url` | `https://github.com/lamp3721/Pierce/releases/latest/download/manifest.json` | 清单 URL；**留空 `""` 关闭自动更新**；非空必须是合法 HTTPS URL |
| `interval_sec` | `3600` | 检查周期（秒），范围 `60–86400` |
| `timeout_sec` | `300` | 清单拉取 / 校验 / 健康检查的总超时（秒），范围 `1–3600`；单次下载尝试的兜底上限为其 ×6 |
| `stall_timeout_sec` | `60` | 下载**静默**超时（秒），范围 `1–600`：连续这么久没读到任何字节才取消本次下载尝试，每读到字节即重置；有进展的尝试不消耗重试额度，零进展才计（6 次零进展放弃） |
| `keep_backups` | `1` | 保留 `rust_bin + ".bak"` 等历史备份个数，范围 `0–10`（控制面 `pierced.bak-<旧版本>` 同样按此轮转）；默认保留上一版 `.bak` 用于回滚 |
| `insecure` | `false` | 默认校验证书；仅自签内网测试可设 `true` 跳过更新下载/清单的 TLS 校验 |
| `dir` | `./update` | 自托管更新包目录（相对路径按**配置文件所在目录**解析，不存在不报错）。把 `pierce-server-<版本>-<target>.tar.gz` 放进来即**服务端自更新本地优先**（见 §7.3）；把 `pierce-client-<版本>-<target>.tar.gz` 放进来即由 pierced 自己对外提供客户端包；留空 = 关闭自托管 |
| `base_url` | `""` | pierced 对外可达的基础 URL（如 `https://pierce.example.com`），用于拼自托管下载地址；留空按当前请求的 scheme + Host 推导 |

对应平铺键：`update_url` / `update_dir` / `update_base_url` / `update_interval_sec` / `update_timeout_sec` / `update_stall_timeout_sec` / `update_keep_backups` / `update_check_insecure`（向后兼容）。对应环境变量：`PIERCE_UPDATE_URL`（可设为空以关闭）、`PIERCE_UPDATE_INTERVAL_SEC`、`PIERCE_UPDATE_TIMEOUT_SEC`、`PIERCE_UPDATE_STALL_TIMEOUT_SEC`、`PIERCE_UPDATE_KEEP_BACKUPS`、`PIERCE_UPDATE_CHECK_INSECURE`、`PIERCE_UPDATE_DIR`、`PIERCE_UPDATE_BASE_URL`。

### 7.3 版本比对与更新流程

- **来源优先级**：每次检查先看 `update_dir` 里有没有本平台（`target`）的 `pierce-server-<version>-<target>.tar.gz` —— 有就以它为唯一来源（版本取该本地包，`status.check_url = local:<update_dir>`），**完全不发 HTTP**，包直接从磁盘拷贝并校验 `sha256`/`size`；没有才回落到 `update_url` 拉清单（原有 GitHub 流程不变）。`update_url` 为空且本地也没有 → `idle` + `disabled` 提示，不动作。
- `pierced` 启动时立刻检查一次，之后每 `update_interval_sec` 检查；远程拉取失败不致命，保留上次状态并记录 `last_error`（`/api/version` 可见 + 日志），下个周期重试。
- 版本比较只看**服务端版本**（清单的 `server_version`，本地包则为该包文件名里的版本）：相同 → `idle`；低于当前 → 只告警「清单版本落后」并保持 `idle`，不动作；有新版 → 进入 `updating`。客户端版本 `client_version` 不参与服务端是否更新的判断。本地包同样走这套比较：本地版本不高于当前版本时不重启（`note` 说明是本地包落后/已是最新）。
- **更新 `rust_bin` 指向的 `pierce-server` 与同目录的 `pierced`**（不碰配置目录、SQLite、证书、`web/dist`）；服务端进程链是 `pierce-server-init → pierced → pierce-server`，控制面自更新由常驻启动器 `pierce-server-init` 负责重启/健康检查/回滚：
  1. 取 `server` tar.gz 到二进制同目录临时目录：来源是本地包时直接从 `update_dir` 拷贝（离线也能更新），否则 HTTP 下载（`Range` 断点续传；超时按**静默**计——连续 `update_stall_timeout_sec` 没读到字节才取消该次尝试，单次尝试另有 `update_timeout_sec × 6` 兜底上限；重试额度按**零进展**计——有进展的尝试不消耗额度并继续从已下载字节续传，零进展 6 次才放弃）；
  2. 校验 `sha256`（可选校验 `size`），不匹配直接失败，绝不替换；
  3. 按文件名解包其中的 `pierce-server`（写临时文件、`fsync`、设为可执行）；若包内同时带 `pierced` 也一并暂存；
  4. 旧 `pierce-server` 改名为 `rust_bin + ".bak"`（按 `update_keep_backups` 轮转 `.bak.1`…），原子 `rename` 新二进制覆盖；
  5. 重启 `pierce-server`（复用 supervisor：控制口 shutdown → 新进程拉起 → 重连并收到 `apply` 成功响应）；健康检查通过后状态 `updated`，记录 old→new 与耗时（`last_updated_at`、`note`），`current_version` 变为清单版本。
- **控制面自更新（`pierced` 替换 + 启动器重启）**：
  - 包内有 `pierced` 且其所在目录可写时：旧控制面备份为 `pierced.bak-<old_version>`（按 `update_keep_backups` 保留最近 N 个），原子替换同目录的 `pierced`，写 `<data_dir>/update_pending.json`（权限 0600，`{old_version,new_version,backup,state:"pending",at}`），然后以退出码 **76** 退出；`pierce-server-init` 收到 76 立即重启新 `pierced`（无条件、不计数、不退避）。
  - 目录不可写（只读挂载/只读镜像层）时只更新 `pierce-server`，不替换 `pierced`，`Status.note` 写明「控制面需重建镜像/手动替换」。
- **`pierce-server-init` 契约（生命绑定型监督者）**：`--config` 默认 `pierced.toml`（相对路径按启动器目录解析，与 `pierced` 一致），`--binary` 默认同目录 `pierced`、找不到再回落 `PATH`。子进程继承 stdin/stdout/stderr；用 `SIGCHLD` + `wait4(-1, …, WNOHANG)` 循环收尸（不混用 `cmd.Wait`），按 pid 判定主体退出。
  - **启动器与主体同生共死**，主动做的事只有一件：主体退出码 **76（二进制已换好，请重启我）→ 立即重启主体**，不计数、不退避、不额外判断（也不看健康闸门）。
  - 主体退出**其它任何码（0 或崩溃）→ 启动器以相同码退出**：不重拉、不退避、不计数，整个单元一起下线；崩溃重拉交给外部监督者（systemd `Restart=` / docker `restart:`）。
  - 启动器**没有任何崩溃重拉策略**：无崩溃计数、无退避表、无最大重试次数。
  - `SIGTERM`/`SIGINT` 转发给主体，等 10s 仍未退则 `SIGKILL`，然后启动器以主体的退出码退出（被信号杀死记 `128+信号值`）。
  - **健康闸门只开在「因 76 重启」这条路径上**：轮询 `http://<listen>/api/health`（250ms 间隔、上限 30s）；健康 → marker 写 `healthy` 并清理多余 `.bak`；不健康（或新主体在变健康前就退非零）→ 还原 `pierced.bak-<oldver>`、重新拉起旧主体、marker 写 `rolled_back` + `error`。非 76 的普通退出不触发闸门。
  - `pierced` 启动时读取 `<data_dir>/update_pending.json`：`healthy` → `/api/version` 记 `updated` + `last_updated_at`；`rolled_back` → 记 `rolled_back` + `last_error`（并跳过该失败版本，不立即重试）；读完即删除 marker。
- `pierce-server` 健康检查失败 → 用 `.bak` 还原旧 `pierce-server` 并重启；旧进程恢复后状态 `rolled_back`，`last_error` 记录原因，日志明确「回滚到旧版本」；连续失败 2 次后本周期放弃，等待下一周期重试。下载/校验失败最多本周期重试 2 次，仍失败则 `failed`。控制面替换失败不会影响已更新的 `pierce-server`，状态记录失败原因。

### 7.4 查询接口与 SSE

`GET /api/version`（受保护）返回：

```json
{
  "version": {
    "state": "idle",
    "current_version": "v2.4.0",
    "latest_version": "",
    "latest_client_version": "v2.3.0",
    "last_checked_at": 0,
    "last_updated_at": 0,
    "last_error": "",
    "note": "",
    "check_url": "https://github.com/lamp3721/Pierce/releases/latest/download/manifest.json"
  }
}
```

- `state` 取值：`idle` / `checking` / `updating` / `updated` / `failed` / `rolled_back`。
- `current_version` / `latest_version` 均指**服务端**（`pierce-server`）版本；`latest_client_version` 是当前可下发的最新客户端版本：优先取 `update_dir` 里客户端包的最高版本，否则取远端清单的 `client_version`，两者都没有则为空串。
- SSE `/api/events` 在连接建立时及状态变化时推送 `event: version`，`data` 为与 `GET /api/version` 相同的 `{"version": VersionStatus}` JSON。

#### `POST /api/version/check`（受保护）——手动立即检查

在控制台点「立即检查」触发一次与定时等价的完整 `CheckOnce`（拉清单 → 版本比对 → 若有新版则下载/校验 sha256/原子替换/重启/失败回滚），不等待 `update_interval_sec`，也不引入第二套更新逻辑。非阻塞：已有一次检查请求排队或正在检查/更新（`state=checking|updating`）时合并为 `accepted=false`，不会并发跑两次检查。

三种响应：

| 场景 | 状态码 | 响应体 |
|---|---|---|
| 已接受触发 | `202` | `{"version": VersionStatus, "accepted": true}`（`version` 与 `GET /api/version` 完全同形） |
| 正在检查/更新或已有请求排队（合并） | `202` | `{"version": VersionStatus, "accepted": false}`（当前状态原样返回） |
| `updater` 未启用或 `update_url` 为空 | `409` | `{"error":{"code":"update_disabled","message":"..."}}` |

触发成功后 `CheckOnce` 会把状态置为 `checking` 并通过 SSE `event: version` 推送；`last_checked_at` 在检查完成后更新。

### 7.5 Docker 部署触发

`.github/workflows/docker.yml` 在镜像构建推送成功后：仅当分支为 `main`（非 PR）且本次推送的是 `pierce-server` 镜像时，读取仓库 Variable `vars.DEPLOY_WEBHOOK`；未配置则跳过并输出提示，已配置则用 `curl -fsS --retry 3` POST：

```json
{"image":"ghcr.io/<owner>/pierce-server","tag":"<本次 tag>"}
```

webhook URL 不写死，只来自仓库 Variables；非 2xx 响应使工作流失败（不忽略错误），从而阻塞失败的部署触发。

服务端镜像的 `ENTRYPOINT` 是 `/usr/local/bin/pierce-server-init`，`CMD` 为 `--config /etc/pierce/pierced.toml`；容器内进程链为 `pierce-server-init → pierced → pierce-server`。自更新时 `pierced` 替换控制面后以退出码 76 退出，`pierce-server-init` 立即重启并轮询 `/api/health`，不健康则还原 `.bak` 并写 `rolled_back` 标记（完整契约见 §7.3）。若控制面二进制目录为只读挂载，自更新只替换 `pierce-server` 并在 `note` 提示控制面需重建镜像/手动替换。

### 7.6 服务端下发客户端更新

客户端更新以**服务端下发优先**：`pierced` 从同一份 manifest（§7.1）的 `targets[].client` 解析客户端包（指令里的 `version` 取 `client_version`，**不是**发布 tag），通过 apply 的 `clients[].update = {version,url,sha256,size,timeout_sec}` 下发给指定客户端（`url` = `url_base` 去尾 `/` + `/` + `client.name`，`timeout_sec` 取 `update_timeout_sec`）。**服务端下发优先于客户端自检**：客户端收到 CONFIG 里的 `update` 立即按该指令执行；客户端原有的定时自检保留，作为没有下发指令（或服务端 `update_url` 为空）时的兜底。

- **指令存储**：仅保存在控制面内存 map（`clientID → 指令 + 状态`，加锁），不改 SQLite schema。apply 组装时把未完成（`requested`/`updating`）指令合入 `clients[].update`；离线客户端也会保存，下次上线首次 apply 即生效。
- **状态机**：`POST` → `requested`；客户端 STATS 上报 `update.state=updating` → `updating`；快照 `clients[id].version == target_version`（或上报 `updated`）→ `updated`，清除指令并记 `updated_at`；客户端上报 `update.state=failed` → `failed` 并保留 `error`（不再自动重试，等人工再次下发）；指令超过 15 分钟未完成 → `failed`，`error="timeout"`。状态直接反映在 `GET /api/clients` 的 `Client.update`（`state`/`target_version`/`error`/`requested_at`/`updated_at`），不新增 SSE 事件。
- **接口**（§4）：
  - `POST /api/clients/{id}/update` → 202 `{"version":"v1.5.0","requested":1,"skipped":[]}`；`update_url` 为空 → 409 `update_disabled`；拉清单失败 → 502 `manifest_failed`（`message` 带原因）。离线客户端也会保存指令。
  - `POST /api/clients/update`，body 可选 `{"ids":["a","b"]}`（缺省 = 全部在线客户端）→ 202 `{"version":"v1.5.0","requested":2,"skipped":[{"id":"c","reason":"offline"}]}`；显式 id 不存在时跳过原因 `not_found`，存在则即使离线也保存指令。
  - `DELETE /api/clients/{id}/update` → 204 取消尚未执行的指令（已上报 `updating` 后无法撤销 → 409 `update_in_progress`）。
- **独立性**：服务端自更新 `pierce-server`（§7.3）与客户端下发是两条独立路径——只共用 manifest 拉取/解析与 `FindTarget`/资产查找，客户端下发不触碰 `rust_bin` 二进制、不改变 `/api/version` 状态机。两条路径读不同的版本字段：服务端看 `server_version`，客户端看 `client_version`；客户端包名里的版本也是 `client_version`。

- **传输与来源**：**清单必须 `https://`**（`update_url` 是信任根，客户端拒绝 `http://` 清单）；**发布包下载允许 `http://` 与 `https://`**。服务端下发的指令 `url` 由 `<update_base_url>/update/<包名>` 拼出，`update_base_url` 允许 `http://`（控制台自身也常是 HTTP），因此客户端对自托管 http 包必须能下载。方案放宽不降级完整性：下载到的包一律先校验 `sha256`（可选 `size`），校验失败不替换任何文件；不支持 scheme 报错 `update download url must use http:// or https://`。

#### 7.6.1 客户端启动器 `pierce-client-init`（Rust，生命绑定监督）

客户端进程链：`pierce-client-init`（常驻启动器，Rust）→ `pierce-client`。启动器与客户端**同生共死**：它只在“客户端要求重启”时主动重启，其余情况让整个单元一起下线，交给 systemd / docker 的外部监督者。

- **参数**：`--config`（默认 `client.toml`，相对路径按启动器目录解析，与 `pierce-client` 一致）、`--webui-listen`（默认 `127.0.0.1:8081`，同时用于健康探测；容器镜像显式传 `0.0.0.0:8081`）、`--binary`（默认同目录 `pierce-client`，找不到回落 `PATH`）、`--log-level`。子进程继承 stdin/stdout/stderr，运行在独立进程组（`setpgid`），并带环境变量 `PIERCE_SUPERVISED=1`。
- **退出码契约**：子进程退出 **76** = “二进制已换好，立即重启我” → 启动器立即重启客户端（不计数、不退避，这是启动器唯一主动做的事）；子进程退出**其它任何码**（0 或崩溃）→ 启动器**以相同码退出**（不重拉、不退避）；`SIGTERM`/`SIGINT` 转发给客户端，等 10s 仍未退则 `SIGKILL`，启动器以客户端的退出码退出。
- **收尸**：`SIGCHLD` + `wait4(-1, WNOHANG)` 循环收尸（不混用 `Child::wait`），按 pid 判定主进程退出；容器 PID1 安全。
- **健康闸门**（只在因 76 重启的那次）：每次启动后轮询 `http://<webui-listen 推导>/api/status`（250ms 间隔、上限 30s）。健康 → marker 写 `healthy`、清理多余 `.bakN`；不健康 → 还原 `<exe>.bak0` 覆盖客户端、重启旧客户端、marker 写 `rolled_back` + `error`。
- **marker**：`<config 所在目录>/client_update.json`（0600），字段 `{from_version,to_version,backup,state:"pending"|"healthy"|"rolled_back",error?,at}`。客户端自更新**换完二进制、退出 76 之前**写 `pending`；启动器写终态；`pierce-client` 启动时读：`healthy` → 更新状态记 `updated`；`rolled_back` → 记 `rolled_back` + `last_error`（并跳过该失败版本）；读完即删。
- **裸跑降级**：没有启动器（未设 `PIERCE_SUPERVISED=1`，例如旧部署直接 `./pierce-client`）时，客户端保留原来的自更新路径（自己拉起新进程、5s 存活判定、失败回滚），不影响现网。
- **只读目录**：客户端二进制目录不可写时跳过自身替换（状态记原因）；启动器回滚写不进目录时记 `rolled_back` + note，不阻断单元退出。
- **一次性迁移**：`./pierce-client` → `./pierce-client-init`；systemd 示例见 `deploy/pierce-client.service`（`ExecStart` 指向启动器，`KillMode=mixed`，`Restart=on-failure`）。

### 7.7 自托管更新包（update_dir，不依赖 GitHub）

`update_dir`（默认 `./update`，相对路径按配置文件所在目录解析）是**服务端本地的发布包目录**。运维把发布物原样放进去即可，`pierced` 自己对外提供清单与文件，境内客户端从本机拉：

```text
<update_dir>/
├─ pierce-client-v2.2.1-x86_64-unknown-linux-gnu.tar.gz
├─ pierce-server-v2.2.1-x86_64-unknown-linux-gnu.tar.gz
└─ pierce-client-v2.2.1-aarch64-unknown-linux-gnu.tar.gz
```

- **发布包开箱即用**：release 的服务端包 `pierce-server-<version>-<target>.tar.gz` 已内置同版本的 `update/pierce-client-<version>-<target>.tar.gz`。解压后直接 `./pierce-server-init`（由它拉起 `pierced`），默认 `update_dir=./update` 就是本地自托管源，客户端更新完全不经过 GitHub。
- **文件命名**：`pierce-client-<version>-<target>.tar.gz` / `pierce-server-<version>-<target>.tar.gz`。`target` 用发布工作流的 Rust triple（`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`aarch64-apple-darwin`…）或直接写清单 id（`linux-x86_64`）；每个 target 只宣告**版本最高**的那一份。
- **清单**：`GET /update/manifest.json` 每次请求实时扫描 `update_dir`、现算 `sha256` 与 `size`（按 文件大小+mtime 缓存，换包自动重算），按 §7.1 **schema 2** 输出，**不落盘**。`server_version` / `client_version` 分别取所有 target 里服务端包 / 客户端包的最高版本（该类包完全缺失时该字段为空串），`url_base` = `<update_base_url 或请求推导>/update`。目录为空或不存在 → 404。
- **下载**：`GET /update/<name>`（公开、免 JWT）只允许 `.tar.gz` / `.json` / `.txt`，拒绝 `..` 与绝对路径，越界或不存在一律 404。
- **base URL**：优先 `update_base_url`（如 `https://pierce.example.com`）；留空时按当前请求的 scheme + Host 推导（`X-Forwarded-Proto` 优先），清单与客户端指令用同一个 base，保证客户端能直接下载。`update_base_url` 必须是**客户端可达**的地址：推导或配置出的 host 若是回环/未指定（`127.0.0.0/8`、`::1`、`localhost`、`0.0.0.0`、`::`），走本地自托管包时直接拒绝——`GET /update/manifest.json`、`POST /api/clients/{id}/update`、`POST /api/clients/update` 返回 409 `update_base_unreachable`，message 点名该 host 并提示在控制台设置 `update_base_url`（如 `http://<公网IP或域名>:8080`）并放行端口。回落 `update_url`（GitHub）时 base 不参与下载地址，不做此校验。
- **客户端下发优先本地**：构造指令时先查 `update_dir` 是否含本 target 的 client 包——有就直接用（url = `<base>/update/<name>`，sha/size 本地算），**完全不发 HTTP 请求**；本地没有该 target 的包时才回落到 `update_url` 拉清单，原有 GitHub 流程不变。`update_url` 留空即只用本地。
- **服务端自更新同样本地优先**：把同平台的 `pierce-server-<version>-<target>.tar.gz` 放进 `update_dir`，自更新就直接从磁盘拷贝（`status.check_url = local:<update_dir>`，不发任何 HTTP），完全离线也能升级；只有 `update_dir` 里没有本 target 的 server 包时才回落 `update_url`。服务端包同时带 `pierce-server` 与 `pierced` 时按 §7.3 一起更新（控制面经 `pierce-server-init` 重启/健康检查/回滚）。
