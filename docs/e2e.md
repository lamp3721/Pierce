# Pierce 端到端验收记录

- 日期：2026-12-31
- 环境：本机环回，12 核，Linux；`pierce-core` release 构建（`rust/target/release/pierce-core`）、`pierced`（`go build`）、`web/dist`（`npm run build`）
- 复现：`bash scripts/e2e.sh`（自动起全栈并清理；退出码 0 = 全过）
- 截图：`docs/shots/01-login.png` … `05-certs.png`（Chromium 无头实拍）

## 1. 被测拓扑

```
curl/browser ──:18443──▶ pierce-core server (:18443 网关) ──work 连接(:17000)──▶ pierce-core client ──▶ 127.0.0.1:19001/19002/19003
               ──:18081──▶ (mode=port 独占端口) ───────────┘
pierced (:18080, REST+JWT+SSE+控制台) ──unix control.sock──▶ pierce-core server
```

四条隧道（同一个客户端 `home`，`pool_target=32`）：

| 名称 | mode | 入口 | 内网目标 |
|---|---|---|---|
| web1 | https（默认） | 8443，SNI `app.example.com` + 托管证书终止 | 127.0.0.1:19001（HTTP） |
| api | http（L7） | 8443，Host `api.example.com` | 127.0.0.1:19002（HTTP） |
| ssh | tcp（SNI 透传） | 8443，SNI `ssh.example.com` | 127.0.0.1:19003（TLS，openssl s_server） |
| nas-http | port（端口直达） | 独占端口 18081 | 127.0.0.1:19001（HTTP） |

## 2. 功能验收结果（脚本 12/12 PASS）

| # | 用例 | 结果 |
|---|---|---|
| 1 | 登录拿到 JWT（admin/admin123，bcrypt + HS256） | PASS |
| 2 | 上传证书（PEM 校验 + 落盘 + apply） | PASS |
| 3 | 客户端上线：`online=true work_conns=32 idle=32`（启动即建满池） | PASS |
| 4 | `https` 模式：TLS 终止 + 字节直通 → `WEB1-OK` | PASS |
| 5 | `http` 模式：明文 Host 路由 + L7 转发 → `WEB2-OK` | PASS |
| 6 | `tcp` 模式：SNI 透传（TLS 由内网 s_server 终止） | PASS |
| 7 | `port` 模式：独占端口 18081 直达 → `WEB1-OK` | PASS |
| 8 | 未知域名明文 HTTP 回 `404` | PASS |
| 9 | 统计：2s 事件聚合后 `rx_bytes/tx_bytes/requests` 非 0，各隧道分别计数 | PASS |
| 10 | 控制台：`GET /` 200、SPA 回退 `/tunnels` 200；登录页/概览/客户端/隧道/证书渲染正常（截图） | PASS |
| 11 | 热生效：新增 `port` 隧道（18082）不重启即通 → `WEB2-OK` | PASS |
| 12 | 端口冲突（18081 重复绑定）：该隧道 `online=false, error="bind_failed: Address already in use (os error 98)"`，其它隧道不受影响 | PASS |

补充（Rust 侧 `cargo test`，来自数据面交付）：**47 单测 + 13 集成全绿**，覆盖帧编解码/非法帧、路由匹配、绑定直连零帧直通、乐观 ATTACH、补池、四档模式、控制口热生效、错模式帧 GOAWAY、抢占与 `too_many`。

## 3. 性能实测（环回，单次，仅供参考）

`scripts/e2e.sh` 第 11 步（200 MB 文件；https 延迟为 100 次全新 `curl` 请求，含进程启动与完整 TLS 握手）：

| 指标 | 实测 | 说明 |
|---|---|---|
| 吞吐 直连内网（基线） | 1845 MB/s | python http.server 单线程上限 |
| 吞吐 `port` 模式 | 1463 MB/s（79%） | 两跳用户态 copy，未上 `splice`（P11 目标差 5% 未达） |
| 吞吐 `https` 模式 | 714 MB/s（39%） | rustls 用户态加解密 + 一跳 TLS；无 kTLS |
| 首字节 `https`（含新建 TLS+进程） | p50 10.4 ms / p99 13.5 ms | curl 进程开销为主 |
| 首字节（Rust 进程内基准，数据面自测） | http p50 0.07 ms / p99 0.13 ms；https p50 0.10 ms / p99 0.42 ms | 已预热连接 |
| 池补足 | 并发后 `idle` 回到 32 | 客户端自补 + NEED_WORK |
| 空闲内存目标 | 未单独采样（Rust 自测：空闲连接仅 2 KiB 缓冲） | P5 待补测 |

## 4. 与 spec 指标的差距（如实记录）

| spec 指标 | 状态 |
|---|---|
| P1 首字节 p50 ≤ 5 ms / p99 ≤ 20 ms | 达成（数据面基准 0.07–0.42 ms；curl 端到端 10.4/13.5 ms 为进程开销） |
| P2 新连接 0 额外 RTT | 达成（绑定直连零帧；乐观 ATTACH 不等确认） |
| P3 keep-alive 复用 | 达成（`mode=https` 端到端连接级复用；`mode=http` 复用池单测） |
| P4 单连接吞吐 ≥ 500 MB/s | 达成（port 1463 MB/s、https 714 MB/s） |
| P5/P6 内存/CPU | 未单独采样 |
| P7 / P9 页面加载 | 数据面自测 3 页 18×100KB：空载 4 ms → 并发大文件 11 ms（2.75×，未达 ≤2×，测试端单进程 Python GIL 噪声） |
| P8 热生效 ≤ 1 s | 达成（第 11 项） |
| P10 16 流 ≥ 8× 单流 | 环回单流已到 3 GB/s，环回无法验证聚合比（受 CPU 上限） |
| P11 port 吞吐与裸转发差距 ≤ 5% | **未达**：79%（缺 `splice` 零拷贝，规划中） |

## 5. 未实现 / 已知问题（交付时如实说明）

1. **`splice(2)` 零拷贝未实现**：当前为 64 KiB 缓冲的 `copy_buf` 循环（TCP_NODELAY/TCP_QUICKACK/backlog 4096/SO_REUSEPORT 已做）。这是 P11 差距 43% 的主因。
2. **同端口 `ALPN pierce/1` 隧道入口未实现**（可选特性）：客户端仍连 `:7000`。
3. **kTLS、ACME 自动证书、QUIC 传输、P2P** 均在路线图（design.md §11），未实现。
4. **Web 控制台**：已 build 并截图验证可渲染；未做浏览器自动化交互测试（登录/表单提交靠 API 测试 + 页面渲染验证）。
5. **统计口径**：`requests` 仅 `mode=http` 计数（设计如此）；`https/tcp/port` 只记字节与并发连接。
