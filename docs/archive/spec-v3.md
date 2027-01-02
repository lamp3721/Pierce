# Pierce v3 规格：站点（site）与端口映射（port）

状态：已实施（v3.0.0）· 本文是 v3 的唯一契约来源，`contracts.md` 在实施时按本文改写

> **v3.3 起**：公网入口回到单组 `public_listen`（同一端口按首字节嗅探同时接 HTTP 与 HTTPS），入站后再落到站点的明文块或 TLS 块；站点 `http` 块保留出站 TLS（`backend=tls` + `tls_verify`/`tls_sni`），出站仍是 2×2。入口与出站的完整设计见 `docs/archive/spec-entry-2x2.md`，本文相关段落以该设计稿与 `contracts.md` 为准。

## 0. 一句话

把「隧道」从**Server 端动作 + 一个上游**（v2 的四档 mode）重构成**一个对外暴露单元**：域名站点（一条记录同时管 80 与 443）与端口映射（独占端口）。用户只说要暴露什么、内网在哪，Server 端怎么处理由「入口协议 × 内网协议」推导，不再让人选模式。

## 1. v2 不直接的地方（来自实际使用，不是假想）

1. **一个网站要建两条隧道**：`mode=https`（内网 80）+ `mode=tcp`（内网 443）。而且必须知道「`https` 模式的内网侧是明文，`tcp` 模式才是 TLS 透传」——mode 名字描述的是Server 端动作，不是内网说什么协议。
2. **两条记录要成对维护**：域名、启用状态、删除都得成对改，改一条就半边不通；为此还额外长出一套「同域同类重复占路」校验规则。
3. **没有「Server 端终止后仍以 TLS 转给内网」这一档**，只能二选一。
4. **明文 / TLS 的分工隐含在模式类别里**，控制台无法直白表达「这个域名的 80 走这里、443 走那里」。

## 2. 新模型

隧道有 `kind`，两种取值。

### 2.1 site（域名站点）

```toml
kind     = "site"
name     = "nas"
client_id = "home"
domains  = ["nas.example.com", "*.nas.example.com"]   # 必填

[http]                       # 可选：公网明文入口
upstream = "127.0.0.1:80"
paths    = [{ prefix = "/api", upstream = "127.0.0.1:8080" }]   # 可选：有 paths 才做 L7

[https]                      # 可选：公网 TLS 入口
upstream = "127.0.0.1:443"
backend  = "tls"             # tls = SNI 直通（证书在内网）；plain = Server 端终止（用托管证书）
```

**语义由两个协议推导，不需要选模式：**

| 公网入口 | 内网侧（`backend`） | Server 端做什么 |
|---|---|---|
| 明文 HTTP | —（内网必然是明文） | 原样转发字节；有 `paths` 时按 L7 解析并补 `X-Forwarded-*` |
| TLS | `plain` | 用该域名的托管证书**终止** TLS，转明文；有 `paths` 时 L7 |
| TLS | `tls` | SNI 命中后**直通**，不解密，证书留在内网 |

约束：

- 至少一个入口块；两块都写就是「80 和 443 都通」，**一条记录**。
- `https.backend=plain` 要求该域名有托管证书；缺证书 → 该站点的 TLS 入口不进路由，并记 `port_errors`/隧道 error。
- `paths` 只对「明文或终止后的明文」生效；`backend=tls` 时忽略（透传不看路径）。
- 同一域名只能属于一个 site（存储层唯一约束，跨 site 冲突创建即 409）。
- **端口选择已移除**：`http.ports` / `https.ports` 不再存在，站点在所有 `public_listen` 端口生效。请求带非空 `ports` → `400 ports_removed`；v3.2 遗留的 `ports` 在启动时清空并写回。

### 2.2 port（端口映射）

```toml
kind      = "port"
name      = "ssh"
client_id = "home"
bind_port = 2222          # 必填，1–65535，独占
bind_addr = "0.0.0.0"     # 可选
proto     = "tcp"         # tcp | udp
upstream  = "127.0.0.1:22"
```

语义与 v2 相同：独占端口、不嗅探、accept 即搬字节；绑定失败只影响本条（`port_errors`）。

### 2.3 上游 `upstream`

`host:port` 或 `unix:/path`（客户端侧 UnixStream，相对路径按客户端配置目录解析）。site 的两个入口块各自独立，互不牵连。

## 3. 数据面路由

1. 公网入口按首字节：`0x16` → TLS，其它 → 明文。
2. **TLS**：ClientHello 取 SNI → 找该域名的 site（精确域 > 通配）：
   - `https.backend=tls` → 直通（不终止）
   - `https.backend=plain` → 该域名托管证书终止 → 明文转发（有 `paths` 则 L7）
   - 该域名没有 `https` 块但有 `http` 块 → 用该域名托管证书（没有则 `default_cert`）终止后按 `Host` 落到 `http` 块（v3.0 行为，恢复）
   - 无此域名 → `default_cert` 兜底；有则终止后按 `Host` 路由，否则断开
