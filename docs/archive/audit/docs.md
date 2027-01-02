# 文档与契约一致性审计（只读）

范围：`/workspace/pierce` 当前 HEAD。基准 = 代码（`rust/src`、`go/internal`、`web/src`）；被审对象 = `docs/contracts.md`、`docs/archive/spec.md`、`docs/archive/design.md`、`docs/protocol.md`、`docs/e2e.md`、`README.md`。
另见同批代码审计 `docs/archive/audit/code.md`（那份管代码结构，这份管文档与契约）。

分类：**D1** 文档写了代码没有 / **D2** 代码有文档没写 / **D3** 形状或默认值不一致 / **O** 过时 / **R** 冗余 / **X** 可执行性 / **S** 结构建议。

## 主表（26 条）

| 编号 | 类别 | 位置(file:line) | 问题 | 可验证后果 | 改法 |
|---|---|---|---|---|---|
| 1 | D2 | `rust/src/proto.rs:299,302` ↔ `docs/contracts.md:53` | HELLO payload 有 `work_conns`、`client_version`，契约 §1.1 只列 magic/version/client_id/token/role/tunnel | 照契约实现第二版客户端不会带 `client_version`，`StatsSnapshot.clients[].version` 永远空串（控制台「版本」列空白，且与 `docs/e2e.md` 宣称的版本展示矛盾） | 契约 §1.1 HELLO 行补两个字段并注明可选；顺手删死字段 `work_conns`（见代码审计 C15） |
| 2 | D2 | `go/internal/supervisor/types.go:59-66` ↔ `docs/contracts.md:207-208,222` | apply 载荷的 `clients[]` 实际含 `pool_target` / `pool_max` / `direct`（每客户端覆盖），§3 示例与正文只写了 `id`/`token`/`update` | 第二实现若照 §3 解析，会静默丢掉每客户端池覆盖：控制台把某客户端 `pool_target` 设为 64，实际仍跑全局 32（`ActiveConfig::pool_target_for` 永不命中） | §3 `clients[]` 示例与正文补三字段（`null`=继承全局/自动），与 §4 `PUT /api/clients/{id}` 对齐 |
| 3 | D2 | `rust/src/client.rs:67-76,157-165` ↔ `docs/contracts.md:363-380` | 客户端 TOML 有 `update_url` / `update_interval_sec` / `update_timeout_sec` / `update_keep_backups`（自检兜底），§5 客户端 TOML 块完全没有；`render_client_toml` 还会把它写进生成文件 | 关了服务端 `update_url` 的用户照 §5 手写配置，无法启用客户端自检更新（文档说「客户端自检是兜底」但没给字段）；反向：生成的 client.toml 与文档示例不一致，用户以为文件被写坏 | §5 客户端 TOML 块补四字段 + 一句「`update_url` 留空 = 关闭自检」，与 §7.6「下发优先、自检兜底」呼应 |
| 4 | D3 | `go/internal/api/dto.go:35` ↔ `docs/contracts.md:293` | `TunnelDTO` 有 `bind_addr`（`omitempty`），`Tunnel` TS 类型与 §3 `tunnels[]` 示例都没有；只有 §2 正文一句提到 | 前端/第三方按 TS 类型写代码拿不到 `bind_addr`（TS 不报错、运行期 `undefined`），`mode=port` 指定监听地址的隧道在控制台无法展示实际绑定地址 | `Tunnel` 类型加 `bind_addr?:string`，§3 示例补一行 |
| 5 | D3 | `go/internal/config/config.go:35` ↔ `docs/contracts.md:338-362` | §5 `pierced.toml` 示例块没有 `port_range`（正文 §2 与 §3 都提到它） | 照 §5 示例部署的人拿不到端口白名单入口，`mode=port` 可绑任意端口（安全默认被文档漏掉） | §5 示例补 `port_range = ""` 并注明「留空=不限制」 |
| 6 | D3 | `go/internal/api/api.go:63` ↔ `docs/contracts.md:261` | `/api/health` 注册在无鉴权 mux 上，但 §4 抬头写「除登录外都要 `Authorization: Bearer <jwt>`」 | 监控/探针按文档加 JWT 才能探活（多余依赖）；安全评审按文档以为 health 需鉴权，实际匿名可访问 | §4 抬头改为「除 `/api/health` 与登录外」，或单独注一行 |
| 7 | D3 | `docs/contracts.md:114-120` | 标题「三种隧道模式」，表里 4 行（tcp/https/http/port） | 新人以为 `port` 不是正式档；`docs/archive/spec.md:71`（D3「三档模式」）、`docs/archive/design.md:65,158,189`（「前三档」「网关三档」）沿用同一措辞，四处口径不一 | 统一为「四档模式」；`port` 单列说明（它不进 8443 路由） |
| 8 | D1 | `docs/protocol.md:37` ↔ `rust/src/server/tunnel.rs:209-215,343-347` | protocol 说 0x31/0x32「收到按未知 `type` 处理（记 warn 跳过，不关连接）」；代码把 `AttachOk`/`AttachErr` 归入 `wrong_mode_frame` → `GOAWAY` 断连 | 按 protocol 实现的对端在收到 0x31/0x32 时会继续用这条连接，被真实服务端单方面断连且原因不可预期（排障时会误判为网络问题） | protocol §1 该行改成「保留帧，收到即 `GOAWAY(wrong_mode_frame)`」，与 `contracts.md:59` 的描述一致 |
| 9 | D1 | `docs/archive/spec.md:134` ↔ `docs/contracts.md:76-77` | spec §10 裁定第 3 条仍写「`ATTACH` 后必须等 `ATTACH_OK` 才发裸字节（不流水线）」，而契约 §1.2.B 已改为「单向、不等确认」 | 这是「待确认约定」的裁定表，读者会当成最终裁决；照它实现就会做出契约明确禁止的 1 RTT 等待，且 `ATTACH_OK` 帧已被删除（`proto.rs` 无发送点） | 该行改成「v3 覆盖：`ATTACH` 单向、不等确认；连接此后无帧」（`protocol.md:383` 已是正确措辞，直接引用） |
| 10 | D1 | `docs/archive/spec.md:139` ↔ `docs/contracts.md:84` | 裁定第 8 条「`ATTACH_ERR` 映射 HTTP `502`」——`ATTACH_ERR` 已删除，实际是「客户端关 work 连接 → 网关见 EOF → 502」 | 读者会去找一个不存在的帧与映射表；`docs/protocol.md:241` 已写明正确语义，两份文档互相矛盾 | 删除该条或改为「dial 失败 = 关 work 连接 → EOF → 502」 |
| 11 | O | `docs/archive/spec.md:48` | 「契约 §1（帧表、pool 生命周期、mux 可选）」——mux 已删除，`contracts.md:36-37` 明确「只有一种」 | 读者去契约找「mux 可选」的开启方式，找不到；也会误判 pool/mux 仍是两条路线 | 改为「帧表、pool 生命周期（唯一数据面）」 |
| 12 | O | `docs/archive/spec.md:146-147` | §10 裁定 14/15 仍写「`HELLO_OK` 增加 `stream_window`（仅 mux 用）」「mux 模式才按在飞流最少」 | 字段已不存在（`HelloOkPayload` 只有 3 字段），照做会往 `HELLO_OK` 里加一个双方都不读的字段 | 两条标注「v1.1 作废」或删除 |
| 13 | O | `docs/archive/spec.md:124,126,127` | 里程碑 M2/M4「进行中」、M5「待 M2/M4」、验收写「P1–P8」（现有 P1–P11） | 阶段状态与指标编号已过期：读者以为 Rust 数据面未完成，而 `docs/e2e.md` 已是 45/45；P9–P11 无归属 | 三行状态改为「完成」，指标改 P1–P11；M5 改为「已完成（见 e2e.md）」 |
| 14 | O | `docs/archive/spec.md:151-158` | §11 标题「v1.1『优化 + 优雅』清单（本轮目标）」，O3 验收「`grep -r transport rust/ go/` 为空」 | 「本轮」是历史口吻；且 O3 的验收本身已过时（`docs/archive/design.md:320` 又把 `transport=quic` 写回路线图，见第 15 条） | 整节降级为「历史：v1.1 已交付」或移入 `docs/archive/`；删除 O3 的 grep 断言 |
| 15 | O | `docs/archive/design.md:320` | 路线图写「`transport=quic`（UDP 可用时）」——`transport` 配置字段已删除，契约里没有这个键 | 读者会去 `pierced.toml` 找 `transport` 开启 QUIC；实现者也可能按此加回字段，直接违背「只有 pool」 | 改成「新增 `transport` 维度需要契约变更（当前不存在）」或直接写「QUIC 传输（需先改契约）」 |
| 16 | O | `README.md:249` | 截图索引写「`01-login.png` … `05-certs.png`」，实际 `docs/shots/05-clients.png`、`06-certs.png`、`07-settings.png`；另有 43 个 `preview-*`/`version-*`/`c5-*`/`boot-*` 文件无任何索引 | 按 README 找「certs 截图」会打开 clients 页截图；43 个文件无归属，无法判断哪些是当期证据、哪些是历史 | 改为「`01-login` … `07-settings`」并加一行「其余 `preview-*`/`version-*` 为各版本视觉验收留档」 |
| 17 | O | `README.md:248`、`docs/e2e.md:26` | README 说 e2e「12 项用例」；e2e.md 标题写「45/45 PASS」，表内实际 34 行；`scripts/e2e.sh` 里 `ok "`+`check "`+`bad "` 共 46 处断言 | 三个数字互不相等，无法判断哪次运行的结论可信；回归时「45/45」这个基线无法复核 | 以脚本实际断言数为准重新生成 e2e.md 表格，README 只写「见 docs/e2e.md」不再复述数量 |
| 18 | R | `docs/contracts.md:51-70` ↔ `docs/protocol.md:26-43` | 帧表在两处各写一遍（type/名称/方向/payload/约束），字段说明已经漂移（见第 8 条） | 改一个帧语义要改两处；本次审计发现的 0x31/0x32 冲突正是双份维护的直接结果 | 契约保留唯一帧表；protocol §1 改为「帧格式见契约 §1.1，本文只讲时序/状态机」，删表 |
| 19 | R | `docs/archive/spec.md:130-148` ↔ `docs/protocol.md:377-396` | 17 条「裁定」两份逐条抄写，且已不同步（spec 第 3/8 条 vs protocol 第 3/8 条已改） | 同一条裁定两个版本，读者按 spec 实现会做出契约禁止的行为（第 9/10 条） | 裁定只留 `protocol.md §13`（它就是线协议细则），spec §10 改为一行链接 |
| 20 | R | `docs/archive/design.md:355-372` ↔ `docs/archive/frp-analysis.md:138-156` | 两张「frp 机制 → Pierce 取舍」表，列（连接池/多路复用/流控/证书/统计…）大量重合 | 改一处取舍（例如 pool 默认值、mux 结论）要同步两张表，很容易只改一张 | design 表删掉，改为「取舍论证见 frp-analysis §6」；design 只留「为什么 Go/Rust/React 这么分」 |
| 21 | R | `docs/contracts.md:114-120`、`docs/archive/design.md:54-58`、`docs/protocol.md:361-372` | 四档模式表三处（契约「三种」、design「四档」、protocol「四档差异」） | 新增/修改一档（如 `mode` 增加 `udp`）要同步三张表，且现有三张表的列含义并不完全一致（protocol 那张按「是否终止 TLS/是否解析」切） | 契约保留模式定义表；design 保留「为什么默认不解析」（判断），protocol 保留「协议层差异」（时序/统计口径），三者各删重复列 |
| 22 | R | `README.md:50-66` ↔ `docs/contracts.md:395-520` | README 内嵌「服务端自动更新（v1.4）」「服务端下发客户端更新（v1.5）」两节机制说明，与契约 §7 大量重复 | 更新规则（如 15 分钟超时、`skipped` 语义）改契约后 README 会立刻过期；README 越写越长，失去「一页入口」定位 | README 各留 2–3 行摘要 + 链接契约 §7；细节只留在契约 |
| 23 | X | `Makefile:31-32` | `make clean` 只删 `bin/`、`tmp-e2e/`，不清 `tmp-bench/`（`scripts/bench.sh` 产物，含 profiler JSON 与二进制） | `make clean` 后工作区仍有 `tmp-bench/`（已被 `.gitignore` 忽略但占空间）；新人误以为干净 | `rm -rf` 加 `$(ROOT)/tmp-bench` |
| 24 | X | `docs/contracts.md:382-393`、`README.md:236-243` | 仓库布局缺 `deploy/`、`Dockerfile.server`/`Dockerfile.client`、`docker-compose.yml`、`.github/workflows/`、`scripts/bench*`、`docs/archive/audit/`、`docs/frp-copy-review.md`、`docs/bench-baseline.json` | 按布局找部署文件找不到（`deploy/` 是 Docker 镜像与发布包的输入，缺了它 `Dockerfile.server:53` 的 COPY 无法解释）；审计产物无归属 | 两份布局都补 `deploy/`、构建发布三件套、`scripts/bench*`；README 加 `docs/archive/audit/`、`docs/frp-copy-review.md` |
| 25 | D3 | `docs/e2e.md:4` | 「复现：`bash scripts/e2e.sh`（或 `make e2e`）」但未记录脚本依赖（`go` 编译、`cargo` release 已存在、`web/dist`、`openssl`、`python3`、占用端口 18080/18443/17000/18081-18100/18444/19001-19003） | 别人在自己机器上跑失败时无法判断是环境缺件还是真回归（脚本会 `exit 1` 但只提示 `missing ...`） | e2e.md 头部加「前置条件」5 行清单（工具 + 端口），与 `scripts/e2e.sh` 头部注释对齐 |
| 26 | S | `README.md:1`、`docs/*.md` | 无「唯一真相」声明：帧字段在契约与 protocol 双份、裁定在 spec 与 protocol 双份、模式表三份 | 本次审计 10 条契约漂移里 6 条是双份维护导致；读者不知道以哪份为准 | 见下「建议文档结构」 |

