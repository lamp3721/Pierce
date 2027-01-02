<a id="model"></a>

# Pierce 隧道与入口模型（两个原语）

> **本文是「隧道怎么建模、入口怎么分流」的唯一说明。** 只有两条记录：**域名路由 `kind=domain`** 与 **端口直连 `kind=port`**。没有证书、没有 TLS 终止、没有模式、没有入口类型、没有出站协议。
> 字段、默认值、REST 形状以 [`docs/contracts.md`](contracts.md) 为唯一真相；帧与时序见 [`docs/protocol.md`](protocol.md)。设计与迁移依据见 [`docs/design-domain-port.md`](design-domain-port.md)。

## 1. 两条记录

| kind | 字段 | 语义 |
|---|---|---|
| `domain`（域名路由） | `domains`（必填）、`upstream`（明文上游）、`tls_upstream`（可选，TLS 直通上游）、`upstream_max`（可选，L7 上游并发配额） | 按 `Host` 转发明文 HTTP；按 SNI 把 TLS **原样直通**给内网，不解密 |
| `port`（端口直连） | `bind_port`（必填，1–65535，独占）、`bind_addr`、`proto`（`tcp`\|`udp`，默认 `tcp`）、`upstream` | 独占一个公网端口，accept 即搬字节；不嗅探、不路由 |

### 1.1 domain：域名路由

```toml
kind         = "domain"
name         = "nas"
client_id    = "home"
domains      = ["nas.example.com", "*.nas.example.com"]   # 必填
upstream     = "127.0.0.1:8080"                            # 明文 HTTP 的去处
tls_upstream = "127.0.0.1:8443"                            # 可选：TLS 直通的去处；不写 = 不支持 TLS
upstream_max = 128                                         # 可选：本域名 L7 上游并发配额；不写 = 默认 64
```

| 公网流量 | 边缘做什么 | 需要什么 |
|---|---|---|
| 明文 HTTP | 读 `Host` → 命中域名 → 整条转发给 `upstream` | 无 |
| TLS | 读 SNI → 命中域名 → **原样直通**给 `tls_upstream` | 内网服务自己的证书 |

- 一个域名只能属于一条记录：冲突当场 `409`，message 点名占用者（设备 + 隧道）。
- `*.example.com` 与精确域名可共存：精确优先于通配；同层重复同样报冲突。
- 没有 `tls_upstream` 的域名收到 TLS → **直接断开**（不是 404）；收到明文但没有该域名 → 中文 404 页面（写明 Host 与控制台地址）。

### 1.2 port：端口直连

```toml
kind      = "port"
name      = "ssh"
client_id = "home"
bind_port = 2222
bind_addr = "0.0.0.0"      # 可选
proto     = "tcp"          # tcp | udp
upstream  = "127.0.0.1:22" # 或 unix:/path
```

- 独占 `bind_port`，不嗅探、不解密、不解析；绑定失败只影响本条（`port_errors`）。
- 不得占用**保留端口** = `tunnel_listen` ∪ `public_listen` ∪ 控制台 `listen`（`400 port_reserved`）。
- 想暴露自带 TLS 的服务（如内网 nginx:443），用它：`bind_port=8443, upstream="127.0.0.1:443"`。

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

- **只有一组地址**：默认 `0.0.0.0:80` 与 `0.0.0.0:443`，可改端口、可加地址，每个地址各自显示实时绑定状态。
- **每个入口同时接 HTTP 与 HTTPS**：按连接首字节嗅探（`0x16` → TLS，其它 → 明文）。
- 域名路由在所有入口端口生效（明文按 Host、TLS 按 SNI 直通）；端口映射独占自己的端口，不经过域名路由。
- **保留端口** = `tunnel_listen` ∪ `public_listen` ∪ 控制台 `listen`。
- `public_listen` 可为空 `[]`（纯隧道服务器，端口可给端口映射）。

### 2.1 首字节与 SNI/Host 分流

```
accept(public_listen)
  ├─ 0x16 → TLS：读 ClientHello 取 SNI（+ALPN）
  │          ├─ ALPN 含 pierce/1 → 隧道接入（见 contracts §1）
  │          ├─ SNI 命中 domain 且有 tls_upstream → 原样直通（不解密）
  │          └─ 否则 → 直接断开（不返回 404）
  └─ 其它 → 明文 HTTP：读 Host + path
             ├─ 命中 domain → 原样转发到 upstream
             └─ 不匹配 → 404 中文页（「没有匹配的站点」+ 控制台地址）
```

## 3. 路由规则

```
key = (host 归一化, path)
host: 小写、去端口、去尾点 → 精确域名 → 通配 *.example.com（最长后缀优先）
```

- 通配只匹配左侧**单标签**：`*.example.com` 命中 `a.example.com`，不命中 `a.b.example.com`。
- **同一域名只能属于一条 domain 记录**（精确与通配分别判定）；跨记录冲突创建/更新返回 `409 conflict`，message 点名占用者的**设备名 + 隧道名**。
- 过滤：`client_id` 对应客户端在线（隧道存在即生效，没有启用/停用状态）。
- 端口映射不进路由表，也不出现在 `public_listen` 的 SNI/Host 匹配里。

## 4. 控制面如何下发

一条 domain 记录就是一条线路由条目：

```json
{"kind":"domain","name":"nas","client_id":"home",
 "domains":["nas.example.com"],"local":"127.0.0.1:8080",
 "tls_upstream":"127.0.0.1:8443"}
```

- 线路由**不带 `side` / `backend` / `ports` / 证书字段**：域名路由在所有已绑定的 `public_listen` 端口生效。
- 统计、快照按记录名回报；`GET /api/tunnels` 直接展示一条记录。
- **客户端视图不单独下发**：数据面从同一份线路由条目自行生成 `{name, local}`（客户端不认 `kind`）；`local` 取该条目的 `local`，跨上游由 `ATTACH.upstream` 承载。
- `kind=port` 保持单条，带 `bind_port` / `bind_addr` / `proto` / `local`。

## 5. 约束与错误码（速查）

| 情况 | 结果 |
|---|---|
| `domain` 缺 `domains` / `upstream`，或 `upstream` 不是 `host:port` / `unix:/path` | `400 invalid_request` |
| 旧 site 形状（`http` / `https` 块、`mode` / `local` / `path_prefix`） | `400 invalid_request`（message 说明改用 domain/port） |
| 请求体带非空 `paths` | `400 paths_removed`（域名只整条转发到一个上游） |
| 请求体带 `enabled` | 忽略并 `warn`（隧道存在即生效） |
| 请求体带非空 `ports` | `400 ports_removed` |
| 同域名跨记录冲突 | `409 conflict`（message 点名设备 + 隧道） |
| 端口映射占用保留端口 | `400 port_reserved` |
| `bind_port` 不在 `port_range` | `port_errors` 回报 `port_not_allowed` |

## 6. 与契约 / 协议的关系

- 字段、默认值、REST 形状、apply 线格式：**[`contracts.md`](contracts.md)**（§2 公网入口、§3 控制口、§4 REST、§5 配置）。
- 帧、握手、ATTACH、超时、错误码：**[`protocol.md`](protocol.md)**。
- 部署、更新、排障：**[`ops.md`](ops.md)**；验收脚本：[`e2e.md`](e2e.md)。
- 旧模型（site/证书/TLS 终止）→ 两原语的迁移规则见 `contracts.md` §5「隧道模型迁移」。
