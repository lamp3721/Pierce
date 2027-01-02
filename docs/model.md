<a id="model"></a>

# Pierce 隧道与入口模型

> **本文是「隧道怎么建模、入口怎么分流」的唯一说明**：站点（`kind=site`）、端口映射（`kind=port`）、公网入口不按协议分组、出站 2×2。
> 字段、默认值、REST 形状以 [`docs/contracts.md`](contracts.md#entry-model) 为唯一真相；帧与时序见 [`docs/protocol.md`](protocol.md)。本文不再复述历史变更记录（v2→v3 迁移规则见 `contracts.md` §5）。

## 1. 两类隧道

隧道是**一个对外暴露单元**，用 `kind` 区分两种取值。用户只说「要暴露什么、内网在哪」，**不再选手工模式**——Server 端怎么处理由「公网入口协议 × 内网协议」推导。

| kind | 字段 | 语义 |
|---|---|---|
| `site`（域名站点） | `domains`（必填）、`http{upstream, paths[], backend, tls_verify, tls_sni}`、`https{upstream, backend, paths[]}` | 一条记录同时管该域名的明文入口与 TLS 入口；至少写一个入口块 |
| `port`（端口映射） | `bind_port`（必填，1–65535，独占）、`bind_addr`、`proto`（`tcp`\|`udp`，默认 `tcp`）、`upstream` | 独占绑定一个公开端口，accept 即搬字节；不参与 SNI/Host 路由 |

### 1.1 site：两个入口块

```toml
kind      = "site"
name      = "nas"
client_id = "home"
domains   = ["nas.example.com", "*.nas.example.com"]   # 必填

[http]                          # 可选：明文入口块
upstream = "127.0.0.1:80"       # 或 unix:/path
backend  = "plain"              # plain（默认）| tls
# tls_verify = true             # 仅 http.backend=tls
# tls_sni    = "internal.local" # 仅 http.backend=tls
paths    = [{ prefix = "/api", upstream = "127.0.0.1:8080" }]   # 可选

[https]                         # 可选：TLS 入口块
upstream = "127.0.0.1:443"
backend  = "plain"              # plain = Server 端用托管证书终止；tls = SNI 直通
paths    = []                   # 仅 backend=plain 有意义
```

- **两个块都写 = 80 与 443 都通，且只有一条记录**；只写一个块就只服务对应协议（有 TLS 回落，见 §2.2）。
- 每块各自有 `upstream`，互不牵连；`paths[]` 每项也可以有自己的 `upstream`。
- `https.backend` 缺省 `tls`（透传）；`http.backend` 缺省 `plain`（明文到内网）。
- `tls_verify` / `tls_sni` 只对 `http.backend=tls` 有意义：`https` 块带它们报 400；`http.backend=plain` 带 `tls_sni` 或 `tls_verify=false` 报 400。

### 1.2 port：端口映射

```toml
kind      = "port"
name      = "ssh"
client_id = "home"
bind_port = 2222
bind_addr = "0.0.0.0"    # 可选
proto     = "tcp"        # tcp | udp
upstream  = "127.0.0.1:22"   # 或 unix:/path
```

- 独占 `bind_port`，**不嗅探、不解析、不路由**；绑定失败只影响本条（`port_errors`），不影响其它隧道。
- 不得占用**保留端口** = `tunnel_listen` ∪ `public_listen` ∪ 控制台 `listen`（API 创建/修改直接 `400 port_reserved`）。
- `port_range` 非空时 `bind_port` 必须落在范围内，否则 `port_errors` 回报 `port_not_allowed`。
- `proto=udp` 走无连接数据报中继（一 peer 一条 work 连接，`0x40 UDP_DATAGRAM`）。

### 1.3 上游 `upstream`

两种形态，客户端拨号时判定，之后共用同一套字节中继：

| 形态 | 判定 | 拨号 |
|---|---|---|
| `host:port` | 默认 | `TcpStream::connect`，5 s 超时 |
| `unix:/path`、绝对路径、`./x.sock`、`*.sock` | 前缀 `unix:` 或 `/`、`./` 开头或 `.sock` 结尾 | `UnixStream::connect`，5 s 超时 |

相对 unix 路径按**客户端配置文件所在目录**解析（无配置文件时按可执行文件目录）。`proto=udp` 只支持 `host:port`。

## 2. 公网入口（一组地址，不按协议分组）

<a id="entry"></a>

```toml
public_listen = ["0.0.0.0:80", "0.0.0.0:443"]
```

- **只有一组地址**：默认 `0.0.0.0:80` 与 `0.0.0.0:443`，可改端口、可加地址（`:8080`、`:8443`、`:445` 都行），每个地址各自显示实时绑定状态。
- **每个入口同时接 HTTP 与 HTTPS**：按连接首字节嗅探（`0x16` → TLS，其它 → 明文），同一个端口两种协议都能接。入口不贴「明文入口 / TLS 入口」标签，也不存在跨组端口约束。
- **保留端口** = `tunnel_listen` ∪ `public_listen` ∪ 控制台 `listen`；同一地址不得同时出现在 `tunnel_listen` 与 `public_listen`。
- `public_listen` 可以为空 `[]`（纯隧道服务器，端口可给端口映射）。
- 客户端入口 `tunnel_listen`（默认 `0.0.0.0:5000`）只服务 Pierce 客户端，永远不按 Host/SNI 路由公网流量；两个入口列表的语义见 `contracts.md` §2「入口列表」。

### 2.1 首字节与 SNI/Host 分流

```
accept(public_listen)
  ├─ 0x16 → TLS：读 ClientHello 取 SNI（+ALPN）
  │          ├─ ALPN 含 pierce/1 → 隧道接入（见 contracts §1）
  │          └─ 否则按 SNI 找该域名的 site：
  │                ├─ https.backend=tls   → SNI 直通（不解密）
  │                ├─ https.backend=plain → 该域名托管证书终止 → 明文转发（有 paths 则 L7）
  │                ├─ 只有 http 块         → 托管证书（没有则 default_cert）终止 → 按 Host 落到 http 块
  │                └─ 无此域名             → default_cert 终止后按 Host 路由；没有则断开
  └─ 其它 → 明文 HTTP：读 Host + path
             ├─ 有 http 块 → 有 paths 按最长前缀 L7；否则原样转发
             ├─ 该域名只有 https 块 → 404
             └─ 不匹配 → 404（HTML 页「没有匹配的站点」）
```

### 2.2 TLS 回落与 404

- 该域名**没有 `https` 块但有 `http` 块**：用该域名的托管证书（没有则 `default_cert`）终止 TLS，再按 `Host` 落到 `http` 块——所以「80 端口也能入站 HTTPS 流量」在隧道层成立。
- 无此域名：`default_cert` 有则终止后按 `Host` 路由，否则断开。
- Host/SNI 不匹配（含 TLS 终止/回落后的 Host 不匹配）：返回 404 HTML 页（标题「没有匹配的站点」，提示控制台在 `pierced` 的 listen 端口而不是公网入口）；`HEAD` 只回头不回 body；不泄露内部路径/版本。
- `tls_unavailable`（`https.backend=plain` 缺托管证书导致该入口不进路由）时 TLS 直接断开。

## 3. 出口：每块二选一（2×2 矩阵）

<a id="egress"></a>

| 入口块 | 出站协议（`backend`） | Server 端做什么 | 需要什么 |
|---|---|---|---|
| `http` | 明文（`plain`，默认） | 明文 HTTP 转发到内网（有 `paths` 则 L7） | — |
| `http` | TLS（`tls`） | 收明文请求，再以 TLS 连到内网（重新加密，转发 HTTP/1.1） | 可选校验上游证书（`tls_verify` 默认 `true`）、可选 `tls_sni` 覆盖 |
| `https` | 明文（`plain`） | 用该域名托管证书终止 TLS，明文 HTTP 转发到内网（有 `paths` 则 L7） | 该域名的托管证书 |
| `https` | TLS（`tls`，缺省） | SNI 直通，不解密 | 证书在内网 |

- **2 由「入站协议」自然产生**，不是由「入口类型」预设；「入口是否加密 × 内网是否加密」正好四种组合。
- `http.backend=tls` 握手失败 → 502 且记 `errors`，坏连接不进复用池；成功的 TLS 上游连接照常进复用池（键仍是 `tunnel\0upstream`）。
- `https.backend=tls`（透传）不接受 `tls_verify` / `tls_sni`，出现即 `invalid_config`。

## 4. 路径与 L7

- `paths[] = {prefix, upstream}`，按**最长前缀**匹配（路径段边界：`/api` 命中 `/api`、`/api/x`，不命中 `/apifoo`）。
- `paths` 为空时用条目自身的 `local`；`paths` 存在时走 L7：补 `X-Forwarded-For` / `X-Forwarded-Proto` / `X-Forwarded-Host` / `Via`，去 hop-by-hop 头，响应流式回传。
- 不同前缀可指向不同上游：Server 端借连接时在 `ATTACH` 里带可选 `upstream`（`{"tunnel":"nas","mode":"http","upstream":"127.0.0.1:8080"}`）；不带则客户端拨该隧道的 `local`。零帧直连（单隧道就绪池）不变，客户端按 `local` 预拨。
- `https.backend=tls` 透传不看路径（`paths` 被忽略）。
- 复用池：响应结束且内网侧未关 → 回该隧道复用池（`http_idle_per_tunnel` 32、空闲 60 s、LIFO）；下个请求直接复用，不重拨内网。

## 5. 路由规则

```
key = (host 归一化, path)
host: 小写、去端口、去尾点 → 精确域名 → 通配 *.example.com（最长后缀优先）
```

- 通配只匹配左侧**单标签**：`*.example.com` 命中 `a.example.com`，不命中 `a.b.example.com`。
- **同一域名只能属于一个 site**（忽略大小写、去端口、通配按字面比较）；跨 site 冲突创建/更新返回 `409 conflict`。同域多路径写进该站点的 `paths`，同域 443 透传写进 `https.backend=tls`。
- 过滤：`enabled=true` 且 `client_id` 对应客户端在线。
- 端口映射不进路由表，也不出现在 `public_listen` 的 SNI/Host 匹配里。

## 6. 控制面如何下发（线路由条目）

站点在控制面**展开**成一到两条「线路由条目」，数据面不需要再猜；`side` 与 `backend` 显式给出：

| 站点块 | 线路由条目名 | `side` | `backend` | `local` |
|---|---|---|---|---|
| `http` | `<站点名>` | `http` | `plain` \| `tls` | `http.upstream`（`paths[]` 各带自己的 `local`） |
| `https` | `<站点名>#https` | `https` | `tls` \| `plain` | `https.upstream` |

- **线路由不带 `ports` 字段**：站点在所有已绑定的 `public_listen` 端口生效，数据面按 `Host` / SNI 路由，不再按 accept 端口过滤。
- 统计、快照按线路由条目名回报（`<站点名>` 与 `<站点名>#https`）；控制台按去掉 `#https` 后缀归并成一条站点展示（`GET /api/tunnels` 求和、`online` 取或、`error` 合并）。
- **客户端视图不单独下发**：数据面从同一份线路由条目自行生成 `{name, local}`（客户端不认 `kind`/`side`）；`local` 取该条目的 `local`，跨上游由 `ATTACH.upstream` 承载。
- `kind=port` 保持单条，带 `bind_port` / `bind_addr` / `proto` / `local`。

## 7. 约束与错误码（速查）

| 情况 | 结果 |
|---|---|
| 请求体带非空 `ports`（`http.ports` / `https.ports`） | `400 ports_removed`（空数组 / `null` 视为未选、接受） |
| v2 形状（`mode` / `local` / `path_prefix` 平铺） | `400 invalid_request`（message 指向迁移说明） |
| 同域跨 site 冲突 | `409 conflict`（message 点名占用者） |
| `https.backend=plain` 缺托管证书 | 该站点 TLS 入口不进路由，`port_errors` / 隧道 `error` 说明原因 |
| `paths` 内同一前缀重复 | `400` |
| 端口映射占用保留端口 | `400 port_reserved` |
| `bind_port` 不在 `port_range` | `port_errors` 回报 `port_not_allowed` |

## 8. 与契约 / 协议的关系

- 字段、默认值、REST 形状、apply 线格式：**[`contracts.md`](contracts.md#entry-model)**（§2 公网入口、§3 控制口、§4 REST、§5 配置）。
- 帧、握手、ATTACH、超时、错误码：**[`protocol.md`](protocol.md)**。
- 部署、更新、排障：**[`ops.md`](ops.md)**；验收脚本：[`e2e.md`](e2e.md)。
- v2 → v3 迁移规则（启动时自动、幂等、留痕）见 `contracts.md` §5「v2 → v3 隧道模型迁移」。
