# Pierce 线协议细化（以 `docs/contracts.md` §1 为准）

本文**只细化**，不改契约字段名、端口、默认值。契约没规定、由实现补的约定标 **【约定】**（已由 `docs/spec.md` §10 裁定；v3 变更见 §13）。
所有整数大端；`u32` 无符号 32 位。默认 `transport="pool"`、默认隧道 `mode="https"`；**pool 模式直连优先、零握手**（契约 §1.2）。

---

## 1. 帧格式

```
 0        1        2                       6                       10
+--------+--------+-----------------------+-----------------------+
| type:1 | flags:1|      stream:u32       |      length:u32       |  payload[length]
+--------+--------+-----------------------+-----------------------+
```

- 固定头 **10 字节**（契约 §1.1），`length` 是 payload 字节数（不含头）。
- `stream = 0` → 连接级帧；`stream > 0` → 流帧（**仅 mux 模式**）。
- 长度校验：`DATA` 帧 payload ≤ **32768**（契约 §1.1）；其它帧 **【约定】** JSON ≤ 65536，`WINDOW` 必须 `length == 4`，`PING`/`PONG` 必须 `length == 8`；违反 → 协议错误 `GOAWAY{"reason":"frame_too_large"}` 后关连接。
- `flags`：**【约定】** 发送方置 0，接收方忽略未知位（前向兼容）。
- 解析必须流式：读满 10 字节头 → 按 `length` 读满 payload → 再处理下一帧。
- 写帧时把「头 + payload」拼进同一块复用缓冲后一次写出（配 `TCP_NODELAY`），避免两包。

### 帧类型与模式归属

| type | 名称 | 模式 | stream | payload | 约束 |
|---|---|---|---|---|---|
| 0x01 | HELLO | 共用 | 0 | JSON `{"magic":"PIERCE","version":1,"client_id":"home","token":"...","role":"control"\|"work","tunnel":"web1"}` | 每条连接第一帧；`tunnel` **可选**，仅**绑定直连**模式带（见 §3.2）；`version != 1` → `HELLO_ERR.bad_request` |
| 0x02 | HELLO_OK | 共用 | 0 | JSON `{"session":"<hex16>","heartbeat_sec":15,"transport":"pool","pool_target":32,"stream_window":4194304}` | 每条连接一次；`stream_window` 仅 mux 用 |
| 0x03 | HELLO_ERR | 共用 | 0 | JSON `{"code":"auth_failed"\|"bad_request"\|"too_many","message":"..."}` | 发完立即关连接 |
| 0x14 | PING | 共用 | 0 | 8 字节任意 | 收到即回 PONG，原样回填 |
| 0x15 | PONG | 共用 | 0 | 同上 | 只回应最近一次 PING |
| 0x16 | GOAWAY | 共用 | 0 | JSON `{"reason":"..."}` | 优雅关闭整条连接 |
| 0x20 | CONFIG | 共用 | 0 | JSON `{"tunnels":[{"name":"web1","mode":"https","local":"127.0.0.1:8080"}]}`（`mode` 缺省 `https`） | 仅 control 连接 |
| 0x21 | STATS | 共用 | 0 | JSON `{"tunnels":{"web1":{"rx_bytes":1,"tx_bytes":1,"dial_errors":0}}}` | 仅 control 连接 |
| 0x30 | ATTACH | pool | 0 | JSON `{"tunnel":"web1","mode":"https"}`（`mode` ∈ `http`\|`https`\|`tcp`\|`port`） | 仅 work 连接上、**单向、不等确认**；发完立刻可跟裸字节（§3.3） |
| 0x31 / 0x32 | —（已删除 `ATTACH_OK` / `ATTACH_ERR`） | — | — | 保留不用 | 收到按未知 `type` 处理（记 warn 跳过） |
| 0x33 | NEED_WORK | pool | 0 | JSON `{"count":4}` | 仅 control 连接，server→client |
| 0x10 | OPEN | mux | 新流 ID | JSON `{"tunnel":"web1","proto":"http"}` | 仅服务端发 |
| 0x11 | DATA | mux | >0 | 流数据（≤32768） | 只能发在已 OPEN 且本端未 CLOSE 的流上 |
| 0x12 | WINDOW | mux | >0 | 4 字节大端无符号增量 | `stream=0` → 协议错误 |
| 0x13 | CLOSE | mux | >0 | 可选 UTF-8 原因（半关闭） | ≤256 字节 |

