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
  /** 服务端下发给客户端的覆盖值（null = 继承全局 / 自动） */
  pool_target: number | null;
  pool_max: number | null;
  direct: boolean | null;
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
  vhost_http_listen: string;
  vhost_https_listen: string;
  pool_target: number;
  pool_low: number;
  pool_max: number;
  http_idle_per_tunnel: number;
  port_range: string;
  heartbeat_sec: number;
}

export interface OverviewServer {
  uptime_sec: number;
  gateway_listen: string;
  tunnel_listen: string;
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

export interface ApiErrorBody {
  error: {
    code: string;
    message: string;
  };
}
