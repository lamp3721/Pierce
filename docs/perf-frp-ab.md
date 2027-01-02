# frp 0.73.0 vs Pierce `kind=port` 同机 A/B

> 测量日：2027-01-03。目的：在**同一台机器、同一后端、同一负载生成器**下，
> 对比 frp 官方二进制（TCP/UDP 端口映射）与 Pierce `kind=port` 的数据面开销。
> 所有数字来自本机实测；复现命令见文末（配置与命令都可重放）。

## 1. 运行环境（两侧完全相同）

| 项 | 值 |
|---|---|
| 主机 | 同一容器内回环（`127.0.0.1`，无外网 RTT） |
| CPU | AMD Ryzen 5 5600H，`nproc=12`，cgroup 无 CPU quota（测量时负载 ~0.5） |
| 内核 | `6.12.107+deb13-amd64` |
| pipe | `pipe-max-size=1048576`；Pierce `pipe_capacity=1048576` |
| Pierce splice | `mode="auto" requested=1048576 effective=1048576 enabled=true reason="ok"`（splice 路径生效） |
| 后端 | `scripts/bench/backend.go`（`/small` 1 KiB，`/big?bytes=1073741824` 1 GiB，UDP echo `34004`） |
| 压测工具 | `scripts/bench/loadgen.go`（Go stdlib，HTTP/1.1）+ 自带 UDP 脚本（见下） |
| frp | `fatedier/frp v0.73.0`（linux_amd64 官方二进制） |
| Pierce | 本仓工作树 `cargo build --release`（`pierce-server 0.1.0`，含半关闭与 UDP 二进制帧改动） |

**负载**：

- TCP 大响应：`throughput -url http://<addr>/big?bytes=1073741824 -streams 4`（4 × 1 GiB）。
- 小响应新连接：`latency -url http://<addr>/small -fresh -conc 8 -dur 5`（1 KiB）。
- UDP echo：3 s stop-and-wait（64 B）+ 3 s × 32 socket 窗口（1 KiB/包）。

**CPU/sys 口径**：`relay_cpu_s` / `relay_sys_ops` 为**两侧进程之和的增量**
（frp = `frps + frpc`；Pierce = `pierce-server + pierce-client`；不含 backend/loadgen）。
`cpu_s_per_GB` = Δ(utime+stime) / 传输 GB；`sys_ops_per_MiB` = Δ(syscr+syscw) / MiB。

## 2. 配置

### frp（TCP + UDP 端口映射；vhostHTTPPort 不用）

```toml
# frps.toml
bindAddr = "127.0.0.1"
bindPort = 32000

# frpc.toml
serverAddr = "127.0.0.1"
serverPort = 32000

[[proxies]]
name = "tcp1"
type = "tcp"
localIp = "127.0.0.1"
localPort = 34001        # backend
remotePort = 32001       # 公网入口

[[proxies]]
name = "udp1"
type = "udp"
localIp = "127.0.0.1"
localPort = 34004        # UDP echo backend
remotePort = 32002       # 公网入口
```

### Pierce（`kind=port`）

```toml
# pierced.toml（Go 控制面）
listen        = "127.0.0.1:35200"
data_dir      = "/tmp/opencode/frp-ab-pierce/data"
rust_bin      = "./pierce-server"
tunnel_listen = ["127.0.0.1:33000"]
public_listen = []
pool_target   = 64
pool_max      = 512
reuse_max     = 256

# 数据面隧道：与 frp 一一对应
# tcp1: kind=port, bind_port=33001, upstream=127.0.0.1:34001
# udp1: kind=port, bind_port=33002, upstream=127.0.0.1:34004, proto=udp
```

客户端 `client.toml`：`pool = 64`、`pool_max = 512`（其余默认）。

## 3. 对照表

