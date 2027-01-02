# Pierce 线协议细化（以 `docs/contracts.md` §1 为准）

本文**只细化**，不改契约字段名、端口、默认值。契约没规定、由实现补的约定标 **【约定】**（裁定与变更统一见 §13）。
所有整数大端；`u32` 无符号 32 位。数据面只有 **pool**（v1.1 起 mux 已删除）；默认隧道 `mode="https"`；**直连优先、零握手**（契约 §1.2）。

---

## 1. 帧格式

```
 0        1        2                       6                       10
+--------+--------+-----------------------+-----------------------+
| type:1 | flags:1|      stream:u32       |      length:u32       |  payload[length]
+--------+--------+-----------------------+-----------------------+
```

- 固定头 **10 字节**（契约 §1.1），`length` 是 payload 字节数（不含头）。
- `stream = 0` → 连接级帧；`stream > 0` → 流帧（mux 已删除，该字段恒为 0；0x10–0x13 帧号保留不用）。
- 长度校验：帧 payload **【约定】** JSON ≤ 65536，`PING`/`PONG` 必须 `length == 8`；违反 → 协议错误 `GOAWAY{"reason":"frame_too_large"}` 后关连接。
- `flags`：**【约定】** 发送方置 0，接收方忽略未知位（前向兼容）。
- 解析必须流式：读满 10 字节头 → 按 `length` 读满 payload → 再处理下一帧。
- 写帧时把「头 + payload」拼进同一块复用缓冲后一次写出（配 `TCP_NODELAY`），避免两包。

### 帧类型与模式归属

帧类型、payload 与字段以 **`docs/contracts.md` §1.1** 为唯一真相，本节不复制帧表。

实现约定（§13 裁定 1）：
- **保留帧**：`0x10`–`0x13`（mux 已删除）与 `0x31`/`0x32`（已删除的 `ATTACH_OK`/`ATTACH_ERR`）仍被解码为已知类型；收到一律按**错模式帧**处理：协议错误 `GOAWAY{"reason":"wrong_mode_frame"}` 后断连（契约 §1.1；实现见 `rust/src/server/tunnel.rs`）。
- **未知 `type`**（契约 §1.1 帧表里未定义的字节）→ 记 warn 并按 `length` 跳过该帧，**不关连接**（实现见 `rust/src/proto.rs` 解码器）。
- **认证 v2 新增帧**：`0x04 CHALLENGE`（server→client，`{"nonce":"<32 hex>"}`）与 `0x05 AUTH`（client→server，`{"mac":"<64 hex>"}`）。只在 `HELLO` 之后、`HELLO_OK` 之前出现；握手完成后收到按错模式帧处理。

**字段名**：`CONFIG.tunnels[].mode` 与 `ATTACH.mode` 取 `http` | `https` | `tcp` | `port`，缺省 `https`（契约 §1.1）。旧 `proto` 键名已随 mux 一并废弃（实现可宽松接收，发送一律写 `mode`）。

---

## 2. 握手时序

### 2.0 认证：HELLO v2（HMAC 挑战应答）

客户端默认 `auth = "hmac"`（client.toml），首帧改为：

```json
{"magic":"PIERCE","version":2,"client_id":"home","auth":"hmac-sha256",
 "role":"control","client_version":"0.1.0","tunnel":"web1"}
```

不再携带 `token`。服务端校验 magic / role / 客户端存在后，生成 **连接级一次性 nonce**（32 hex）并发：

```
0x04 CHALLENGE  {"nonce":"00112233445566778899aabbccddeeff"}
```

客户端在 **10s** 内回：

```
0x05 AUTH       {"mac":"<hex>"}
mac = hex(HMAC-SHA256(key = token 的 UTF-8 字节,
                      msg = "pierce-auth-v2\n{client_id}\n{role}\n{nonce}"))
```

服务端用常数时间比较（`subtle::ConstantTimeEq`）。失败回 `HELLO_ERR{code:"auth_failed"}` 并断开；成功才发 `HELLO_OK`。nonce 每条连接重新生成、只用于该次握手，重放的 MAC 在下一条连接的新 nonce 上验证失败。

**v1 兼容**：`version:1` + `HELLO.token` 继续接受，但仅当 `ServerConfig.allow_plain_token`（默认 `true`）时；服务端打一次 warn。token 比较同样是常数时间。`allow_plain_token=false` 时 v1 回 `auth_failed`。

**客户端降级**：`auth="hmac"` 时若服务端回 `HELLO_ERR` 表示不支持该版本（code `unsupported_version`，或 message 含 `unsupported version` / `unsupported magic or version`），客户端自动改用 v1 token 重连，并 warn 一次；之后本进程所有 control/work 连接都用 v1。`auth="token"` 则强制 v1，不尝试 v2。两种角色（control/work）走同一套握手；work 连接是预拨的，挑战应答只在建连时多一个 RTT，不在请求热路径上。

### 2.1 单隧道客户端 = 绑定直连（默认形态，零帧直通）

