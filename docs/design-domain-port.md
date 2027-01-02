# 设计：两个原语（域名路由 + 端口直连）

状态：待确认（确认后按此实施，替换现在的 site/证书/出站模型）

## 0. 一句话

只保留两件事：**域名路由**（按设备填的域名把请求送到它该去的地方）与**端口直连**（一个公网端口原样通到内网）。没有证书、没有 TLS 终止、没有模式、没有入口类型。

## 1. 为什么砍

现在的模型有四层概念：站点（site）+ 两个入口块（http/https）+ 出站协议（plain/tls）+ 证书（托管/default_cert）。但实际使用里 90% 的需求只有两种：

- 「我的 `nas.example.com` 要能打开」——按域名分流；
- 「我的 SSH / 游戏 / 数据库要能连」——按端口直连。

TLS 终止（上传证书、边缘解密、再加密）在这些场景里没有收益：要么内网服务自己就带证书（那就不该解密），要么只需要明文 HTTP。把终止留在产品里，代价是证书生命周期、证书页面、default_cert 回落、`backend`/`tls_verify`/`tls_sni` 三个字段、以及一堆“证书告警 + 404”的困惑。

## 2. 模型：两条记录

### 2.1 域名路由（domain）

```toml
kind       = "domain"
name       = "nas"                 # 隧道名（同一设备内唯一）
client_id  = "home"                # 设备
domains    = ["nas.example.com"]   # 必填；精确域或通配 *.example.com
upstream   = "127.0.0.1:8080"      # 明文 HTTP 的去处
tls_upstream = "127.0.0.1:8443"    # 可选：TLS 直通的去处；不写 = 不支持 TLS
paths      = [{ prefix = "/api", upstream = "127.0.0.1:8081" }]  # 可选，仅明文
```

语义（全部不解密）：

| 公网流量 | 边缘做什么 | 需要什么 |
|---|---|---|
| 明文 HTTP | 读 `Host` + path → 命中域名 → 转发给 `upstream`（有 `paths` 按最长前缀） | 无 |
| TLS | 读 SNI → 命中域名 → **原样直通**给 `tls_upstream` | 内网服务自己有证书 |

- 一个域名只能属于一条记录：**冲突当场拒绝**，message 点名占用者（设备 + 隧道），例如：
  `域名 nas.example.com 已被设备「home」的隧道「nas」占用`。
- `*.example.com` 与精确域名可共存：精确优先于通配；同层重复同样报冲突并点名。
- 没有 `tls_upstream` 的域名收到 TLS → 直接断开（不是 404，避免“点开是 404”的困惑）；收到明文但没有该域名 → 404 页面（写明 Host 与控制台地址）。

### 2.2 端口直连（port）

```toml
kind       = "port"
name       = "ssh"
client_id  = "home"
bind_port  = 2222        # 独占公网端口
proto      = "tcp"       # tcp | udp
upstream   = "127.0.0.1:22"
```

语义：accept 即搬字节，不嗅探、不解密、不解析。想暴露自带 TLS 的服务（如内网 nginx 的 443），就用它：`bind_port = 8443, upstream = 127.0.0.1:443`。

## 3. 入口（设置）

- `public_listen` 一组地址，默认 `0.0.0.0:80`、`0.0.0.0:443`。域名路由在所有入口端口上生效（明文按 Host、TLS 按 SNI 直通）；端口映射独占自己的端口，不经过域名路由。
- 保留端口 = `tunnel_listen` ∪ `public_listen` ∪ 控制台 `listen`，端口映射不能占用。

## 4. 控制台

- 隧道表单两个 tab：
  - **域名**：域名（可多个）、明文上游、可选 TLS 上游、可选路径分流；
  - **端口**：端口、协议、上游。
- 列表一行一条：`nas.example.com → 127.0.0.1:8080`、`:2222 → 127.0.0.1:22`；TLS 直通在域名行尾标注 `TLS 直通`。
- 域名输入时就做**冲突预检**（后端同一个校验）：冲突时红字点名占用者，不能提交。
- 证书页面与相关 API 删除；`default_cert` 配置删除。

## 5. 迁移（现有数据）

| 现在 | 迁移成 |
|---|---|
| `http` 块 | `domain`：`upstream`、`paths` 保留 |
| `https` 块 `backend=tls`（直通） | `tls_upstream`（与 http 合并成一条） |
| `https` 块 `backend=plain`（终止） | **丢弃**并 warn：需要 HTTPS 请在内网服务启用 TLS 后写 `tls_upstream`，或用端口映射 |
| 只有 `https(plain)` | 停用并 warn（无法在不终止的前提下保留） |
| `kind=port` | 不变 |
| 证书 / `default_cert` | 停止使用，文件保留不删（避免误删用户数据），API/UI 移除 |

迁移只跑一次、幂等、逐条写日志。

## 6. 不变的部分

- 客户端只认 `{name, local}` 与端口映射，不感知 kind/side。
- 客户端↔服务端的传输层 TLS / ALPN `pierce/1`（隧道通道加密）保留，与“业务 TLS”无关。
- 连接池、预拨、splice、`paths` L7、限流/配额、更新（上传包）全部不变。

## 7. 验收

1. 域名路由：`nas.example.com` 明文 → 内网 8080；带 `tls_upstream` 时 TLS 直通 → 内网 8443（`openssl s_server` 验证证书来自内网）。
2. 冲突：设备 A 先占 `nas.example.com`，设备 B 再建 → 409，message 点名 A 的设备名与隧道名。
3. 端口直连：`:2222 → 127.0.0.1:22` 字节透传；UDP 照旧。
4. 迁移：现有 http+https(plain) 站点迁移后只剩明文域名路由并 warn；https(tls) 迁移成 `tls_upstream`。
5. 证书 API/页面不存在；`default_cert` 配置被忽略。
6. 既有回归：连接池、splice、热生效、port_errors、更新上传包全绿。

## 8. 明确不做

- TLS 终止（上传证书、边缘解密、再加密）。
- 自动 HTTPS、HTTP→HTTPS 跳转、default_cert 回落。
- 入口按协议分组、每隧道入口端口过滤、出站协议选择。
- 上游 h2 多路复用、mux（沿用既有结论）。