| 场景 | 指标 | frp 0.73.0 | Pierce `kind=port` | Pierce/frp |
|---|---|---:|---:|---:|
| TCP 大响应（4 GiB） | 墙钟 | 4.711 s | **0.469 s** | **10.0× 快** |
|  | 吞吐 GB/s | 0.9116 | **9.157** | **10.0×** |
|  | relay CPU s/GB | 3.5018 | **0.4447** | **7.9× 省 CPU** |
|  | relay sys ops/MiB | 301.147 | **0.385** | **782× 少 syscall** |
| 小响应新连接（8 并发 5s） | p50 ms | 0.960 | **0.811** | 1.18× 快 |
|  | p99 ms | 1.749 | **1.428** | 1.22× 快 |
|  | rps | 8,057 | **9,448** | 1.17× |
| UDP echo stop-and-wait | p50 ms | 0.1246 | **0.0617** | 2.02× 快 |
|  | p99 ms | 0.1653 | **0.1085** | 1.52× 快 |
|  | pkt/s | 7,874 | **15,408** | 1.96× |
| UDP echo 32 窗口 | pkt/s | 34,853 | **54,624** | 1.57× |
|  | MB/s | 35.69 | **55.93** | 1.57× |

## 4. 结论

- **大吞吐：Pierce 明显赢**。`kind=port` 是 accept → 借就绪 work 连接 → 双向裸转发
  （本机 splice 生效），frp 每个 proxy 连接都要经 frps/frpc 的内部代理封装与用户态拷贝；
  4 GiB 场景下 Pierce 墙钟快 **10×**、CPU/GB 少 **~88%**、syscall/MiB 少 **三个数量级**。
- **新连接小响应：Pierce 略赢**（p50/p99 都低 15–20%）。两边都是新 TCP + 1 KiB 请求，
  差距主要来自 frp 的额外一层代理帧/状态机；没有数量级差异。
- **UDP：Pierce 明显赢**。Pierce 现在是 per-peer connected socket + 独立读回包 task，
  且走二进制 `UDP_DATAGRAM_BIN` 帧；frp 的 UDP proxy 每包经 frps/frpc 双端转发。
  stop-and-wait 延迟约 **2×** 更低，32 窗口吞吐 **1.57×** 更高。
- 没有平局项：在这三类负载下 Pierce 的 `kind=port` 均优于 frp 0.73.0。

## 5. 复现命令

```bash
# 1) frp 二进制（走 clash 代理）
curl -fsSL -x http://clash:7897 -o /tmp/frp.tgz \
  https://github.com/fatedier/frp/releases/download/v0.73.0/frp_0.73.0_linux_amd64.tar.gz
tar -xzf /tmp/frp.tgz -C /tmp

# 2) 后端与压测工具
cd /workspace/pierce
go build -o /tmp/ab-backend scripts/bench/backend.go
go build -o /tmp/ab-loadgen scripts/bench/loadgen.go
/tmp/ab-backend -addr 127.0.0.1:34001 &            # /small /big
python3 - <<'PY' &                                  # UDP echo backend
import socket
s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM); s.bind(("127.0.0.1",34004))
while True:
    d,a=s.recvfrom(65535); s.sendto(d,a)
PY

# 3) frp 栈（配置见上）
/tmp/frp_0.73.0_linux_amd64/frps -c /tmp/frps.toml &
/tmp/frp_0.73.0_linux_amd64/frpc -c /tmp/frpc.toml &
# Pierce 栈（配置见上；隧道经控制台 API 创建 kind=port tcp1/udp1）

# 4) 三类负载（对 frp: 32001/32002；对 Pierce: 33001/33002）
/tmp/ab-loadgen throughput -url http://127.0.0.1:32001/big?bytes=1073741824 -streams 4
/tmp/ab-loadgen latency    -url http://127.0.0.1:32001/small -fresh -conc 8 -dur 5
# UDP 脚本：对 <addr> 先 stop-and-wait 3s，再 32 socket × 3s 窗口（见正文描述）
```

- CPU/sys 增量：对每侧的 relay 进程读 `/proc/<pid>/stat` 的 `utime+stime`
  与 `/proc/<pid>/io` 的 `syscr+syscw`，负载前后各采一次求差。
- 本次测量脚本为临时脚本（起栈 + 采样 + 打 JSON），核心命令就是上面这些；
  若需要可把它固化成 `scripts/bench/frp_ab.sh`。