```
client                                              server(:7000 或 :8443/ALPN pierce/1)
  │  ── TCP connect ─────────────────────────────────────>│
  │  HELLO {magic,version:2,client_id:"home",             │ 校验 magic/version/客户端
  │         auth:"hmac-sha256",role:"control",             │ （v2 先 CHALLENGE/AUTH，见 2.0）
  │         tunnel:"web1"} ───────────────────────────────>│ 校验 tunnel 归属该 client 且 enabled
  │  <── HELLO_OK {session:"a1b2…",heartbeat_sec:15,      │ 路由表 online=true
  │        pool_target:32} ───────────────────────────────│
  │                                                       │
  │  ── 并行预建 pool_target 条 work 连接 ───────────────>│
  │  HELLO {…, role:"work", tunnel:"web1"} ──────────────>│ 归属 control 会话
  │  <── HELLO_OK {同 session} ───────────────────────────│
  │  ── 立即 dial local（5s）─────────────────────────────│ 成功 → 进「就绪池」（已绑定 web1）
  │     失败 → 关闭该连接 + 退避重拨（不进就绪池）        │
  │  ══ 此后该连接不再有帧；网关直接 splice 浏览器字节 ══ │
  │                                                       │
  │  <── CONFIG {tunnels:[{name,mode,local}…]} ───────────│ 完整隧道表（可重复下发）
  │  <── PING(8B) ────────────────────────────────────────│ 每 heartbeat_sec=15s
  │  ── PONG(8B) ────────────────────────────────────────>│ 30s（2×，最小 20s）无 PONG 判死并重连
  │  ── STATS {tunnels:{…}} ─────────────────────────────>│ 每 5s
  │                                                       │
  │  <── 浏览器字节（网关 splice 直写，**零帧**）─────────│
```

### 2.2 多隧道客户端 = 乐观附着（ATTACH 单向，不等确认）

```
client                                              server(:7000)
  │  HELLO {…, role:"control"}（不带 tunnel）────────────>│（v2 先 CHALLENGE/AUTH，见 2.0）
  │  <── HELLO_OK {session,heartbeat_sec:15,              │
  │        pool_target:32} ───────────────────────────────│
  │  ── 并行预建 pool_target 条 work 连接 ───────────────>│
  │  HELLO {…, role:"work"}（不带 tunnel）───────────────>│ 进「空闲池」（不绑定隧道）
  │  <── HELLO_OK {同 session} ───────────────────────────│
  │                                                       │
  │  <── ATTACH {tunnel:"web1",mode:"https"} ─────────────│ 网关取一条空闲连接后单向发
  │  <── 浏览器首包字节（网关**不等确认**，紧跟 ATTACH）──│
  │  ── 并行 dial local（5s）─────────────────────────────│ 期间到达字节先缓冲 ≤ 64 KiB
  │     成功 → flush 缓冲并双向转发                       │
  │     失败 → 关闭该连接（网关侧看到 EOF）               │
  │  ══ 之后不再有帧 ══                                   │
```

握手规则：
- 每条连接首帧必须是 `HELLO`（`stream=0`），否则 `HELLO_ERR.bad_request` 后关。
- **【约定】** 握手超时 5s（accept → 写出 `HELLO_OK`/`HELLO_ERR`）。
- `role="control"`：`HELLO_OK` 里的 `pool_target`/`heartbeat_sec` 以此为准。`role="work"`：客户端**忽略**这两个字段（只用 control 那份）。
- `HELLO.tunnel`（可选）：出现即表示该连接走**绑定直连**（§3.2）。**【约定】** 服务端校验 `tunnel` 存在、属于该 `client_id` 且 `enabled`，否则回 `HELLO_ERR{code:"bad_request"}`；客户端收到后去掉 `tunnel` 重连一次，退回多隧道模式（乐观附着）。
- 同一 `client_id` 重复 control 登录：**【约定】** 新连接顶掉旧连接（旧连接收 `GOAWAY{"reason":"replaced"}` 后关）；`too_many` 只用于 work 连接数超 `pool_max` 或超连接配额。
- `mode=port` 的隧道在协议层与 `https`/`tcp` **完全同构**：绑定直连时 `HELLO.tunnel` 指向该 port 隧道名（客户端预拨 `local`），多隧道时 `ATTACH{mode:"port"}`；差别只在网关侧——它**不经过 `:8443` 的嗅探与路由**，而是独占一个 `bind_port`（§10.6）。
- `session` 是服务端生成的 16 字符 hex；work 连接**不携带** session，靠 `client_id` + `token` 归属（重连后旧 work 连接才能被正确摘除，契约 §1.2 断线语义）。

### 2.3 客户端更新（仅服务端下发）

`CONFIG` 可带 `update:{version,url,sha256,size,timeout_sec}`。这是客户端**唯一**的更新来源：客户端不再定时拉取发布清单，也不再读取本地 `update_url`。收到指令后客户端在 `timeout_sec` 内下载 `url`（`http://` 或 `https://`），校验 `sha256`（可选 `size`）与包内 `manifest.json`（`kind=client`、`target` 匹配、含 `pierce-client`），然后原子替换并用 `pierce-client-init` 重启/回滚。失败上报 `STATS.update={state:"failed",error:"…"}`；没有指令时保持当前版本。

---

## 3. pool 模式生命周期（默认，直连优先、零握手）

### 3.1 一个 Pool，三种状态

v1.1 起池收敛为**一个 `Pool` 结构**（就绪 / 空闲 / 复用三态），不再分「三种池」三套实现：