3. **明文**：读 `Host` + path → 找 site 的 `http` 块 → 有 `paths` 按最长前缀 L7，否则原样转发；**该域名只有 https 块 → 404**（不再「回落 tcp」）。
4. 一个域名一条 site，同域不同路径在 `paths` 里表达 → v2 那套「同域同类重复占路」冲突在模型里不存在。

## 4. 迁移（v2 → v3，自动、幂等、留痕）

启动时若发现 v2 形态（隧道带 `mode` 字段），逐条转换并写回，然后删旧字段：

| v2 | v3 |
|---|---|
| `mode=port`（`local`） | `kind=port`（`upstream=local`） |
| `mode=https` / `mode=http` | `kind=site`：`http.upstream=local` + `https{upstream=local, backend=plain}`；`mode=http` 的单值 `path_prefix` 迁成 `http.paths=[{prefix, upstream=local}]` |
| `mode=tcp` | `kind=site`：`https{upstream=local, backend=tls}`，无 `http` 块 |
| 同域 `https` + `tcp` 两条 | 合并成一条 site（`http` 块来自 https 记录，`https` 块来自 tcp 记录、`backend=tls`）；两条都带 https 块无法合并 → 保留 https 那条，另一条停用并 warn |

每条迁移写一行日志：`tunnel web1 migrated: mode=https -> site(http+https/plain)`。迁移只跑一次（按 `settings` 里的 schema 版本号），重复启动不再执行。

## 5. 破坏性与影响面

- **契约**：`tunnels[]` 结构改为 `kind + 两个入口块`；v2 字段（`mode`/`local`/`path_prefix`/`domains` 平铺）不再接受，返回 400 并指向迁移说明。
- **存储**：`tunnels` 表结构改（或加 JSON 列），启动时迁移一次。
- **控制台**：隧道表单分「站点 / 端口映射」两种；站点表单就是「域名 + 80 上游 + 443 上游（含内网是否 TLS）+ 可选路径」；列表一条一行，显示 `:80 → …` `:443(透传) → …`。
- **客户端**：无感知。apply 下发的 `tunnels[].local` 仍是「命中后要拨的地址」，客户端只认这个字段，不认 kind。

## 6. 功能补全（v3.0 之后，分阶段）

| 阶段 | 内容 | 为什么现在做/不做 |
|---|---|---|
| P2 | **多后端 + 健康检查**：`http.upstreams[]`/`https.upstreams[]`，轮询、探活、失败摘除 | 一个域名后面多台设备是穿透的常见需求；现在只能一台 |
| P3 | **PROXY protocol**：`proxy_protocol = v1\|v2`，让 port/透传路径也能给内网真实源 IP | L7 已有 XFF；裸转发看不到源 IP 是实际短板 |
| P4 | **访问控制**：IP 白名单 / Basic 鉴权（仅 L7） | 内网服务常常没鉴权 |
| P5 | **按隧道限速** rx/tx | 共享带宽时的兜底 |
| 不做 | mux、客户端插件体系、隐式子域名 | 已论证的过度设计（见 `docs/archive/frp-analysis.md`） |

## 7. 验收（e2e 必须覆盖）

1. **一条 site 管两端口**：`http→内网 19001`、`https(plain)→内网 19002`，公网 18091 明文与 18444 TLS 都通，隧道列表只有一条记录。
2. **TLS 直通**：`https(backend=tls)→内网 19003`，TLS 拿到 `s_server`，同域明文请求 404。
3. **路径分流**：一条 site 的 `paths` 有 `/` 与 `/api` 两个上游，各自命中。
4. **端口映射**：tcp 与 udp 各一条照旧工作。
5. **迁移**：用 v2 结构起库（https + tcp 同域两条）→ 启动后合并成一条 site，日志有迁移记录，二次启动不重复迁移。
6. **缺证书**：`https(backend=plain)` 的站点未上传证书 → TLS 入口不通、明文入口正常，隧道 error 说明原因。
7. 既有回归：四档行为（含 UDP、unix 上游、热生效、port_errors、入口互斥）全部仍绿。

## 8. 线格式（apply 与帧），实施前必须先对齐

### 8.1 控制面 → 数据面（`apply` 的 `ServerConfig` 与 `tunnels[]`）

公网入口只有一组地址：`public_listen`（默认 `["0.0.0.0:80", "0.0.0.0:443"]`）。每个地址同时接 HTTP 与 HTTPS，协议按连接首字节嗅探；v3.2 的 `public_http_listen` / `public_https_listen` 仍可读入，合并成 `public_listen`（并集、去重、保序）并告警。快照 `entry[].role` 为 `tunnel` / `public`。保留端口 = `tunnel_listen ∪ public_listen ∪ 控制台 listen`。