**模式互斥**：`pool` 模式下收到 `OPEN`/`DATA`/`WINDOW`/`CLOSE`、`mux` 模式下收到 `ATTACH`/`NEED_WORK` → 协议错误 `GOAWAY{"reason":"wrong_mode_frame"}` 后断连。未知 `type`（含 0x31/0x32）→ **记 warn 并按 `length` 跳过该帧，不关连接**（spec §10.1）。

**字段名**：`CONFIG.tunnels[].mode` 与 `ATTACH.mode` 取 `http` | `https` | `tcp` | `port`，缺省 `https`（契约 §1.1）；`OPEN`（仅 mux）沿用契约里的 `proto` 键，取值同集合。实现按宽松接收处理（`mode` / `proto` 两种键名都认），发送一律按契约原文写。

---

## 2. 握手时序

### 2.1 单隧道客户端 = 绑定直连（默认形态，零帧直通）

```
client                                              server(:7000 或 :8443/ALPN pierce/1)
  │  ── TCP connect ─────────────────────────────────────>│
  │  HELLO {magic,version:1,client_id:"home",token,       │ 校验 magic/version/token
  │         role:"control", tunnel:"web1"} ──────────────>│ 校验 tunnel 归属该 client 且 enabled
  │  <── HELLO_OK {session:"a1b2…",heartbeat_sec:15,      │ 路由表 online=true
  │        transport:"pool",pool_target:32,               │
  │        stream_window:4194304} ────────────────────────│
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
  │  ── PONG(8B) ────────────────────────────────────────>│ 45s（3×）无 PONG 判死并重连
  │  ── STATS {tunnels:{…}} ─────────────────────────────>│ 每 5s
  │                                                       │
  │  <── 浏览器字节（网关 splice 直写，**零帧**）─────────│
```

### 2.2 多隧道客户端 = 乐观附着（ATTACH 单向，不等确认）