| 状态 | 含义 | 参数 | 谁在用 |
|---|---|---|---|
| **就绪 Ready**（绑定直连） | 已 `HELLO(tunnel)` + 已 `dial local`、未附着帧 | `pool_target` 32、`pool_low` 8、`pool_max` 128 | 单隧道客户端；网关取用 → **零帧 splice** |
| **空闲 Idle**（多隧道） | 已 `HELLO`，未绑定隧道、未拨内网 | 同上 | 多隧道客户端；取用后写单向 `ATTACH` |
| **复用 Reusable**（仅 `mode=http`） | 已附着、内网侧 keep-alive 仍有效 | `http_idle_per_tunnel` 32、空闲 60s、LIFO | http 隧道；下个请求直接复用，不 `ATTACH` 不拨内网 |

四档模式（`port`/`tcp`/`https`/`http`）都从 Ready/Idle 取连接；只有 `mode=http` 会进入 Reusable。

### 3.2 A. 绑定直连（客户端只有 1 条隧道时自动启用，或 client TOML `direct = true`）

```
新建连接 → HELLO{role:work,tunnel:"web1"} → HELLO_OK → dial local(5s)
   ├─ 成功 → READY（就绪池）──borrow──► ACTIVE（网关 splice 直写）──EOF/出错──► CLOSED
   └─ 失败 → CLOSED（关闭 + 退避重拨；**不进就绪池**）
                                                      CLOSED → 客户端补池（重新 HELLO + dial）
```

- 网关：浏览器连接到达 → 从**就绪池**取一条 → **直接双向转发（splice），零帧、零握手**（契约 §1.2.A）。
- **失败重试**（契约 §1.2.A）：对端已关 / 写错 → 丢弃该连接，取就绪池下一条重试**一次**（**仅当首包尚未发出**）；池中无可用 → 关浏览器连接。
- 补池：客户端预建 `pool_target` 条并**逐条预拨 local**；`local` 不可达 → 关闭该连接并退避，**不进就绪池**。
- 空闲就绪连接：**不发应用层心跳、不设空闲超时**；存活由 TCP keepalive 负责（30s 空闲开始探测、10s 间隔、3 次重试）。
- 该连接 `HELLO_OK` 之后**不再有任何帧**（没有 `ATTACH`、没有 `PING`）——这是零握手的前提。

### 3.3 B. 乐观附着（多隧道客户端）

```
FREE（空闲池）──borrow + 写 ATTACH{tunnel,mode} + 立刻转发浏览器首包（不等确认）──► ACTIVE
                                                                    │ EOF/出错
                                                                    ▼
                                                                 CLOSED
```

- 网关：取空闲 work 连接 → 写 `ATTACH{tunnel,mode}` → **不等确认，立刻转发浏览器首包**（不流水线等待）。（契约 §1.2.B）
- 客户端：收 `ATTACH` → 并行 `dial local`（超时 5s）→ **dial 完成前到达的字节先缓冲（≤ 64 KiB）** → 成功即 flush 并双向转发。
- 客户端失败（dial 失败 / 未知隧道）→ **关闭该 work 连接**；网关侧表现为 EOF：`mode=http` 回 `502`，直通模式关浏览器连接。（契约 §1.2.B）
- **没有 `ATTACH_OK` / `ATTACH_ERR`**（0x31/0x32 保留不用）。
- 网关写 `ATTACH` 后即进入裸字节模式：**`ATTACH` 之后不再有任何帧**（含 `PING`）。
- 补池与等待：服务端空闲池不足时 control 发 `NEED_WORK{count}`（正常补到 `pool_target`，`idle + inflight ≤ pool_max`）；借不到 work 连接时最多等 `BORROW_WAIT_TIMEOUT` 5s，每个新等待者按等待数要求客户端多拨一条（扣除 pending、不超 `pool_max`），等待者 >256 或 `attached + idle ≥ pool_max` 立即失败。客户端收到 `NEED_WORK{n}` 立刻补建 n 条（受 `pool_max - attached` 限制，不受失败退避影响）。

### 3.4 C. HTTP 复用（仅 `mode=http`，契约 §1.2.C）

- 网关对该隧道维护「已附着、内网侧 keep-alive 仍有效」的连接池：`http_idle_per_tunnel` 32、空闲 60s 回收。
- 响应结束且内网侧未关闭（HTTP/1.1 默认长连接或 `Connection: keep-alive`）→ work 连接回该隧道复用池；**下一个请求直接复用，内网 TCP 都不重拨**（取用建议 LIFO）。
- `mode=https` / `mode=tcp` / `mode=port` 是 1:1 直通：一条用户连接借一条 work 连接，随该连接结束而关闭，不回池；keep-alive 由两端端到端保持。

### 3.5 通用规则

- 心跳与重连：control 每 `heartbeat_sec`(15s) `PING`，`max(2×heartbeat, 20s)`（默认 30s）无 `PONG` 判死并重连；重连退避 1s→2s→4s→5s（上限 5s，契约 §1.2.B）。
- 抢占：同 `client_id` 新 control 登录顶掉旧的（旧的收 `GOAWAY{"reason":"replaced"}`）。
- 容量：work 连接数超 `pool_max`(128) → `HELLO_ERR{code:"too_many"}`。
- 所有 work 连接（空闲池 + 就绪池 + 已附着）**都不发应用层心跳、不设空闲超时**；存活由 TCP keepalive 负责（30s 空闲开始探测、10s 间隔、3 次重试）。控制连接心跳只用于判定客户端在线/离线。
- 断线：control 断开 → 服务端立刻摘除该客户端全部 work 连接（就绪池 + 空闲池 + 复用池 + 已附着）与路由，`online=false`；重连后重建池（不复用旧连接）。

