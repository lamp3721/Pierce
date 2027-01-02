// 与 docs/contracts.md §4 保持一致的接口类型

export interface User {
  username: string;
}

export interface LoginResponse {
  token: string;
  user: User;
}

export interface TunnelStats {
  rx_bytes: number;
  tx_bytes: number;
  requests: number;
  errors: number;
  active_streams: number;
  online: boolean;
  /** 绑定/运行错误，如 "bind_failed: address in use"（空串或缺失表示正常） */
  error?: string;
  /** 复用命中/未命中（http 复用池） */
  reuse_hits: number;
  reuse_misses: number;
  /** 零拷贝 / 用户态 copy 承载的连接数 */
  splice_conns: number;
  copy_conns: number;
  /** 因每隧道上游配额返回 503 的累计次数；旧快照可能缺失 */
  busy?: number;
  /** 连接池饥饿：当前在等连接的请求数 */
  waiters?: number;
  /** 最长等待毫秒数 */
  wait_ms_max?: number;
  /** 等待超时次数 */
  wait_timeouts?: number;
  /** 饥饿事件累计次数 */
  starve_events?: number;
  /** true = 已判饥饿（有请求等待超过 10 秒） */
  starved?: boolean;
}

/** 两个原语：域名路由 / 端口直连 */
export type TunnelKind = 'domain' | 'port';
export type TunnelProto = 'tcp' | 'udp';

interface TunnelBase {
  id: string;
  name: string;
  client_id: string;
  created_at: number;
  updated_at: number;
  stats?: TunnelStats;
}

/** 域名路由：明文按 Host、TLS 按 SNI 直通，均不解密 */
export interface DomainTunnel extends TunnelBase {
  kind: 'domain';
  domains: string[];
  /** 明文 HTTP 的去处 */
  upstream: string;
  /** TLS 直通的去处；不填 = 不支持 TLS */
  tls_upstream?: string;
  /** 每隧道 L7 上游并发配额；不填 = 使用服务端默认 64 */
  upstream_max?: number;
}

/** 端口直连：独占一个公网端口，原样搬运字节 */
export interface PortTunnel extends TunnelBase {
  kind: 'port';
  bind_port: number;
  bind_addr?: string;
  proto: TunnelProto;
  upstream: string;
}

export type Tunnel = DomainTunnel | PortTunnel;

export interface DomainTunnelInput {
  kind: 'domain';
  name: string;
  client_id: string;
  domains: string[];
  upstream: string;
  tls_upstream?: string;
  /** 每隧道 L7 上游并发配额；不填 = 使用服务端默认 64 */
  upstream_max?: number;
}

export interface PortTunnelInput {
  kind: 'port';
  name: string;
  client_id: string;
  bind_port: number;
  bind_addr?: string;
  proto: TunnelProto;
  upstream: string;
}

export type TunnelInput = DomainTunnelInput | PortTunnelInput;

/** 服务端下发的客户端更新状态（Client.update.state） */
export type ClientUpdateState = 'idle' | 'requested' | 'updating' | 'updated' | 'failed';

export interface ClientUpdate {
  state: ClientUpdateState;
  target_version: string;
  error: string;
  requested_at: number;
  updated_at: number;
}

export interface ClientUpdateSkipped {
  id: string;
  /** 客户端名（后端可能带；缺省时前端用 id） */
  name?: string;
  /** 机器可读原因：offline | container | target_mismatch */
  reason: string;
  /** 可读细节，例如平台不匹配时的 "linux-aarch64 vs linux-x86_64" */
  detail?: string;
}

/** POST /api/clients/{id}/update 与 POST /api/clients/update 的返回 */
export interface ClientUpdateResult {
  version: string;
  requested: number;
  skipped: ClientUpdateSkipped[];
}

export interface Client {
  id: string;
  name: string;
  online: boolean;
  /** 客户端部署形态：container = 容器内运行；bare = 裸机 */
  deploy?: 'container' | 'bare';
  /** 客户端所在的平台 target id，例如 linux-x86_64 */
  target?: string;
  remote_addr: string;
  connected_at: number | null;
  work_conns: number;
  /** 空闲 work 连接数（连接池模式，契约 §4 / StatsSnapshot） */
  idle_conns: number;
  version: string;
  created_at: number;
  /** 服务端下发的客户端更新状态（可选；缺省视为无更新） */
  update?: ClientUpdate;
  /** 服务端下发给客户端的覆盖值（null = 继承全局 / 自动） */
  pool_target: number | null;
  pool_max: number | null;
  direct: boolean | null;
  /** 当前可用的就绪连接数 */
  ready_conns: number;
  /** 复用连接数 */
  reuse_conns: number;
  /** 借出命中 / 等待 / 超时 */
  borrow_hits: number;
  borrow_waits: number;
  borrow_timeouts: number;
  /** 借出等待耗时（毫秒） */
  wait_ms_avg: number;
  wait_ms_max: number;
}

