# 入口与出站（v3.3 修订）：入口不分协议，出站二选一

状态：替代 v3.2 的「明文入口 / TLS 入口两组」设计（那版把入口按协议分了类，已被否掉）

## 0. 一句话

公网入口只有**一组地址**，每个入口同时接 HTTP 和 HTTPS（按连接首字节判定）；入站之后按协议落到站点的明文块或 TLS 块；每块的**出站**再二选一：明文或 TLS。Server 端行为仍是 2×2，但 2 由「入站协议」自然产生，而不是由「入口类型」预设。

## 1. 为什么去掉入口分组

- 一个端口本来就同时能接 http 与 https（嗅探），给端口贴「明文入口 / TLS 入口」标签是把实现细节当成了配置概念。
- 贴了标签就得维护约束（跨组不能重复端口、http 块只能选明文组、https 块只能选 TLS 组），还要接受随之而来的行为断裂（http-only 站点在 TLS 入口 404、明文打到 TLS 入口 404）——这些都不是用户想要的。
- 真正需要用户选的只有两件事：**这条隧道在哪些入口端口上生效**，以及**到内网走明文还是 TLS**。

## 2. 入口（设置）

```toml
public_listen = ["0.0.0.0:80", "0.0.0.0:443"]
```

- 一组地址，默认 `0.0.0.0:80`、`0.0.0.0:443`；端口可改、可加（`:8080`、`:8443`、`:445` 都行），每个地址各自显示实时绑定状态。
- 每个入口按连接首字节嗅探：`0x16` → TLS，其它 → 明文。**同一个端口可以同时接 http 和 https**。
- 保留端口 = `tunnel_listen` ∪ `public_listen` ∪ 控制台 `listen`。
- 兼容：
  - v3.2 的 `[public] http=[...] https=[...]`（以及 `public_http_listen` / `public_https_listen`）读入时合并成 `public_listen`（并集、去重、保序）并 warn 提示迁移；`[public] listen=[...]` 也接受（等价于 `public_listen`）。
  - 环境变量正式名 `PIERCE_PUBLIC_LISTEN`；v3.2 的两个环境变量同样合并兼容。
  - 设置存储：旧键 `public_http_listen` / `public_https_listen` 合并写入 `public_listen` 后删除。
  - API 与快照：`/api/settings` 回到 `public_listen`；`ServerConfig` 回到 `public_listen`；快照 `entry[].role` 回到 `"tunnel" | "public"`。

## 3. 入站之后（站点）

一条站点仍然是「域名 + 两个块」：

- **明文进** → 找该域名的 `http` 块（没有则 404）。
- **TLS 进** → 找该域名的 `https` 块：
  - `backend=plain`：用该域名托管证书终止（缺证书则不进路由并报错）。
  - `backend=tls`：SNI 直通，不解密。
  - 该域名**没有 `https` 块但有 `http` 块**：用该域名托管证书（没有则 `default_cert`）终止后按 `Host` 落到 `http` 块（v3.0 的行为，恢复）。这就是「80 端口也可以入站 https 流量」在隧道层的体现。
  - 无此域名：`default_cert` 有则终止后按 `Host` 路由，否则断开（同上，恢复）。

## 4. 出口（每块二选一）

| 入口块 | 出站协议 | Server 端做什么 | 需要什么 |
|---|---|---|---|
| `http` | 明文（默认） | 明文 HTTP 转发到内网 | — |
| `http` | TLS | Server 端收明文请求，再以 TLS 连到内网（重新加密） | 可选校验上游证书（默认校验）、可选 SNI 覆盖 |
| `https` | 明文 | 终止 TLS，明文 HTTP 转发到内网 | 该域名的托管证书 |
| `https` | TLS | SNI 直通，不解密（透传） | 证书在内网 |

字段（与 v3.2 相同，保留）：

```toml
[http]
upstream = "127.0.0.1:80"
backend  = "plain"             # plain | tls
tls_verify = true              # 仅 http 块 backend=tls
tls_sni  = "internal.local"    # 仅 http 块 backend=tls，可选
paths    = [{ prefix = "/api", upstream = "127.0.0.1:8080" }]

[https]
upstream = "127.0.0.1:443"
backend  = "plain"             # plain = 终止；tls = 透传
paths    = []                  # backend=plain 时可选
```