---

## 4. 已移除：mux（0x10–0x13 保留不用）

v1.1 删掉了 mux（一条连接多路复用）实现：它带来跨连接队头阻塞、大文件饿死小请求、两端用户态分帧拷贝，而连接池 + 乐观 ATTACH 已能覆盖并发（论证见 docs/archive/design.md §7）。`transport` / `stream_window` 配置字段一并删除；`0x10`–`0x13` 帧号保留不用，收到即按错模式帧处理（`GOAWAY{"reason":"wrong_mode_frame"}` 后断连）。

- 不再有流 ID、流状态机、`OPEN`/`DATA`/`WINDOW`/`CLOSE`、每流窗口。
- 不再有 `CLOSE.reason` 语义（连接结束由字节流 EOF/错误决定，见 §3）。
- 不再需要 `stream_window` 协商（`HELLO_OK` 只带 `session`/`heartbeat_sec`/`pool_target`）。

---

## 5. 心跳与超时

| 项 | 值 | 来源 |
|---|---|---|
| control `PING` 间隔 | `heartbeat_sec` = **15s** | 契约 §1.1 / §1.2.B |
| control 判死 | **max(2×`heartbeat_sec`, 20s)**（默认 30s）无 `PONG` → 关连接并重连 | 契约 §1.2.B |
| 所有数据连接（空闲 / 就绪 / 已附着） | 应用层**无心跳、无空闲超时**；`SO_KEEPALIVE` **30s** 空闲开始探测、**10s** 间隔、**3** 次重试（非 windows/apple） | 契约 §1.2.A/B |
| 控制连接 | 仍按 `heartbeat_sec`=15s `PING`、30s 无 `PONG` 判死（仅判在线/离线） | 契约 §1.2.B |
| 客户端 `dial local` | **5s**（绑定直连预拨、乐观附着同） | 契约 §1.2.A/B |
| 乐观附着首包缓冲 | **≤ 64 KiB**（dial 完成前到达的字节） | 契约 §1.2.B |
| HTTP 复用池空闲回收 | **60s** | 契约 §1.2.C / §2 |
| `mode=https` / `mode=tcp` / `mode=port` 空闲 | **不设超时**（由两端决定） | 契约 §2 |
| 握手（accept → HELLO_OK） | **【约定】** 5s | §13 裁定 5 |
| v2 `AUTH`（CHALLENGE → AUTH） | **10s** | 认证 v2 §2.0 |
| 写超时（整帧写出） | **【约定】** 10s | §13 裁定 5 |
| 上游响应头超时（仅 `mode=http`） | **【约定】** 60s | §13 裁定 5 |
| 网关首字节嗅探 / ClientHello 读完 | **【约定】** 5s | §13 裁定 5 |
| `STATS` 上报周期 | **【约定】** 客户端每 5s 一条 | §13 裁定 5 |

`PING` payload 8 字节 **【约定】** 写发送时刻毫秒时间戳（大端 u64），`PONG` 原样回填；仅调试/RTT 观测，不参与判死。

---

## 6. 同端口隧道入口：ALPN `pierce/1`（v1.1 已实现）

- 客户端可连 **:8443**（与浏览器同端口）：client TOML `server = "<网关>:8443"` + `tls = true`，握手带 `ALPN = ["pierce/1"]`；服务端选 `pierce/1` → 完成 TLS（证书用 `default_cert`；**未配置时服务端启动自动生成自签证书**）→ **TLS 之内跑 §1 帧协议**（首帧 `HELLO`）。
- ALPN 优先级：**`pierce/1` > `h2` > `http/1.1`**（§13 裁定 11）；`pierce/1` 命中时不再看 SNI。
- 客户端**必须**校验协商结果 == `pierce/1`，否则断开并回退 `:7000`（避免把帧写进一个 HTTP 连接）。
- 该入口只看 ALPN，不看 SNI（SNI 可能是 IP 或任意值）；证书选择顺序 `default_cert` → 自签。
- 认证仍靠 HELLO（默认 v2 HMAC 挑战应答，兼容 v1 token；TLS 只提供机密性）；自签场景 **【约定】** 客户端默认不校验证书链，可选支持 SHA-256 指纹固定（控制台显示指纹）。
- 入口只承载 control / work 连接，帧与 §1 完全一致（含 `HELLO.tunnel` 绑定直连）；`too_many` 等错误码口径相同。
- 客户端 `ca_file`（可选）用于校验服务端证书；缺省不校验证书链（适配自签），可配 SHA-256 指纹固定。
- 与 `:7000` 的差别：**只多一层 TLS**（省一个端口暴露，代价是握手 1 RTT 与Server 端 TLS CPU）；两种入口协议完全相同，e2e 覆盖「只用网关一个端口完成客户端接入 + 四档模式」。

---

## 7. 错误处理与 GOAWAY