site 在控制面**展开**成一到两条「线路由条目」：明文块与 TLS 块各一条，`side` 与 `backend` 显式给出，数据面不需要再猜。入站协议（公网是否加密）× 出站协议（内网是否加密）构成 2×2 矩阵：`http+plain`（明文解析转发）、`http+tls`（L7 向内网重新加密）、`https+plain`（Server 端终止）、`https+tls`（SNI 透传）。

```json
[
  {"kind":"site","name":"nas","client_id":"home","enabled":true,
   "domains":["nas.example.com"],"side":"http","backend":"plain",
   "local":"127.0.0.1:80","paths":[{"prefix":"/api","local":"127.0.0.1:8080"}]},

  {"kind":"site","name":"app","client_id":"home","enabled":true,
   "domains":["app.example.com"],"side":"http","backend":"tls",
   "local":"10.0.0.5:8443","tls_sni":"app.internal","tls_verify":true},

  {"kind":"site","name":"nas#https","client_id":"home","enabled":true,
   "domains":["nas.example.com"],"side":"https","backend":"tls",
   "local":"127.0.0.1:443"},

  {"kind":"port","name":"ssh","client_id":"home","enabled":true,
   "bind_port":2222,"bind_addr":"0.0.0.0","proto":"tcp","local":"127.0.0.1:22"}
]
```

- `side=http`：处理明文请求（或 TLS 终止/回落后的明文请求）；`backend` 可选 `plain`（默认：明文到内网）或 `tls`（Server 端用 rustls 客户端向内网重新加密，转发 HTTP/1.1）。`paths` 可选，每项带自己的 `local`；`paths` 为空时用条目自身的 `local`。`backend=tls` 时 `tls_sni` 覆盖握手 SNI（默认取上游 host/IP），`tls_verify` 默认 `true`（用内置 `webpki-roots` 根证书校验；`false` 接受任意证书，仅测试/自签内网）；握手失败 502 + `errors`，坏连接不入复用池；成功的 TLS 上游连接照常进复用池（键仍 `tunnel\0upstream`）。
- `ports`：线路由**不再带** `ports` 字段；所有已绑定的 `public_listen` 入口端口对该站点生效（监听层自然只接受已绑定的端口）。控制面 build 时不再展开/过滤端口列表。
- `side=https`：服务 TLS 请求；`backend=plain` 需该域名托管证书，`backend=tls` 直接透传（`paths` 在此侧无意义，忽略）。透传不接受 `tls_verify`/`tls_sni`，出现即 `invalid_config`。
- TLS 回落（v3.0 行为）：该域名没有 `https` 块但有 `http` 块时，用该域名托管证书（没有则 `default_cert`）终止后按 `Host` 落到 `http` 块；无此域名时 `default_cert` 有则同样终止后按 `Host` 路由，否则断开。回落派发不再做入口端口过滤。
- Host/SNI 不匹配（含 TLS 终止/回落后的 Host 不匹配）返回 404 HTML 页（标题「没有匹配的站点」，说明 Host/SNI 与未匹配，并提示控制台在 pierced 的 listen 端口而非公网入口）；`HEAD` 只回头不回 body；不泄露内部路径/版本。`tls_unavailable` 直通标记仍直接断开。
- 线路由条目名 = 站点名（http 侧）与 `站点名#https`（https 侧）。统计、快照按线路由条目名回报，控制台按去掉 `#https` 后缀归并成一条站点展示。

### 8.2 控制面 → 客户端（客户端视图）

**不单独下发**：数据面从同一份线路由条目（§8.1）自行生成客户端视图，控制面只下发一次 apply。客户端仍然只认「隧道名 + 一个待拨地址」，不认 kind/side：

```json
{"tunnels":[{"name":"nas","local":"127.0.0.1:80"},{"name":"nas#https","local":"127.0.0.1:443"}]}
```

`local` 取该条目的 `local`（http 侧即站点默认上游；`paths` 的差异化上游由 §8.3 的 `ATTACH.upstream` 承载）。

### 8.3 帧协议：`ATTACH` 增加可选 `upstream`

L7 路径分流时不同前缀可能指向不同上游，Server 端在借连接时把目标地址带上：

```
0x11 ATTACH  payload: {"tunnel":"nas", "mode":"http", "upstream":"127.0.0.1:8080"}   // upstream 可选
```

- 客户端收到带 `upstream` 的 ATTACH → 拨该地址；不带 → 拨该隧道配置里的 `local`（现状）。
- 零帧直连（单隧道就绪池）不变：客户端按 `local` 预拨，`upstream` 只出现在 L7 借连接路径上。
- 旧客户端不认该字段会拨 `local` → 只在「站点配了跨上游的 paths」时行为降级，不崩。