## 建议文档结构（README 唯一入口）

| 文件 | 唯一职责（一句话） | 结论 |
|---|---|---|
| `README.md` | 定位 + 特性 + 快速开始 + 部署 + 最小配置 + 文档索引 | **保留**，并砍掉 v1.4/v1.5 机制细节（改链接） |
| `docs/contracts.md` | **唯一真相**：帧表/字段、apply 载荷、REST 形状、配置键与默认值、manifest schema | **保留并加强**：所有形状以它为准，其它文档只引用 |
| `docs/archive/spec.md` | 需求（R）+ 指标（P）+ ADR + 验收判定 | **保留**：删 §10 裁定表（链接 protocol §13）、§11 降级为历史 |
| `docs/archive/design.md` | 取舍与论证（为什么四档、为什么不解析 HTTP、为什么 pool、为什么删 mux、路线图） | **保留**：删与 frp-analysis 重复的取舍表、删四档定义表（链接契约 §2） |
| `docs/protocol.md` | 时序图、状态机、超时、重连退避、错误码、SNI/ALPN/转发头 | **保留**：删 §1 帧表（链接契约 §1.1） |
| `docs/archive/frp-analysis.md` + `docs/frp-copy-review.md` | frp 机制分析 + 抄/不抄审计 | **合并为 1 份** `docs/frp.md`（两份已互相引用且结论表重复） |
| `docs/e2e.md` | 某次运行的验收证据 | **降级为归档**：`docs/archive/e2e-<date>.md`；入口只留「最近一次全绿」摘要 |
| `docs/shots/` | 截图证据 | 保留，补一份 `INDEX.md`（哪张对应哪条验收项） |
| `docs/archive/audit/*` | 一次性审计产物 | 保留 |

**需要新增的最小集合：0 份**（只合并 2→1、删 3 类重复段落）。若必须新增，只加 `docs/shots/INDEX.md` 与 `docs/archive/` 目录。

## 未覆盖说明

- **控制口 NDJSON 的字段级漂移**：`contracts.md:174-260` 与 `go/internal/supervisor/{types,supervisor}.go` 已逐字段核对，未发现缺漏（`port_errors`、`event:log`、`update` 三处新增都已回填）。
- **manifest schema**：`contracts.md:395-460` 与 `go/internal/updater/manifest.go`、`rust/src/client_update.rs:65-110` 字段名一致；语义分叉（版本比较）属代码审计 C11，不在本文重复。
- **Web 端 API 调用形状**：`web/src/lib/api.ts` 与 `dto.go` 一致（含 `relay`/`ingress`/`update`），未发现额外漂移。
- **默认值核对**：`go/internal/config/config.go:46-72` 的 22 个默认值与 `contracts.md` §5/§7.2 一致（仅第 5 条的 `port_range` 是示例缺行，非默认值错误）。