- 发 `GOAWAY` 后不再开新流/新连接上的新工作，在飞流按 30s 宽限跑完，然后关 TCP。
- 收到 `GOAWAY`：停止在该连接上开新流（服务端），等在飞流结束；客户端随后补池。
- 协议错误（超长帧、保留帧 0x10–0x13、非法 stream、错模式帧）：**先发 `GOAWAY{"reason":…}` 再关**，不静默断连。未知 `type` 例外：记 warn 并跳过该帧，不关连接（§13 裁定 1）。
- 关连接先 `shutdown(WR)`、读掉对端残留再 close，避免 RST 丢帧（不设 `SO_LINGER=0`）。
- **【约定】** `ATTACH`（或绑定直连的 `HELLO_OK`）之后连接进裸模式：此时任何错误都只能用「关连接」表达，不能回帧。

---

## 8. 重连与退避

- control：指数退避 **1s → 2s → 4s → 5s**（上限 5s，契约 §1.2.B）；成功 `HELLO_OK` 后清零。
- `HELLO_ERR`（含 `auth_failed`）：同样退避，但日志限速（同一条 ≤ 1 条/60s）；`too_many` 退避起点提到 5s。
- `GOAWAY{"reason":"replaced"}`：不退避，立即退出并提示同 `client_id` 冲突。
- control 重连成功后：重新 `HELLO(role=control)` → 拿新 `session`/`pool_target` → **重建全部 work 连接**（不复用）→ 等 `CONFIG`。
- work 连接重拨：退避 **0.5s → 1s → 2s → 4s → 5s**（上限 5s）；收到 `NEED_WORK` 时立刻补拨、不受退避限制；绑定直连时重拨成功后还要重走 `dial local`（失败继续退避，不进就绪池）。
- 服务端：客户端离线后保留隧道配置（来自 `apply`），只置 `online=false`，不删路由。

---

## 9. 错误码表

### `HELLO_ERR.code`（契约定义）

| code | 触发 | 客户端行为 |
|---|---|---|
| `auth_failed` | `client_id` 不存在 / `token` 或 MAC 不匹配（常数时间比较）/ `allow_plain_token=false` 时收到 v1 | 退避重试，日志限速；hmac 客户端按 §2.0 在版本不支持时降级 |
| `bad_request` | `magic != "PIERCE"`、`version` 不是 1/2、JSON 解析失败、首帧非 `HELLO`、`role` 非法、**`tunnel` 不存在/不属于该 client/未 enabled** | 带 `tunnel` 时去掉它重连一次退回多隧道模式；v2 版本不支持时按 §2.0 降级 v1；否则长退避（上限 5s） |
| `too_many` | work 连接数超 `pool_max`；或超单 IP 连接配额 | 退避起点 5s |

> v3 起**没有 `ATTACH_ERR`**（0x32 保留不用）。客户端 dial 失败/未知隧道的可观测结果是**关闭该 work 连接**，网关侧表现为 EOF。

### dial 失败在网关侧的映射（契约 §1.2.B）

| 模式 | 现象 | 网关动作 |
|---|---|---|
| `mode=http` | work 连接 EOF（首包已发、无响应） | 回 `502`（GET/HEAD 无体可换一条重试一次） |
| `mode=https` / `mode=tcp` | work 连接 EOF | 关闭浏览器连接 |
| 任意 | 绑定直连时该连接已死 | 丢弃 + 就绪池下一条重试一次（仅首包未发出）；无可用 → 关浏览器连接 |
| 统计 | — | `dial_errors` +1（`STATS` 帧上报） |

### `GOAWAY.payload.reason`（**【约定】**）

`replaced` / `shutdown` / `frame_too_large` / `wrong_mode_frame` / `protocol_error` / `heartbeat_timeout` / `decode_error`（未知 `type` 不触发 `GOAWAY`，见 §1；`unknown_stream`/`window_*` 随 mux 一并废弃）

---

## 10. 网关侧 SNI / ALPN / 明文入口规则

### 10.1 首字节分类（契约 §2）

1. 首字节 `0x16` → TLS：读完整 ClientHello（record 头 5B + ≤16KiB 体，最多凑 64KiB），取 SNI（扩展 0）与 ALPN（扩展 16）。
2. ALPN 含 `pierce/1` → 隧道入口（§6）。
3. 否则按 SNI 查路由（`mode` 决定后续处理，见 10.2）。
4. 未知 SNI：有 `default_cert` → 用它终止后按 `Host` 再路由；仍不匹配 → 404（TLS 已建立）；无 `default_cert` → 断开。
5. 非 `0x16` → 明文 HTTP：读请求行 + `Host`；`mode=http` → L7 转发；`mode=https`/`mode=tcp` → 裸字节直通，**已读的首包必须原样转发**（不得丢弃、不得重新序列化）；不匹配 → 明文 404。

### 10.2 每档的 ALPN 与字节处理

| mode | Server 端 ALPN | Server 端对字节 | 证书 | 复用池 |
|---|---|---|---|---|
| `tcp` | **不终止**（透传，ALPN 由内网与浏览器协商） | 原样 | 内网自带 | 无 |
| `https`（默认） | 只宣告 `http/1.1`（浏览器只给 h2 时也回落 h1） | 终止 TLS 后**原样**转发，不改一个字节 | Server 端托管 | 无（连接级端到端复用） |
| `http` | `h2` → `http/1.1`（服务端偏好序） | 解析/改写 HTTP（h2 或 h1 → 内网 h1） | Server 端托管 | 有（32/60s） |

