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
}

export type TunnelMode = 'http' | 'https' | 'tcp' | 'port';

export interface Tunnel {
  id: string;
  name: string;
  client_id: string;
  mode: TunnelMode;
  /** mode=port 时独占绑定的公开端口，其它模式为 null */
  bind_port: number | null;
  /** mode=port 时可选绑定地址，缺省监听 0.0.0.0 */
  bind_addr?: string;
  domains: string[];
  path_prefix: string;
  local: string;
  enabled: boolean;
  created_at: number;
  updated_at: number;
  stats?: TunnelStats;
}

export interface TunnelInput {
  name: string;
  client_id: string;
  mode: TunnelMode;
  bind_port?: number | null;
  bind_addr?: string;
  domains: string[];
  path_prefix: string;
  local: string;
  enabled: boolean;
}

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
  reason: string;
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

export interface Cert {
  id: string;
  domain: string;
  not_after: number | null;
  created_at: number;
}

export interface Settings {
  gateway_listen: string;
  tunnel_listen: string;
  /** 是否打开 80/443 域名分流入口（打开即独占这两个端口，关闭完全不占用） */
  ingress_enabled: boolean;
  /** 明文 HTTP 入口（按 Host 路由），默认 0.0.0.0:80，空串 = 不启用 */
  ingress_http_listen: string;
  /** HTTPS 入口（按 SNI 路由），默认 0.0.0.0:443，空串 = 不启用 */
  ingress_https_listen: string;
  pool_target: number;
  pool_low: number;
  pool_max: number;
  http_idle_per_tunnel: number;
  port_range: string;
  heartbeat_sec: number;
}

/** 单个分流入口的监听状态 */
export interface IngressEntry {
  addr: string;
  listening: boolean;
  /** 非空表示绑定失败原因，例如 "address in use" */
  error: string;
}

/** 80/443 域名分流入口的整体状态（Overview.server.ingress） */
export interface IngressStatus {
  enabled: boolean;
  http: IngressEntry;
  https: IngressEntry;
}

/** 转发路径（数据面 C5 指标） */
export interface RelayStats {
  /** true = splice 零拷贝；false = 用户态 copy */
  splice_enabled: boolean;
  /** 管道容量（字节） */
  pipe_capacity: number;
  /** 当前走 splice 的连接数 */
  splice_conns: number;
  /** 当前走用户态 copy 的连接数 */
  copy_conns: number;
}

export interface OverviewServer {
  uptime_sec: number;
  gateway_listen: string;
  tunnel_listen: string;
  ingress: IngressStatus;
  relay: RelayStats;
  clients_online: number;
  clients_total: number;
  tunnels_total: number;
  tunnels_enabled: number;
  active_streams: number;
  rx_bps: number;
  tx_bps: number;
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

/** 版本 / 自动更新状态（GET /api/version 与 SSE version 事件同形状） */
export type VersionState = 'idle' | 'checking' | 'updating' | 'updated' | 'failed' | 'rolled_back';

export interface VersionInfo {
  state: VersionState;
  current_version: string;
  latest_version: string;
  /** 非空表示最近一次失败 / 回滚的原因 */
  last_error: string;
  /** 版本清单地址 */
  check_url: string;
  last_checked_at: number;
  last_updated_at: number;
}

/** POST /api/version/check 的返回：accepted=false 表示已有检查/更新在进行 */
export interface CheckVersionResult {
  version: VersionInfo;
  accepted: boolean;
}

export interface ApiErrorBody {
  error: {
    code: string;
    message: string;
  };
}