约束：

- `tls_verify` / `tls_sni` 只对 `http.backend=tls` 有意义；`https` 块带这两个字段报 400；`http.backend=plain` 带 `tls_sni` 或 `tls_verify=false` 报 400。
- **端口选择已移除**：`http.ports` / `https.ports` 不再存在，站点一律在所有公网入口端口生效。请求体带非空 `ports` → `400 ports_removed`（空数组/`null` 视为未选、接受）；v3.2 遗留的 `ports` 在启动迁移时清空并写回。理由见 §6.1。

## 5. 数据面

- 绑定 `public_listen` 的地址；协议按连接首字节嗅探（不变）。
- 线路由**不带 `ports` 字段**：站点在所有 `public_listen` 入口端口生效，数据面按 `Host`/SNI 路由，不再按 accept 端口过滤。
- 出站 TLS（`side=http` + `backend=tls`）：rustls 客户端、SNI = `tls_sni` 或上游主机名（IP 用 IP）、校验 = `tls_verify`、握手失败 502 且不进池、成功连接进复用池（键仍是 `tunnel\0upstream`）。
- TLS 回落路径（无 https 块 → 终止 → 按 Host 派发）：派发时不再做入口端口过滤，站点在所有入口端口一致生效。

## 6. 控制台

- **设置页**：恢复成一个「公网入口」列表（说明：浏览器用 http:// 或 https:// 访问的端口；同一端口两种协议都能接），各自增删、实时绑定状态、未保存标记；不再分「明文入口 / TLS 入口」。
- **隧道抽屉**：不再有「入口端口」选择（所有公网入口端口都生效）；出站统一叫「出站协议：明文 / TLS」：
  - `http` 块：明文 = 直接转发；TLS = 重新加密（展开「校验上游证书」「SNI 覆盖」）。
  - `https` 块：明文 = Server 端终止（需托管证书）；TLS = 透传（证书在内网）。
  - TLS 块留空时给中性提示：不填则 https 会用托管证书（没有则默认证书）终止后按明文侧处理。
- 列表按实际端口与出站显示（`:18091 → …`、`:18444 TLS→明文/终止 → …`），不写死 80/443。

### 6.1 为什么控制台不给「每条隧道选入口端口」

- 入口是服务器级的「我在哪些端口上对外监听」；站点是「这个域名指向哪」。两者相乘会产生「为什么这个域名在 8080 上 404」这类问题，而绝大多数人希望**所有入口都通**。
- 原来的按隧道选端口是为了多端口分流（80 给 A、8080 给 B）。真要分流，用**不同的域名**（站点本身就是按域名路由）或端口映射就够了，不需要再给每条隧道加一个过滤维度。
- 代价很具体：表单多一组芯片、语义多一条「没选就不生效」、排障多一类 404。所以控制台移除它，并在 v3.3+ **彻底删掉 `ports` 字段**：API 带非空 `ports` 返回 `400 ports_removed`，DTO/线路由都不再输出，旧数据在启动迁移时清空。留一个「能选但没人用、还会让老站点 404」的字段没有价值。

## 7. 相对 v3.2 的行为变化

- 撤销入口分组及由其带来的两条断裂：http-only 站点在 TLS 入口恢复为「default_cert/托管证书终止后按 Host 落到 http 块」；明文打到 TLS 入口恢复为按 Host 路由。
- 其余保留：四种出口组合（含明文进 → 内网 TLS）、`[update]` 表与更新热生效；每块的入口端口选择在 v3.3+ 已彻底移除。

## 8. 验收（e2e）

1. 自定义入口端口（如 18082、18443）都放进 `public_listen`；`http` 块只选 18082 的站点：18082 生效，其他入口端口（18091）404（http 与 https 都是）。
2. http-only 站点用 https 访问 → 默认证书终止后按 Host → 200。
3. 明文请求打到 TLS 端口（如 18444）→ 按 Host 命中 http 块 → 200。
4. `http.backend=tls` + `tls_verify=false` → 明文入口 18082 转发到内网 TLS 上游 200。
5. 保留端口：端口映射不能占用任一 `public_listen` 端口。
6. 旧 `[public] http/https` 配置与旧设置键迁移成 `public_listen` 后有告警且行为正确。