- 浏览器没带 ALPN → 按 `http/1.1`；只带未知协议 → 也按 `http/1.1`（不失败）。
- 证书选择：`certs[]` 精确域名 → 通配（最长后缀）→ `default_cert`；都无 → 断开。
- 通配只匹配左侧单标签（`*.example.com` 命中 `a.example.com`，不命中 `a.b.example.com`）。
- `path_prefix` 按路径段边界匹配（`/api` 不匹配 `/api2`）；仅 `mode=http` 生效（契约 §2）。

### 10.3 `mode=http` 的转发头规则（契约 §2）

**必须补**：`X-Forwarded-For`（浏览器 IP，已有则追加 `, <ip>`）、`X-Forwarded-Proto`（`https`/`http`）、`X-Forwarded-Host`（原始 `Host`）、`Via`（值为 `1.1 pierce`，已有则追加 `, 1.1 pierce`；契约 §2 简写为 `Via: pierce`）。

**必须删（hop-by-hop）**：`Connection` 及其列出的头名、`Keep-Alive`、`Proxy-Connection`、`Proxy-Authenticate`、`Proxy-Authorization`、`TE`、`Trailer`、`Transfer-Encoding`、`Upgrade`（101 路径除外）。

**必须保留**：方法、`path?query`（绝对形式改 origin-form）、`Host`（原始值）、端到端头；h2 侧头名小写。

**请求/响应体**：流式，不整包缓冲；响应保留状态码与头、删 hop-by-hop；`101 Upgrade` 后该连接退化为双向裸字节。

### 10.4 `mode=https` / `mode=tcp` 的直通规则（契约 §2）

- 每条浏览器连接借一条 work 连接：**绑定直连**从就绪池取 → **直接转发（零帧）**；**多隧道**从空闲池取 → 发 `ATTACH` 后**不等确认**立即转发。之后双向裸字节（Linux 优先 `splice`），**不改写任何字节**。
- keep-alive 由浏览器 ↔ 内网端到端保持；任一侧关闭/出错 → 关 work 连接（客户端补池）。
- **不设空闲超时**。
- 统计：只记字节与并发连接数，`requests` 记 **0**；`errors` 记建连/转发失败。

### 10.5 统计口径

- `rx_bytes` = 从公网收进；`tx_bytes` = 发回公网（契约 §3）。
- `requests` 只在 `mode=http` 计数（h1 一请求一次，h2 每 HEADERS 一次）；`https`/`tcp` 恒 0。
- `clients[].work_conns` = 该 client 当前 work 连接总数（就绪池 + 空闲池 + 复用池 + 已附着）；`idle_conns` = 就绪池 + 空闲池条数。
- `tunnels[].error`（契约 §3 新增）：绑定/启动失败原因，正常为空串；`mode=port` 绑定失败时 `online:false, error:"bind_failed: …"`（或 `port_not_allowed`），恢复后清空。
- 每隧道 atomic 累加，2s 汇总，不阻塞转发。

---

### 10.6 `mode=port`（端口直达，不经过嗅探）

- **独占绑定**：服务端为该隧道绑一个公开端口 `bind_port`（1–65535），缺省监听 `0.0.0.0`，可用 `bind_addr` 指定地址。**不嗅探、不解析、不路由**：accept 到连接 → 取一条 work 连接（就绪池零帧 / 空闲池 + 单向 `ATTACH{mode:"port"}`）→ 双向裸字节（splice）。契约 §2。
- **不参与 `:8443`**：`port` 隧道不进 SNI/Host 路由表；反之 `tcp`/`https`/`http` 隧道也不会出现在 `bind_port` 上。
- **冲突隔离**：`bind_port` 与 `gateway_listen` / `tunnel_listen` / 其它隧道端口冲突 → 该隧道 `bind_failed`，**其它隧道不受影响**。
- **`apply` 热生效**：新增/删除隧道或改 `bind_port` → 先绑新端口、再关旧监听，**在途连接不断**；新端口绑定失败则保留旧监听并在 `port_errors` 回报。
- **`port_range` 限制**：`ServerConfig.port_range`（如 `"10000-20000"`）非空时 `bind_port` 必须落在范围内，否则 `port_errors` 回报 `port_not_allowed`（隧道 `online:false`）。
- **错误回报**：`apply` 仍返回 `{"ok":true,"op":"apply","port_errors":{"<tunnel>":"bind_failed: …"}}`（成功的隧道不出现在 map 里）；`StatsSnapshot.tunnels[x].error` 同步该原因，`online:false`。
- **统计**：`rx_bytes`/`tx_bytes`/`active_streams`；`requests` 记 **0**（无 HTTP 语义）；`errors` 记建连/转发失败。
- 必填校验：`mode=port` 的隧道必须带 `bind_port`，否则 `apply` 返回 `{"ok":false,...,"error":{"code":"bad_request","message":"port tunnel requires bind_port"}}`（配置错误，非 `port_errors`）。

---

## 11. 一次页面加载（`mode=http`，h2，30 请求）

前提：control 已连、`pool_target` 32 条已预热、复用池为空、本屏 30 个并发请求（≤ 32，不触发补池）。

### 11.1 单隧道（绑定直连，就绪池）