export interface Settings {
  /** 客户端接入地址列表：只给内网 pierce-client 连进来用 */
  tunnel_listen: string[];
  /** 公网入口地址列表：同一端口按首字节同时接 http/https */
  public_listen: string[];
  pool_target: number;
  pool_max: number;
  reuse_max: number;
  port_range: string;
  heartbeat_sec: number;
  /** 更新包保存目录（默认 ./update）；上传的包存在这里，也是客户端下载源 */
  update_dir: string;
  /** 客户端下载更新包要访问的基础 URL；留空按请求自动推导 */
  update_base_url: string;
  /** 保留上一版 .bak 的个数，0–10，默认 1 */
  update_keep_backups?: number;
}

/** 单个入口地址的监听状态（Overview.server.entry[]） */
export interface EntryStatus {
  addr: string;
  /** tunnel = 客户端接入；public = 公网入口 */
  role: 'tunnel' | 'public';
  listening: boolean;
  /** 非空表示绑定失败原因，例如 "address in use" */
  error: string;
}

/** 转发路径（数据面 C5 指标） */
export type SpliceMode = 'auto' | 'force' | 'off';

export interface RelayStats {
  /** true = splice 零拷贝；false = 用户态 copy */
  splice_enabled: boolean;
  /** 后端可选的 splice 模式：auto / force / off */
  splice_mode?: SpliceMode;
  /** 管道容量（字节） */
  pipe_capacity: number;
  /** 当前走 splice 的连接数 */
  splice_conns: number;
  /** 当前走用户态 copy 的连接数 */
  copy_conns: number;
}

/** 数据面配置生效状态（Overview.server.apply） */
export interface ServerApply {
  ok: boolean;
  pending: boolean;
  error: string;
  port_errors: Record<string, string>;
  at: number;
}

export interface OverviewServer {
  uptime_sec: number;
  /** Server 端是否运行在容器里（后端可选字段） */
  container?: boolean;
  entry: EntryStatus[];
  apply?: ServerApply;
  relay: RelayStats;
  clients_online: number;
  clients_total: number;
  tunnels_total: number;
  tunnels_enabled: number;
  active_streams: number;
  rx_bps: number;
  tx_bps: number;
  /** 下游连接因超出上限被拒的累计数；旧快照可能缺失 */
  rejected?: number;
}

export interface OverviewTotals {
  rx_bytes: number;
  tx_bytes: number;
  requests: number;
  errors: number;
}

export interface SeriesPoint {
  t: number;
  rx_bps: number;
  tx_bps: number;
  reqs: number;
}

export interface Overview {
  server: OverviewServer;
  totals: OverviewTotals;
  series: SeriesPoint[];
  tunnels: Tunnel[];
}

/** 每小时历史统计桶（GET /api/stats/history） */
export interface StatsHistoryBucket {
  /** ISO UTC 小时，例如 2027-01-03T00:00:00Z */
  hour: string;
  /** 该小时增量字节 */
  rx: number;
  tx: number;
  requests: number;
  errors: number;
  busy: number;
}

export interface StatsHistoryResponse {
  buckets: StatsHistoryBucket[];
  tunnels: Record<string, StatsHistoryBucket[]>;
}

/** 版本 / 更新状态（GET /api/version 与 SSE version 事件同形状）；更新只来自控制台上传 */
export type VersionState = 'idle' | 'installing' | 'updated' | 'failed' | 'rolled_back';
/** 更新进行中的阶段；终态时为空串 */
export type UpdateStage = '' | 'validating' | 'installing' | 'restarting' | 'pushing';

export interface VersionInfo {
  state: VersionState;
  stage: UpdateStage;
  /** Server 端是否运行在容器里（后端可选字段） */
  container?: boolean;
  current_version: string;
  /** 本地可用的更新包版本（上传后写入）；空串表示暂无 */
  latest_version: string;
  /** 当前可下发的最新客户端版本；空串表示暂无 */
  latest_client_version: string;
  /** 非空表示最近一次失败 / 回滚的原因 */
  last_error: string;
  last_updated_at: number;
}

export interface ApiErrorBody {
  error: {
    code: string;
    message: string;
  };
}

/** 日志级别与来源（GET /api/logs） */
export type LogLevel = 'debug' | 'info' | 'warn' | 'error';
export type LogSource = 'pierced' | 'rust.stdout' | 'rust.stderr';

export interface LogLine {
  ts: number;
  level: LogLevel;
  source: LogSource | string;
  msg: string;
}

export interface LogsResponse {
  lines: LogLine[];
}

/** POST /api/update/upload 的返回 */
export type UpdateUploadKind = 'server' | 'client';

export interface UpdateUpload {
  kind: UpdateUploadKind;
  /** 202 返回时刻的版本状态与阶段 */
  state: VersionState;
  stage: UpdateStage;
  version: string;
  target: string;
  sha256: string;
  size: number;
  filename: string;
  triggered: boolean;
  note?: string;
  /** 客户端下发：已推给的在线客户端数量 */
  pushed?: number;
  /** 客户端下发：按客户端列出的跳过原因（离线 / 容器 / 平台不匹配） */
  skipped?: ClientUpdateSkipped[];
  /** 未触发或非致命问题时的原样告警 */
  warning?: string;
}

export interface UpdateUploadResponse {
  upload: UpdateUpload;
}
