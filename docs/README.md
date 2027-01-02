# Pierce 文档索引

## 现行文档（6 份，各有唯一职责）

| 文档 | 一句话职责 |
|---|---|
| [`contracts.md`](contracts.md) | **唯一接口契约**：线协议帧与字段、公网入口与站点、控制口、REST API、配置与默认值、更新、快照形状 |
| [`protocol.md`](protocol.md) | **数据面线协议细节**：握手/认证、ATTACH、池生命周期、超时、重连退避、错误码、SNI/ALPN/转发头 |
| [`model.md`](model.md) | **隧道与入口模型**：站点（`kind=site`）、端口映射（`kind=port`）、公网入口单组不分组、出站 2×2、路由与路径、控制面展开 |
| [`ops.md`](ops.md) | **运维手册**：部署、更新（上传包）、排障（日志/指标、502/503、证书警告与 404、重连） |
| [`e2e.md`](e2e.md) | **验收脚本说明**：`scripts/e2e.sh` 覆盖范围、复现方式、性能基线与已知差距（排障见 [`ops.md`](ops.md)） |
| [`stability-soak.md`](stability-soak.md) | **压测报告**：15 分钟混合负载的稳定性数据（保留为报告） |

辅助数据（非文档）：`bench-baseline.json`、`bench-v3.json`、`shots/`（控制台截图）。

## 历史归档（`archive/`）

| 文件 | 性质 | 一句话说明 |
|---|---|---|
| [`archive/spec.md`](archive/spec.md) | 历史 | v1 需求 → 指标（P1–P11）→ 验收与通信优化基线；已被 `contracts.md` / `protocol.md` / `e2e.md` 取代 |
| [`archive/design.md`](archive/design.md) | 历史 | v2.2 设计总览（四档 mode 时代）；v3 模型见 `model.md` |
| [`archive/spec-v3.md`](archive/spec-v3.md) | 历史 | v3 站点/端口模型原始规格与迁移规则；模型部分已并入 `model.md`，迁移留在 `contracts.md` §5 |
| [`archive/spec-entry-2x2.md`](archive/spec-entry-2x2.md) | 历史 | v3.3 入口单组 + 出站 2×2 设计稿；语义已并入 `model.md` |
| [`archive/frp-analysis.md`](archive/frp-analysis.md) | 研究 | frp 机制源码对照与「抄 / 不抄」审计 |
| [`archive/design-rethink.md`](archive/design-rethink.md) | 研究 | 设计反思：连接数/并发/内存预算 |
| [`archive/study-frp.md`](archive/study-frp.md) | 研究 | frp 代码级研究（commit `ffbcb41`，每条带 `文件:行`） |
| [`archive/study-proxydeck.md`](archive/study-proxydeck.md) | 研究 | ProxyDeck 代码级研究（性能相关实现对照） |
| [`archive/perf-v3.md`](archive/perf-v3.md) | 数据 | 性能设计与阶段记录（含 P0/P1 实测） |
| [`archive/perf-code-read.md`](archive/perf-code-read.md) | 数据 | 自身代码的逐行性能问题清单（L1–L7） |
| [`archive/audit/code.md`](archive/audit/code.md) | 历史审计 | 代码优雅化审计（18 条） |
| [`archive/audit/docs.md`](archive/audit/docs.md) | 历史审计 | 文档与契约一致性审计（26 条） |

> 归档文档保持原样（仅统一术语与修正链接），不再随代码更新；设计决策请以现行 6 份为准。