```
t0  浏览器 → Server 端：TCP + TLS（session 复用则 0 RTT）                1 RTT
t0  h2 HEADERS × 30 到达                                            ——
 ①  路由 + 查 web1 复用池（空）                                     0 额外 RTT（内存）
 ②  从就绪池取 30 条（池里 32 条已拨好 local、已绑定 web1）           0 额外 RTT（零帧、零握手）
 ③  写 h1 请求（裸字节）                                            0 额外 RTT
 ④  响应流式回传                                                    0 额外 RTT
 ⑤  响应结束 + 内网 keep-alive 有效 → 回 web1 复用池                0 额外 RTT（本地）
    （并发 > 32 时：就绪池空 → NEED_WORK{count = 并发-32} → 客户端补 HELLO+dial  +1 RTT）
t1  页面后续请求 31..60
 ①  命中复用池（LIFO）                                              0 额外 RTT
```

### 11.2 多隧道（乐观 ATTACH）

```
 ②  从空闲池取 30 条（池里 32 条）                                  0 额外 RTT（已预热）
 ③  写 ATTACH{tunnel,mode} + **立刻**写 h1 请求（不等确认）          0 额外 RTT（网关侧不等待）
 ④  客户端 dial local（≤5s）后才开始回响应                          首包 TTFB 含 1 次内网拨号
    （期间浏览器字节在客户端缓冲 ≤64 KiB）
 ⑤  响应流式回传、响应结束回复用池                                  0 额外 RTT
```

**0 额外 RTT 的步骤**：①②③（网关侧）④⑤ 与全部复用池命中。**唯一要付 RTT 的**是 ③ 之后的内网拨号（仅冷连接、且仅 `mode=http` 多隧道/首屏）与补池（`NEED_WORK`）。

对照（同一页面，另两档）：
- `mode=https`：浏览器并行 6 条连接 → 6 次借连接（绑定直连零帧 / 多隧道 1 次 `ATTACH`）→ 30 个请求在这 6 条连接上按 h1 keep-alive 顺序发，Server 端 0 解析、可 splice。
- `mode=tcp`：同 `https`，但 TLS 由内网终止（Server 端不终止，少一次握手 CPU）。

**并发与池的匹配**（建议）：网关在 h2 `SETTINGS` 里宣告 `MAX_CONCURRENT_STREAMS = pool_target`（32），把浏览器并发压到池能承接的量，避免每屏都触发补池；要更高并发就把 `pool_target` 提到 ≥ 首屏并发（≤ `pool_max` 128）。

---

## 12. 四档模式在协议层的差异汇总

| 维度 | `port`（端口直达） | `tcp` | `https`（默认） | `http` |
|---|---|---|---|---|
| `ATTACH.mode` | `port` | `tcp` | `https` | `http` |
| 入口 | **独占 `bind_port`**（不经 8443 嗅探） | `:8443` + SNI 路由 | `:8443` + SNI 路由 | `:8443` + SNI/Host 路由 |
| Server 端是否终止 TLS | 否 | 否 | 是（只宣告 h1） | 是（h2 + h1） |
| Server 端是否解析 HTTP | 否 | 否 | 否 | 是 |
| 复用池 | 无 | 无 | 无 | 有（32/60s） |
| 空闲超时 | 无 | 无 | 无 | 流/连接空闲 60s（复用池回收） |
| 统计 `requests` | 0 | 0 | 0 | 计数 |
| `error` 字段 | `bind_failed` / `port_not_allowed` | — | — | — |
| 重试（GET/HEAD 无体） | 不适用 | 不适用 | 不适用 | 有一次 |
| 协议帧 | 同（绑定直连零帧；多隧道 1 个单向 `ATTACH`） | 同 | 同 | 同 |

## 13. 已裁定项与 v3 / v1.1 变更

本表是 17 条裁定的**唯一记录**（`docs/archive/spec.md` §10 只链接到这里）；契约 v3（§1.2 直连优先零握手）覆盖了其中 3、8 两条的执行方式：

| # | 裁定 / 变更 | 落点 |
|---|---|---|
| 1 | `flags` 保留置 0；未知 `type` 记 warn 并忽略该帧；**错模式帧**判协议错误，`GOAWAY` 后断连 | §1、§7 |
| 2 | JSON 帧 ≤ 65536；`WINDOW` 4B、`PING/PONG` 8B、`DATA` ≤ 32768；违反即协议错误 | §1 |
| 3 | **v3 覆盖**：不再「等 `ATTACH_OK`」——`ATTACH` 单向、不等确认即转发首包；**绑定直连更是零帧**；连接进入裸字节后不再有帧、也不再有 `PING` | §3.2、§3.3 |
| 4 | 应用层不做空闲保活；传输层 `SO_KEEPALIVE` 对**包括已附着在内**的所有数据连接生效 | §3.5、§5 |
| 5 | 超时：握手 5s、写 10s、上游响应头 60s、嗅探 5s、`STATS` 5s | §5 |
| 6 | control 判死 `max(2×heartbeat_sec, 20s)`（默认 30s）、重连退避 1s→5s（契约 §1.2.B 已回填） | §5、§8 |
| 7 | `NEED_WORK` 补到 `pool_target` 并按等待者数加拨；借不到最多等 5s；等待者上限 256；`idle + inflight ≤ pool_max` | §3.3 |
| 8 | **v3 覆盖**：`ATTACH_ERR` 已删除；dial 失败 = 关闭 work 连接 → 网关见 EOF → `mode=http` 回 502 / 直通关浏览器连接 | §9 |
| 9 | 同 `client_id` 新 control 登录**抢占**旧的（`GOAWAY{reason:"replaced"}`）；超 `pool_max` 回 `HELLO_ERR{code:"too_many"}` | §2、§9 |
| 10 | 通配域名只匹配左侧单标签；`path_prefix` 按路径段边界匹配；仅 `mode=http` 生效 | §10.2 |
| 11 | 转发保留原始 `Host`；`Via` 追加 `1.1 pierce`；ALPN 偏好 `pierce/1` > `h2` > `http/1.1`；`mode=https` 只宣告 `http/1.1` | §6、§10.2、§10.3 |
| 12 | `pierce/1` 入口用 `default_cert`（无则自签）；客户端默认不校验证书链，可选指纹固定 | §6 |
| 13 | `CONFIG` / `ATTACH` 用 `mode`（`http`/`https`/`tcp`/`port`，缺省 `https`）；client TOML 同步用 `mode` | §1、§2 |
| 14 | **v1.1 覆盖**：mux 已删除 → `HELLO_OK` 不再带 `stream_window` / `transport`，只有 `session`/`heartbeat_sec`/`pool_target` | §1、§4 |
| 15 | work 连接选择：取就绪/空闲/复用连接（每条连接同一时刻只承载 1 个连接） | §3.1 |
| 16 | 每隧道复用池上限 `http_idle_per_tunnel`=32；`pool_max`=128 是单客户端 work 连接总数上限 | §3.1、§3.4 |
| 17 | 内存：**空闲未附着连接不预分配读写缓冲**，附着后按需分配；32 条池稳态 < 5 MiB/客户端 | 下 |