```
client                                              server(:7000)
  │  HELLO {…, role:"control"}（不带 tunnel）────────────>│
  │  <── HELLO_OK {session,heartbeat_sec:15,              │
  │        transport:"pool",pool_target:32,…} ────────────│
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
- `role="control"`：`HELLO_OK` 里的 `transport`/`pool_target`/`heartbeat_sec`/`stream_window` 以此为准。`role="work"`：客户端**忽略**这几个字段（只用 control 那份）。
- `HELLO.tunnel`（可选）：出现即表示该连接走**绑定直连**（§3.2）。**【约定】** 服务端校验 `tunnel` 存在、属于该 `client_id` 且 `enabled`，否则回 `HELLO_ERR{code:"bad_request"}`；客户端收到后去掉 `tunnel` 重连一次，退回多隧道模式（乐观附着）。
- 同一 `client_id` 重复 control 登录：**【约定】** 新连接顶掉旧连接（旧连接收 `GOAWAY{"reason":"replaced"}` 后关）；`too_many` 只用于 work 连接数超 `pool_max` 或超连接配额。
- `mode=port` 的隧道在协议层与 `https`/`tcp` **完全同构**：绑定直连时 `HELLO.tunnel` 指向该 port 隧道名（客户端预拨 `local`），多隧道时 `ATTACH{mode:"port"}`；差别只在网关侧——它**不经过 `:8443` 的嗅探与路由**，而是独占一个 `bind_port`（§10.6）。
- `session` 是服务端生成的 16 字符 hex；work 连接**不携带** session，靠 `client_id` + `token` 归属（重连后旧 work 连接才能被正确摘除，契约 §1.2 断线语义）。

---

## 3. pool 模式生命周期（默认，直连优先、零握手）

### 3.1 三种池

| 池 | 谁维护 | 连接状态 | 参数 | 用途 |
|---|---|---|---|---|
| **就绪池**（绑定直连） | 服务端 per client（单隧道时） | 已 `HELLO(tunnel)` + 已 `dial local`，**未附着帧** | `pool_target` 32、`pool_low` 8、`pool_max` 128 | 网关直接取用 → **零帧 splice** |
| **空闲池**（多隧道） | 服务端 per client | 已 `HELLO`，未绑定隧道、未拨内网 | 同上 | 网关取用 → 写 `ATTACH` 后立刻转发 |
| **隧道复用池**（仅 `mode=http`） | 服务端 per 隧道 | 已 `ATTACH` 且内网 keep-alive 有效 | `http_idle_per_tunnel` 32、空闲 60s | 下一个 HTTP 请求直接复用 |

四档模式（`port`/`tcp`/`https`/`http`）都从**就绪池**（单隧道）或**空闲池**（多隧道）取连接；只有 `mode=http` 另有复用池。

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
- 空闲就绪连接：55s 无活动 → 服务端 `PING` 保活；90s → 关闭（客户端自动补）。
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
- 补池：服务端空闲池 < `pool_low`(8) → control 发 `NEED_WORK{count = pool_target - idle}`（去抖 ≤ 1 次/秒，`idle + inflight ≤ pool_max` 128，spec §10.7）；客户端本地也保证空闲池 ≥ `pool_target`。

### 3.4 C. HTTP 复用（仅 `mode=http`，契约 §1.2.C）

- 网关对该隧道维护「已附着、内网侧 keep-alive 仍有效」的连接池：`http_idle_per_tunnel` 32、空闲 60s 回收。
- 响应结束且内网侧未关闭（HTTP/1.1 默认长连接或 `Connection: keep-alive`）→ work 连接回该隧道复用池；**下一个请求直接复用，内网 TCP 都不重拨**（取用建议 LIFO）。
- `mode=https` / `mode=tcp` / `mode=port` 是 1:1 直通：一条用户连接借一条 work 连接，随该连接结束而关闭，不回池；keep-alive 由两端端到端保持。

### 3.5 通用规则

- 心跳与重连：control 每 `heartbeat_sec`(15s) `PING`，45s（3×）无 `PONG` 判死并重连；重连退避 1s→2s→…→30s（契约 §1.2.B）。
- 抢占：同 `client_id` 新 control 登录顶掉旧的（旧的收 `GOAWAY{"reason":"replaced"}`）。
- 容量：work 连接数超 `pool_max`(128) → `HELLO_ERR{code:"too_many"}`。
- 空闲 work 连接（就绪池 + 空闲池）55s 无活动 → `PING`；90s → 关闭（客户端自动补）。**只适用于未附着连接**；已附着连接不再有帧、不再有 PING。
- 断线：control 断开 → 服务端立刻摘除该客户端全部 work 连接（就绪池 + 空闲池 + 复用池 + 已附着）与路由，`online=false`；重连后重建池（不复用旧连接）。

---

## 4. mux 模式（可选，`transport="mux"`）

- work 连接即 mux 会话；`pool_target` 语义变为**会话条数**（默认 2）；服务端开流（流 ID 每连接从 1 递增的 u32，客户端不得开流）。
- 流状态机：

```
              OPEN(s→c, stream=id)
   IDLE ─────────────────────────────► OPEN
                                        │
                     ┌──────────────────┼──────────────────┐
                     │ 本端 CLOSE        │ 对端 CLOSE        │
                     ▼                  │                  ▼
             HALF_CLOSED_LOCAL          │         HALF_CLOSED_REMOTE
                     │                  │                  │
                     │ 对端 CLOSE        │        本端 CLOSE │
                     └──────────────────┴──────────────────► CLOSED
    会话死亡 / 协议错误 / 空闲超时 ──────────────────────────► CLOSED（强制）
```

- 流控算术（每流每方向独立窗口，初始 = `HELLO_OK.stream_window`，默认 4194304 = 4 MiB；契约 §1.3）：

```
发送： need = min(remaining_payload, S, 32768)
      if need == 0: 挂起该流等 WINDOW（不得超发、不得丢数据）
      send DATA(need); S -= need
接收： 收到 DATA(n): R -= n（R < 0 → GOAWAY{"reason":"window_violation"}）
      消费 m 字节: consumed += m; R += m
      if consumed >= threshold: send WINDOW(stream, consumed); consumed = 0
      threshold = min(1 MiB, max(1, stream_window/2))    // 默认 4 MiB 窗口 → 1 MiB