### v3 新增实现约定（均已按契约 v3 与 spec D7 落实）

1. **`HELLO.tunnel` 校验**：服务端校验该 `tunnel` 存在、属于该 `client_id` 且 `enabled`，否则 `HELLO_ERR{code:"bad_request"}`；客户端去掉 `tunnel` 重连一次，退回多隧道模式。
2. **首包缓冲**：乐观附着下客户端在 `dial local` 完成前最多缓冲 **64 KiB**；超出则该连接按失败处理（关闭）。
3. **重试边界**：绑定直连的「换下一条重试一次」只在**首包尚未发出**时生效；首包已发出后任何失败都直接关浏览器连接（避免重复请求）。
4. **绑定直连的触发**：客户端只有 1 条 `enabled` 隧道时自动启用，或 client TOML `direct = true`；`apply` 变更隧道数量导致从 1 变多（或反之）时，重建池并按新形态重新 `HELLO`（带/不带 `tunnel`）。
5. **`idle_conns` 口径**：就绪池 + 空闲池（不含复用池、不含已附着），与 `work_conns` 一起供控制台展示。

实现要点（第 17 条）：空闲池/就绪池里的 work 连接只保留 socket + 记账，不持有读写缓冲；进入 ACTIVE 之后再按需分配 2×64 KiB 复用缓冲，连接关闭/回收时归还 bytes 池。

### 池默认值（v3.1）：`pool_target` 32 / `pool_low` 8 / `pool_max` 128


### v4 新增实现约定（`mode=port`）

1. `bind_port` 必填；缺失/非法（0、>65535）按配置错误处理：`apply` 返回 `ok:false` + `error.code="bad_request"`，而不是 `port_errors`。
2. `bind_addr` 缺省 `0.0.0.0`；`port_range` 非空时必须命中，否则 `port_errors{name:"port_not_allowed"}`。
3. `port_errors` 只列**失败**的隧道（成功不出现）；`apply` 整体仍 `ok:true`（一个端口绑不上不该让整份配置失败）。
4. `apply` 改 `bind_port`：先 `bind` 新端口 → 成功则关旧监听（在途连接继续跑完）；新端口失败则保留旧监听并回报。
5. `StatsSnapshot.tunnels[x].error` 与 `online` 联动：`error != ""` ⇒ `online=false`；重新绑定成功后清空并恢复 `online=true`。
6. `mode=port` 的隧道不进路由表（`domains`/`path_prefix` 被忽略），也不参与 `:8443` 的 SNI 匹配。

池大小 = 并发连接数：h1.1 一个页面约 6 条连接，3 个页面 ≈ 18 并发，32 条覆盖 ~5 个页面；不够时 `NEED_WORK` 补到 128。同时池也是吞吐聚合单位——单条 TCP 受 cwnd/RTT 与丢包限制（Mathis：`吞吐 ≈ MSS/(RTT·√p)`，30 ms RTT + 1% 丢包单流 ≈ 4 Mbps），16 条流可聚合到 ~60 Mbps（spec P10）。

### v1.1 变更（已按契约 v1.1 与 `docs/archive/spec.md` §11 落到正文）

1. **删除 mux**：帧 `0x10`–`0x13` 保留不用（收到按错模式帧 → `GOAWAY` 断连）；`transport` / `stream_window` 字段删除；`HELLO_OK` 只含 `session` / `heartbeat_sec` / `pool_target`；不再有流级状态机、流控与 `CLOSE.reason`。
2. **同端口隧道入口 `pierce/1` 已实现**（§6）：`default_cert` 缺省时服务端启动自动生成自签证书；client TOML 支持 `tls = true` 与 `ca_file`。
3. **直通路径 `splice` 零拷贝**：`port` / `tcp` / `https` 的搬字节路径均为双向 `splice(2)`（Linux），非 Linux 回退 `copy_buf` + 64 KiB 复用缓冲。
4. **池收敛为一个 `Pool`**（就绪 / 空闲 / 复用三态，§3.1）。