```

- `WINDOW` 增量 u32、单次 ≤ `stream_window`；`S += inc` 饱和加，溢出 → `GOAWAY{"reason":"window_overflow"}`；无连接级窗口（`stream=0` 的 `WINDOW` 非法）。
- 不得预支额度（只在真实消费后回 `WINDOW`）。
- 会话空闲保活同 §3.5（55s/90s）；`GOAWAY` 宽限 30s【约定】，宽限结束给在飞流补 `CLOSE(reason:"work_conn_closed")`。
- 流结束/错误语义：`CLOSE` 半关闭；流空闲（**仅 `mode=http`**：60s）→ `CLOSE(reason:"idle_timeout")`；`mode=https`/`tcp` 的直通流不设空闲超时。
- `stream_window` 由 `HELLO_OK` 下发，客户端据此初始化每流窗口（不需要本地配置）。

---

## 5. 心跳与超时

| 项 | 值 | 来源 |
|---|---|---|
| control `PING` 间隔 | `heartbeat_sec` = **15s** | 契约 §1.1 / §1.2.B |
| control 判死 | **45s**（3×`heartbeat_sec`）无 `PONG` → 关连接并重连 | 契约 §1.2.B |
| 空闲 work 连接保活（**仅未附着**） | 空闲 **55s** → `PING`；**90s** 无活动 → 关闭（客户端补） | 契约 §1.2.A/B |
| 已附着 / 就绪池里被取走的连接 | **无心跳**（已进裸字节模式） | 契约 §1.2.B |
| 客户端 `dial local` | **5s**（绑定直连预拨、乐观附着同） | 契约 §1.2.A/B |
| 乐观附着首包缓冲 | **≤ 64 KiB**（dial 完成前到达的字节） | 契约 §1.2.B |
| HTTP 复用池空闲回收 | **60s** | 契约 §1.2.C / §2 |
| `mode=https` / `mode=tcp` / `mode=port` 空闲 | **不设超时**（由两端决定） | 契约 §2 |
| 握手（accept → HELLO_OK） | **【约定】** 5s | spec §10.5 |
| 写超时（整帧写出） | **【约定】** 10s | spec §10.5 |
| 上游响应头超时（仅 `mode=http`） | **【约定】** 60s | spec §10.5 |
| 网关首字节嗅探 / ClientHello 读完 | **【约定】** 5s | spec §10.5 |
| `STATS` 上报周期 | **【约定】** 客户端每 5s 一条 | spec §10.5 |

`PING` payload 8 字节 **【约定】** 写发送时刻毫秒时间戳（大端 u64），`PONG` 原样回填；仅调试/RTT 观测，不参与判死。

---

## 6. 隧道入口：同端口 `ALPN pierce/1`（可选）

- 客户端可连 **:8443**（与浏览器同端口）：TLS ClientHello 带 `ALPN = ["pierce/1"]`；服务端选 `pierce/1` → 完成 TLS（证书用 `default_cert`，缺省时启动时自动生成自签 P-256）→ **TLS 之内跑 §1 帧协议**（首帧 `HELLO`）。
- ALPN 优先级：**`pierce/1` > `h2` > `http/1.1`**（spec §10.11）；`pierce/1` 命中时不再看 SNI。
- 客户端**必须**校验协商结果 == `pierce/1`，否则断开并回退 `:7000`（避免把帧写进一个 HTTP 连接）。
- 该入口只看 ALPN，不看 SNI（SNI 可能是 IP 或任意值）；证书选择顺序 `default_cert` → 自签。
- 认证仍靠 `HELLO.token`（TLS 只提供机密性）；自签场景 **【约定】** 客户端默认不校验证书链，可选支持 SHA-256 指纹固定（控制台显示指纹）。
- 入口只承载 control / work 连接，帧与 §1 完全一致（含 `HELLO.tunnel` 绑定直连）；`too_many` 等错误码口径相同。
- 与 `:7000` 的差别：**只多一层 TLS**（省一个端口暴露，代价是握手 1 RTT 与边缘 TLS CPU）。默认仍用 `:7000`。

---

## 7. 错误处理与 GOAWAY

- 发 `GOAWAY` 后不再开新流/新连接上的新工作，在飞流按 30s 宽限跑完，然后关 TCP。
- 收到 `GOAWAY`：停止在该连接上开新流（服务端），等在飞流结束；客户端随后补池。
- 协议错误（超长 DATA、未知流、窗口违约、非法 stream、错模式帧）：**先发 `GOAWAY{"reason":…}` 再关**，不静默断连。未知 `type` 例外：记 warn 并跳过该帧，不关连接（spec §10.1）。
- 关连接先 `shutdown(WR)`、读掉对端残留再 close，避免 RST 丢帧（不设 `SO_LINGER=0`）。
- **【约定】** `ATTACH`（或绑定直连的 `HELLO_OK`）之后连接进裸模式：此时任何错误都只能用「关连接」表达，不能回帧。

---

## 8. 重连与退避

- control：指数退避 **1s → 2s → 4s → 8s → 16s → 30s**（上限 30s，契约 §1.2.B）+ **【约定】** ±20% 抖动；成功 `HELLO_OK` 后清零。
- `HELLO_ERR`（含 `auth_failed`）：同样退避，但日志限速（同一条 ≤ 1 条/60s）；`too_many` 退避起点提到 5s。
- `GOAWAY{"reason":"replaced"}`：不退避，立即退出并提示同 `client_id` 冲突。
- control 重连成功后：重新 `HELLO(role=control)` → 拿新 `session`/`pool_target` → **重建全部 work 连接**（不复用）→ 等 `CONFIG`。
- work 连接重拨：退避 **0.5s → 1s → 2s → 4s**（上限 10s，加抖动）；绑定直连时重拨成功后还要重走 `dial local`（失败继续退避，不进就绪池）。
- 服务端：客户端离线后保留隧道配置（来自 `apply`），只置 `online=false`，不删路由。

---

## 9. 错误码表

### `HELLO_ERR.code`（契约定义）

| code | 触发 | 客户端行为 |
|---|---|---|
| `auth_failed` | `client_id` 不存在 / `token` 不匹配（常量时间比较） | 退避重试，日志限速 |
| `bad_request` | `magic != "PIERCE"`、`version != 1`、JSON 解析失败、首帧非 `HELLO`、`role` 非法、**`tunnel` 不存在/不属于该 client/未 enabled** | 带 `tunnel` 时去掉它重连一次退回多隧道模式；否则长退避（30s） |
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

`replaced` / `shutdown` / `frame_too_large` / `unknown_stream` / `wrong_mode_frame` / `window_violation` / `window_overflow` / `protocol_error` / `heartbeat_timeout` / `decode_error`（未知 `type` 不触发 `GOAWAY`，见 §1）

### mux 模式 `CLOSE.payload` 原因（**【约定】**，仅 mux）

| reason | 含义 | 网关侧结果 |
|---|---|---|
| `local_closed` | 本地服务正常关闭（EOF） | 正常结束响应 |
| `dial_failed` | 拨 local 失败 | 502 |
| `upstream_timeout` | 60s 无响应头 | 504 |
| `idle_timeout` | 流空闲（仅 `mode=http`，60s） | 502（响应未完成时） |
| `work_conn_closed` | 会话死亡，流被强杀 | 502；GET/HEAD 无体重试一次 |
| `client_offline` / `shutdown` / `protocol_error` / `internal` | 同上语义 | 502 |

无法识别的 reason 按 `internal` 处理，不因此报协议错误。

---

## 10. 网关侧 SNI / ALPN / 明文入口规则

### 10.1 首字节分类（契约 §2）

1. 首字节 `0x16` → TLS：读完整 ClientHello（record 头 5B + ≤16KiB 体，最多凑 64KiB），取 SNI（扩展 0）与 ALPN（扩展 16）。
2. ALPN 含 `pierce/1` → 隧道入口（§6）。
3. 否则按 SNI 查路由（`mode` 决定后续处理，见 10.2）。
4. 未知 SNI：有 `default_cert` → 用它终止后按 `Host` 再路由；仍不匹配 → 404（TLS 已建立）；无 `default_cert` → 断开。
5. 非 `0x16` → 明文 HTTP：读请求行 + `Host`；`mode=http` → L7 转发；`mode=https`/`mode=tcp` → 裸字节直通，**已读的首包必须原样转发**（不得丢弃、不得重新序列化）；不匹配 → 明文 404。

### 10.2 每档的 ALPN 与字节处理

| mode | 边缘 ALPN | 边缘对字节 | 证书 | 复用池 |
|---|---|---|---|---|
| `tcp` | **不终止**（透传，ALPN 由内网与浏览器协商） | 原样 | 内网自带 | 无 |
| `https`（默认） | 只宣告 `http/1.1`（浏览器只给 h2 时也回落 h1） | 终止 TLS 后**原样**转发，不改一个字节 | 边缘托管 | 无（连接级端到端复用） |
| `http` | `h2` → `http/1.1`（服务端偏好序） | 解析/改写 HTTP（h2 或 h1 → 内网 h1） | 边缘托管 | 有（32/60s） |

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
t0  浏览器 → 边缘：TCP + TLS（session 复用则 0 RTT）                1 RTT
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
- `mode=https`：浏览器并行 6 条连接 → 6 次借连接（绑定直连零帧 / 多隧道 1 次 `ATTACH`）→ 30 个请求在这 6 条连接上按 h1 keep-alive 顺序发，边缘 0 解析、可 splice。
- `mode=tcp`：同 `https`，但 TLS 由内网终止（边缘不终止，少一次握手 CPU）。

**并发与池的匹配**（建议）：网关在 h2 `SETTINGS` 里宣告 `MAX_CONCURRENT_STREAMS = pool_target`（32），把浏览器并发压到池能承接的量，避免每屏都触发补池；要更高并发就把 `pool_target` 提到 ≥ 首屏并发（≤ `pool_max` 128）。

---

## 12. 四档模式在协议层的差异汇总

| 维度 | `port`（端口直达） | `tcp` | `https`（默认） | `http` |
|---|---|---|---|---|
| `ATTACH.mode` | `port` | `tcp` | `https` | `http` |
| 入口 | **独占 `bind_port`**（不经 8443 嗅探） | `:8443` + SNI 路由 | `:8443` + SNI 路由 | `:8443` + SNI/Host 路由 |
| 边缘是否终止 TLS | 否 | 否 | 是（只宣告 h1） | 是（h2 + h1） |
| 边缘是否解析 HTTP | 否 | 否 | 否 | 是 |
| 复用池 | 无 | 无 | 无 | 有（32/60s） |
| 空闲超时 | 无 | 无 | 无 | 流/连接空闲 60s（复用池回收） |
| 统计 `requests` | 0 | 0 | 0 | 计数 |
| `error` 字段 | `bind_failed` / `port_not_allowed` | — | — | — |
| 重试（GET/HEAD 无体） | 不适用 | 不适用 | 不适用 | 有一次 |
| 协议帧 | 同（绑定直连零帧；多隧道 1 个单向 `ATTACH`） | 同 | 同 | 同 |

## 13. 已裁定项与 v3 变更

`docs/spec.md` §10 的 17 条裁定已全部落到正文；契约 v3（§1.2 直连优先零握手）覆盖了其中 3、8 两条的执行方式：

| # | 裁定 / 变更 | 落点 |
|---|---|---|
| 1 | `flags` 保留置 0；未知 `type` 记 warn 并忽略该帧；**错模式帧**判协议错误，`GOAWAY` 后断连 | §1、§7 |
| 2 | JSON 帧 ≤ 65536；`WINDOW` 4B、`PING/PONG` 8B、`DATA` ≤ 32768；违反即协议错误 | §1 |
| 3 | **v3 覆盖**：不再「等 `ATTACH_OK`」——`ATTACH` 单向、不等确认即转发首包；**绑定直连更是零帧**；连接进入裸字节后不再有帧、也不再有 `PING` | §3.2、§3.3 |
| 4 | 55s/90s 空闲保活**只适用于未附着连接**；已附着连接无心跳 | §3.5、§5 |
| 5 | 超时：握手 5s、写 10s、上游响应头 60s、嗅探 5s、`STATS` 5s | §5 |
| 6 | control 判死 45s（3×`heartbeat_sec`）、重连退避 1s→30s（契约 §1.2.B 已回填） | §5、§8 |
| 7 | `NEED_WORK.count = pool_target - idle`；去抖 ≤ 1 次/秒；`idle + inflight ≤ pool_max` | §3.3 |
| 8 | **v3 覆盖**：`ATTACH_ERR` 已删除；dial 失败 = 关闭 work 连接 → 网关见 EOF → `mode=http` 回 502 / 直通关浏览器连接 | §9 |
| 9 | 同 `client_id` 新 control 登录**抢占**旧的（`GOAWAY{reason:"replaced"}`）；超 `pool_max` 回 `HELLO_ERR{code:"too_many"}` | §2、§9 |
| 10 | 通配域名只匹配左侧单标签；`path_prefix` 按路径段边界匹配；仅 `mode=http` 生效 | §10.2 |
| 11 | 转发保留原始 `Host`；`Via` 追加 `1.1 pierce`；ALPN 偏好 `pierce/1` > `h2` > `http/1.1`；`mode=https` 只宣告 `http/1.1` | §6、§10.2、§10.3 |
| 12 | `pierce/1` 入口用 `default_cert`（无则自签）；客户端默认不校验证书链，可选指纹固定 | §6 |
| 13 | `CONFIG` / `ATTACH` 用 `mode`（`http`/`https`/`tcp`，缺省 `https`）；client TOML 同步用 `mode` | §1、§2 |
| 14 | `HELLO_OK` 带 `stream_window`（仅 mux 用）；客户端不需要本地配置该值 | §1、§4 |
| 15 | work 连接选择：pool 模式取就绪/空闲连接；mux 模式才按「在飞流最少」 | §3.1、§4 |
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
