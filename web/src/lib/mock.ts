// dev 下 API 不可用时的本地 mock，仅用于界面预览（不参与生产构建逻辑）
import { ApiError } from './errors';
import type {
  Client,
  ClientUpdateSkipped,
  LogLine,
  Overview,
  SeriesPoint,
  Settings,
  StatsHistoryBucket,
  StatsHistoryResponse,
  Tunnel,
  TunnelInput,
  UpdateStage,
  VersionInfo,
  VersionState,
} from './types';

const rand = (min: number, max: number) => min + Math.random() * (max - min);
const hashSeed = (text: string) => {
  let h = 2166136261;
  for (let i = 0; i < text.length; i++) h = Math.imul(h ^ text.charCodeAt(i), 16777619);
  return h >>> 0;
};
const histNoise = (seed: number) => {
  const x = Math.sin(seed * 12.9898 + 78.233) * 43758.5453;
  return x - Math.floor(x);
};
const uid = (len = 8) =>
  Array.from({ length: len }, () => '0123456789abcdef'[Math.floor(Math.random() * 16)]).join('');

const now = () => Math.floor(Date.now() / 1000);

function seedSeries(): SeriesPoint[] {
  const t0 = now() - 118;
  const out: SeriesPoint[] = [];
  let rx = 420_000;
  let tx = 180_000;
  for (let i = 0; i < 60; i++) {
    rx = Math.max(20_000, rx + rand(-90_000, 110_000));
    tx = Math.max(10_000, tx + rand(-50_000, 60_000));
    out.push({ t: t0 + i * 2, rx_bps: Math.round(rx), tx_bps: Math.round(tx), reqs: Math.round(rand(4, 40)) });
  }
  return out;
}

const DEFAULT_SETTINGS: Settings = {
  tunnel_listen: ['0.0.0.0:5000'],
  public_listen: ['0.0.0.0:80', '0.0.0.0:443'],
  pool_target: 64,
  pool_max: 512,
  reuse_max: 32,
  port_range: '',
  heartbeat_sec: 15,
  update_dir: './update',
  update_base_url: '',
  update_keep_backups: 1,
};

interface MockState {
  username: string;
  settings: Settings;
  clients: Client[];
  tunnels: Tunnel[];
  series: SeriesPoint[];
  totals: { rx_bytes: number; tx_bytes: number; requests: number; errors: number };
  startedAt: number;
  active_streams: number;
  version: VersionInfo;
}

function createState(): MockState {
  const t = now();
  const clients: Client[] = [
    {
      id: 'home',
      name: 'home',
      online: true,
      deploy: 'bare',
      target: 'linux-x86_64',
      remote_addr: '203.0.113.24:51422',
      connected_at: t - 5400,
      work_conns: 4,
      idle_conns: 3,
      version: '0.1.0',
      created_at: t - 86400 * 6,
      pool_target: null,
      pool_max: null,
      direct: null,
      ready_conns: 3,
      reuse_conns: 1,
      borrow_hits: 128,
      borrow_waits: 3,
      borrow_timeouts: 0,
      wait_ms_avg: 1.6,
      wait_ms_max: 4,
    },
    {
      id: 'office-nas',
      name: 'office-nas',
      online: false,
      deploy: 'container',
      target: 'linux-aarch64',
      remote_addr: '',
      connected_at: null,
      work_conns: 0,
      idle_conns: 0,
      version: '0.1.0',
      created_at: t - 86400 * 2,
      update: {
        state: 'failed',
        target_version: 'v2.3.1',
        error: '下载更新包超时（30s），sha256 校验未通过，已保留旧版本，等待下次心跳重试',
        requested_at: t - 3600,
        updated_at: t - 3200,
      },
      pool_target: null,
      pool_max: null,
      direct: null,
      ready_conns: 0,
      reuse_conns: 0,
      borrow_hits: 0,
      borrow_waits: 0,
      borrow_timeouts: 0,
      wait_ms_avg: 0,
      wait_ms_max: 0,
    },
    {
      id: 'studio-mac',
      name: 'studio-mac',
      online: true,
      deploy: 'bare',
      target: 'linux-aarch64',
      remote_addr: '198.51.100.18:49312',
      connected_at: t - 1800,
      work_conns: 2,
      idle_conns: 2,
      version: 'v2.3.1',
      created_at: t - 86400 * 10,
      pool_target: null,
      pool_max: null,
      direct: null,
      ready_conns: 2,
      reuse_conns: 0,
      borrow_hits: 42,
      borrow_waits: 0,
      borrow_timeouts: 0,
      wait_ms_avg: 1.1,
      wait_ms_max: 3,
    },
    {
      id: 'laptop-old',
      name: 'laptop-old',
      online: true,
      deploy: 'container',
      target: 'linux-x86_64',
      remote_addr: '203.0.113.77:52011',
      connected_at: t - 900,
      work_conns: 1,
      idle_conns: 1,
      version: 'v1.5.0',
      created_at: t - 86400 * 20,
      pool_target: null,
      pool_max: null,
      direct: null,
      ready_conns: 1,
      reuse_conns: 0,
      borrow_hits: 12,
      borrow_waits: 1,
      borrow_timeouts: 0,
      wait_ms_avg: 2.4,
      wait_ms_max: 6,
    },
  ];
  const tunnels: Tunnel[] = [
    {
      id: 't-web1',
      name: 'web1',
      client_id: 'home',
      kind: 'domain',
      domains: ['app.example.com', 'www.example.com'],
      upstream: '127.0.0.1:8080',
      tls_upstream: '127.0.0.1:8443',
      created_at: t - 86400 * 6,
      updated_at: t - 3600,
      stats: { rx_bytes: 1_284_320, tx_bytes: 8_402_112, requests: 1284, errors: 3, active_streams: 2, online: true, error: '', reuse_hits: 0, reuse_misses: 0, splice_conns: 0, copy_conns: 2, busy: 3, waiters: 2, wait_ms_max: 900, wait_timeouts: 0, starve_events: 0, starved: false },
    },
    {
      id: 't-nas',
      name: 'nas',
      client_id: 'home',
      kind: 'domain',
      domains: ['nas.example.com'],
      upstream: '127.0.0.1:80',
      tls_upstream: '127.0.0.1:443',
      created_at: t - 86400 * 5,
      updated_at: t - 7200,
      stats: { rx_bytes: 88_120, tx_bytes: 402_998, requests: 210, errors: 0, active_streams: 1, online: true, error: '', reuse_hits: 0, reuse_misses: 0, splice_conns: 0, copy_conns: 1, busy: 12, waiters: 7, wait_ms_max: 12300, wait_timeouts: 2, starve_events: 3, starved: true },
    },
    {
      id: 't-api',
      name: 'api',
      client_id: 'office-nas',
      kind: 'domain',
      domains: ['api.example.com'],
      upstream: '10.0.0.12:9000',
      created_at: t - 86400,
      updated_at: t - 1800,
      stats: { rx_bytes: 0, tx_bytes: 0, requests: 0, errors: 0, active_streams: 0, online: false, error: '', reuse_hits: 199, reuse_misses: 1, splice_conns: 0, copy_conns: 0 },
    },
    {
      id: 't-nas-ssh',
      name: 'nas-ssh',
      client_id: 'home',
      kind: 'port',
      bind_port: 2222,
      bind_addr: '',
      proto: 'tcp',
      upstream: '127.0.0.1:22',
      created_at: t - 86400 * 3,
      updated_at: t - 900,
      stats: { rx_bytes: 42_880, tx_bytes: 19_204, requests: 0, errors: 0, active_streams: 1, online: true, error: '', reuse_hits: 0, reuse_misses: 0, splice_conns: 0, copy_conns: 1 },
    },
    {
      id: 't-db',
      name: 'db',
      client_id: 'home',
      kind: 'port',
      bind_port: 3306,
      bind_addr: '',
      proto: 'tcp',
      upstream: '127.0.0.1:3306',
      created_at: t - 86400,
      updated_at: t - 600,
      stats: {
        rx_bytes: 0,
        tx_bytes: 0,
        requests: 0,
        errors: 0,
        active_streams: 0,
        online: false,
        error: 'bind_failed: address in use',
        reuse_hits: 0,
        reuse_misses: 0,
        splice_conns: 0,
        copy_conns: 0,
      },
    },
  ];
  return {
    username: 'admin',
    settings: { ...DEFAULT_SETTINGS },
    clients,
    tunnels,
    series: seedSeries(),
    totals: { rx_bytes: 1_372_440, tx_bytes: 8_805_110, requests: 1284, errors: 3 },
    startedAt: t - 5400,
    active_streams: 3,
    version: {
      state: 'idle',
      stage: '',
      container: true,
      current_version: 'v1.0.0',
      latest_version: '',
      latest_client_version: '',
      last_error: '',
      last_updated_at: t - 86400 * 5,
    },
  };
}

let state: MockState = createState();
let mockPassword = 'admin123';
/** 模拟服务端重启期间 /api/version 不可达 */
let restartUntil = 0;
let updateSeq = 0;

let mockPromise: Promise<boolean> | null = null;

/**
 * 仅 dev 生效：探测 /api/health，不可用时启用 mock 预览。
 * 也可通过 localStorage.setItem('pierce.mock','1') 强制开启。
 */
export function mockEnabled(): Promise<boolean> {
  if (!import.meta.env.DEV) return Promise.resolve(false);
  if (!mockPromise) {
    mockPromise = (async () => {
      try {
        if (localStorage.getItem('pierce.mock') === '1') return true;
        const ctl = new AbortController();
        const timer = window.setTimeout(() => ctl.abort(), 1200);
        const res = await fetch('/api/health', { signal: ctl.signal });
        window.clearTimeout(timer);
        return !res.ok;
      } catch {
        return true;
      }
    })();
  }
  return mockPromise;
}

export function mockTick() {
  const last = state.series[state.series.length - 1];
  const rx = Math.max(20_000, (last?.rx_bps ?? 400_000) + rand(-90_000, 110_000));
  const tx = Math.max(10_000, (last?.tx_bps ?? 180_000) + rand(-50_000, 60_000));
  const point: SeriesPoint = { t: now(), rx_bps: Math.round(rx), tx_bps: Math.round(tx), reqs: Math.round(rand(4, 40)) };
  state.series = [...state.series.slice(-59), point];
  state.totals.rx_bytes += Math.round(rx * 2);
  state.totals.tx_bytes += Math.round(tx * 2);
  state.totals.requests += point.reqs;
  state.active_streams = Math.max(0, state.active_streams + (Math.random() < 0.35 ? 1 : Math.random() < 0.4 ? -1 : 0));

  for (const client of state.clients) {
    if (!client.online) {
      client.idle_conns = 0;
      continue;
    }
    // 连接池模式：空闲连接 = 总数 - 正在承载流的连接（近似）
    client.idle_conns = Math.max(0, client.work_conns - Math.min(state.active_streams, client.work_conns));
    client.ready_conns = client.idle_conns;
    if (Math.random() < 0.5) {
      client.borrow_hits += 1;
    } else if (Math.random() < 0.12) {
      client.borrow_waits += 1;
      client.wait_ms_max = Math.max(client.wait_ms_max, Math.round(rand(2, 9)));
    }
    if (client.borrow_waits > 0) {
      client.wait_ms_avg = Math.max(0.4, client.wait_ms_max / (client.borrow_waits + 1));
    }
    client.reuse_conns = Math.min(client.work_conns, client.reuse_conns + (Math.random() < 0.3 ? 1 : 0));
  }

  for (const tunnel of state.tunnels) {
    if (!tunnel.stats) continue;
    if (!tunnel.stats.online) {
      tunnel.stats = { ...tunnel.stats, active_streams: 0 };
      continue;
    }
    const share = rand(0.1, 0.9);
    tunnel.stats = {
      ...tunnel.stats,
      rx_bytes: tunnel.stats.rx_bytes + Math.round(rx * 2 * share),
      tx_bytes: tunnel.stats.tx_bytes + Math.round(tx * 2 * share),
      requests: tunnel.stats.requests + (tunnel.kind === 'domain' ? Math.round(point.reqs * share) : 0),
      active_streams: Math.max(0, tunnel.stats.active_streams + (Math.random() < 0.3 ? 1 : Math.random() < 0.3 ? -1 : 0)),
      reuse_hits: tunnel.stats.reuse_hits + (tunnel.kind === 'domain' ? Math.round(point.reqs * share * 0.8) : 0),
      reuse_misses: tunnel.stats.reuse_misses + (tunnel.kind === 'domain' && Math.random() < 0.2 ? 1 : 0),
      // 本机 splice 未启用，全部走用户态 copy
      splice_conns: 0,
      copy_conns: Math.max(0, tunnel.stats.active_streams),
    };
  }
}

export function mockOverview(): Overview {
  const online = state.clients.filter((c) => c.online).length;
  const last = state.series[state.series.length - 1];
  return {
    server: {
      container: true,
      uptime_sec: now() - state.startedAt,
      // 演示：443 固定模拟「端口被占用 → 绑定失败」，其余地址正常监听
      entry: [
        ...state.settings.tunnel_listen.map((addr) => ({
          addr,
          role: 'tunnel' as const,
          listening: true,
          error: '',
        })),
        ...state.settings.public_listen.map((addr) => {
          const port = addr.split(':').pop() ?? '';
          if (port === '443') {
            return { addr, role: 'public' as const, listening: false, error: 'bind_failed: address already in use' };
          }
          return { addr, role: 'public' as const, listening: true, error: '' };
        }),
      ],
      apply: {
        ok: true,
        pending: false,
        error: '',
        port_errors: { db: '端口 3306 被占用，已保留旧监听' },
        at: now(),
      },
      relay: {
        // 本机内核/环境不满足 splice，统一走用户态 copy；pipe 容量 8 KiB
        splice_enabled: false,
        splice_mode: 'force',
        pipe_capacity: 8192,
        splice_conns: 0,
        copy_conns: state.tunnels.reduce((acc, t) => acc + (t.stats?.copy_conns ?? 0), 0) + 158,
      },
      clients_online: online,
      clients_total: state.clients.length,
      tunnels_total: state.tunnels.length,
      tunnels_enabled: state.tunnels.length,
      active_streams: state.active_streams,
      rx_bps: last?.rx_bps ?? 0,
      tx_bps: last?.tx_bps ?? 0,
      rejected: 27,
    },
    totals: { ...state.totals },
    series: state.series.map((p) => ({ ...p })),
    tunnels: state.tunnels.map((t) => ({ ...t, stats: t.stats ? { ...t.stats } : undefined })),
  };
}

export function mockEvents(): Overview {
  mockTick();
  return mockOverview();
}

/** 供 SSE 的 version 事件使用（mock 下状态稳定，只在首次推送） */
export function mockVersion(): VersionInfo {
  return { ...state.version };
}

const clone = <T,>(v: T): T => JSON.parse(JSON.stringify(v)) as T;

const EMPTY_STATS = {
  rx_bytes: 0,
  tx_bytes: 0,
  requests: 0,
  errors: 0,
  active_streams: 0,
  online: false,
  error: '',
  reuse_hits: 0,
  reuse_misses: 0,
  splice_conns: 0,
  copy_conns: 0,
};

function normalizeTunnel(input: TunnelInput, selfId: string | null, prev?: Tunnel): Tunnel {
  const t = now();
  const base = {
    id: prev?.id ?? `t-${uid(6)}`,
    name: input.name.trim(),
    client_id: input.client_id,
    created_at: prev?.created_at ?? t,
    updated_at: t,
  };
  const prevStats = prev?.stats ?? EMPTY_STATS;

  if (input.kind === 'domain') {
    const domains = (input.domains ?? []).map((d) => d.trim().toLowerCase()).filter(Boolean);
    if (domains.length === 0) throw new ApiError(400, 'bad_request', '域名路由至少需要一个域名');
    const conflict = state.tunnels.find(
      (x) => x.id !== selfId && x.kind === 'domain' && x.domains.some((d) => domains.includes(d)),
    );
    if (conflict) {
      const d = domains.find((x) => conflict.kind === 'domain' && conflict.domains.includes(x));
      const device = state.clients.find((c) => c.id === conflict.client_id)?.name ?? conflict.client_id;
      throw new ApiError(409, 'conflict', `域名 ${d} 已被设备「${device}」的隧道「${conflict.name}」占用`);
    }
    const upstream = (input.upstream ?? '').trim();
    if (!upstream) throw new ApiError(400, 'bad_request', '域名路由需要明文上游');
    const tlsUpstream = (input.tls_upstream ?? '').trim();
    return {
      ...base,
      kind: 'domain',
      domains,
      upstream,
      ...(tlsUpstream ? { tls_upstream: tlsUpstream } : {}),
      stats: { ...prevStats, online: !prevStats.error, error: prevStats.error ?? '' },
    };
  }

  const bindPort = Number(input.bind_port);
  if (!Number.isInteger(bindPort) || bindPort < 1 || bindPort > 65535) {
    throw new ApiError(400, 'bad_request', 'bind_port 必须是 1–65535 的整数');
  }
  const clash = state.tunnels.some((x) => x.kind === 'port' && x.bind_port === bindPort && x.id !== selfId);
  const error = clash ? 'bind_failed: address in use' : '';
  return {
    ...base,
    kind: 'port',
    bind_port: bindPort,
    bind_addr: (input.bind_addr ?? '').trim(),
    proto: input.proto === 'udp' ? 'udp' : 'tcp',
    upstream: input.upstream.trim(),
    stats: { ...prevStats, online: !error, active_streams: error ? 0 : prevStats.active_streams, error },
  };
}

function body<T>(input: unknown): T {
  if (input == null || typeof input !== 'object') throw new ApiError(400, 'bad_request', '请求体无效');
  return input as T;
}

const CLIENT_LATEST_VERSION = 'v2.3.1';
const CLIENT_LATEST_TARGET = 'linux-x86_64';

/** 下发前校验：离线 / 容器部署 / 平台不匹配都返回明确原因 */
function clientUpdateSkip(c: Client): ClientUpdateSkipped | null {
  if (!c.online) return { id: c.id, name: c.name, reason: 'offline' };
  if (c.deploy === 'container') return { id: c.id, name: c.name, reason: 'container' };
  if (c.target && c.target !== CLIENT_LATEST_TARGET) {
    return { id: c.id, name: c.name, reason: 'target_mismatch', detail: `${c.target} vs ${CLIENT_LATEST_TARGET}` };
  }
  return null;
}

/** 演示客户端更新流转：requested → updating → updated（约 0.9s / 2.2s） */
function startMockClientUpdate(client: Client) {
  client.update = {
    state: 'requested',
    target_version: CLIENT_LATEST_VERSION,
    error: '',
    requested_at: now(),
    updated_at: 0,
  };
  const id = client.id;
  window.setTimeout(() => {
    const cur = state.clients.find((c) => c.id === id);
    if (!cur || cur.update?.state !== 'requested') return;
    cur.update = { ...cur.update, state: 'updating' };
  }, 900);
  window.setTimeout(() => {
    const cur = state.clients.find((c) => c.id === id);
    if (!cur || !cur.update || (cur.update.state !== 'requested' && cur.update.state !== 'updating')) return;
    const target = cur.update.target_version || CLIENT_LATEST_VERSION;
    cur.update = { ...cur.update, state: 'updated', target_version: target, error: '', updated_at: now() };
    cur.version = target;
  }, 2200);
}

// ---------- 日志 mock（带不同级别/来源，轮询时周期性追加新行，便于看自动滚动） ----------

let mockLogs: LogLine[] = [];
let mockLogLastAt = 0;
let mockLogSeq = 0;

const MOCK_LOG_TEMPLATES: { level: LogLine['level']; source: string; msg: string }[] = [
  { level: 'debug', source: 'pierced', msg: 'config snapshot refreshed: 2 entries, 4 clients' },
  { level: 'info', source: 'pierced', msg: 'apply ok: tunnel table updated, 2 entries listening' },
  { level: 'info', source: 'rust.stdout', msg: 'pierce-server: accept loop running on 0.0.0.0:5000' },
  { level: 'debug', source: 'rust.stdout', msg: 'pool refill: client=home idle=3 target=32' },
  { level: 'warn', source: 'pierced', msg: 'public entry 0.0.0.0:443 bind_failed: address already in use' },
  { level: 'info', source: 'rust.stdout', msg: 'client home connected from 203.0.113.24:51422' },
  { level: 'error', source: 'rust.stderr', msg: 'tunnel web1: upstream dial 127.0.0.1:8080 failed: connection refused' },
  { level: 'warn', source: 'rust.stderr', msg: 'tls handshake took 820ms, slow client?' },
  { level: 'info', source: 'pierced', msg: 'client update requested: home → v1.5.0' },
  { level: 'debug', source: 'pierced', msg: 'sse subscriber connected: /api/events' },
];

function initMockLogs() {
  const t = now();
  const seeds: { level: LogLine['level']; source: string; msg: string }[] = [
    { level: 'info', source: 'pierced', msg: 'pierced started, console listening on :8080' },
    { level: 'info', source: 'rust.stdout', msg: 'pierce-server: listening on 0.0.0.0:5000' },
    { level: 'info', source: 'rust.stdout', msg: 'pierce-server: public entries 0.0.0.0:80 ready, 0.0.0.0:443 bind_failed' },
    { level: 'warn', source: 'pierced', msg: 'public entry 0.0.0.0:443 bind_failed: address already in use' },
    { level: 'debug', source: 'pierced', msg: 'config loaded: 1 tunnel_listen, 2 public_listen entries, 4 clients' },
    { level: 'info', source: 'rust.stdout', msg: 'client home connected from 203.0.113.24:51422' },
    { level: 'info', source: 'rust.stdout', msg: 'client studio-mac connected from 198.51.100.18:49312' },
    { level: 'info', source: 'pierced', msg: 'tunnel web1 ready: https://app.example.com → 127.0.0.1:8080' },
    { level: 'warn', source: 'rust.stderr', msg: 'tunnel ssh: slow upstream handshake 1.4s' },
    { level: 'debug', source: 'rust.stdout', msg: 'http pool: api reused 12 idle connections' },
    { level: 'error', source: 'rust.stderr', msg: 'tunnel web1: upstream dial 127.0.0.1:8080 failed: connection refused' },
    { level: 'info', source: 'pierced', msg: 'version check: current v1.0.0, latest v1.1.0' },
  ];
  // 补足到 30 行，保证默认就有滚动条，便于观察自动滚动
  while (seeds.length < 30) {
    const tpl = MOCK_LOG_TEMPLATES[seeds.length % MOCK_LOG_TEMPLATES.length];
    seeds.push(tpl);
  }
  mockLogs = seeds.map((x, i) => ({ ts: t - (seeds.length - i) * 3, ...x }));
  mockLogLastAt = t;
  mockLogSeq = 0;
}

function ensureMockLogs() {
  if (mockLogs.length === 0) initMockLogs();
  // 每 2 秒追加一条，模拟实时日志流
  const t = now();
  if (t - mockLogLastAt >= 2) {
    const tpl = MOCK_LOG_TEMPLATES[mockLogSeq % MOCK_LOG_TEMPLATES.length];
    mockLogSeq += 1;
    mockLogLastAt = t;
    mockLogs = [...mockLogs.slice(-299), { ts: t, ...tpl }];
  }
}

export function mockRequest<T>(method: string, rawPath: string, input?: unknown): T {
  const path = rawPath.split('?')[0].replace(/\/+$/, '') || '/';
  const m = method.toUpperCase();
  const seg = path.split('/').filter(Boolean); // ['api', ...]

  if (m === 'POST' && path === '/api/auth/login') {
    const b = body<{ username?: string; password?: string }>(input);
    if (!b.username || !b.password) throw new ApiError(400, 'bad_request', '用户名和密码不能为空');
    return { token: `mock.${uid(24)}`, user: { username: b.username } } as T;
  }
  if (m === 'GET' && path === '/api/auth/me') return { user: { username: state.username } } as T;
  if (m === 'GET' && path === '/api/overview') return mockOverview() as T;
  if (m === 'GET' && path === '/api/health') return { ok: true } as T;
  if (m === 'GET' && path === '/api/version') {
    if (Date.now() < restartUntil) {
      throw new ApiError(0, 'network_error', 'failed to fetch');
    }
    return { version: { ...state.version } } as T;
  }

  if (m === 'GET' && path === '/api/logs') {
    ensureMockLogs();
    const qs = rawPath.includes('?') ? rawPath.slice(rawPath.indexOf('?') + 1) : '';
    const params = new URLSearchParams(qs);
    const level = params.get('level') ?? '';
    const since = Number(params.get('since') ?? '0');
    const limitRaw = Number(params.get('limit') ?? '300');
    const limit = Number.isFinite(limitRaw) && limitRaw > 0 ? limitRaw : 300;
    let lines = mockLogs.filter((l) => {
      if (level && level !== 'all' && l.level !== level) return false;
      if (Number.isFinite(since) && since > 0 && l.ts <= since) return false;
      return true;
    });
    lines = lines.slice(-limit);
    return { lines: clone(lines) } as T;
  }

  if (m === 'POST' && path === '/api/update/upload') {
    const b = body<{ kind?: string; fileName?: string; size?: number }>(input);
    const kind = b.kind === 'client' ? 'client' : 'server';
    const fileName = b.fileName ?? '';
    if ((kind === 'server' && /client/i.test(fileName)) || (kind === 'client' && /server/i.test(fileName))) {
      throw new ApiError(
        400,
        'wrong_package_kind',
        kind === 'server'
          ? 'this is a client package; a client package cannot update the server'
          : 'this is a server package; a server package cannot update a client',
      );
    }
    if ((b.size ?? 0) > 256 * 1024 * 1024 || /oversize/i.test(fileName)) {
      throw new ApiError(413, 'payload_too_large', 'update package exceeds the 256 MiB limit');
    }
    if (/old/i.test(fileName)) {
      throw new ApiError(400, 'version_not_newer', 'package version v3.4.0 is not newer than current v3.5.0');
    }
    if (/arm64|aarch64/i.test(fileName)) {
      throw new ApiError(400, 'wrong_target', 'package target linux-aarch64 does not match host linux-x86_64');
    }
    if (/broken|bad/i.test(fileName)) {
      throw new ApiError(400, 'bad_package', 'missing required file in package: pierce-client');
    }
    if (/busy/i.test(fileName)) {
      throw new ApiError(409, 'update_in_progress', 'another update or upload is already in progress');
    }
    const size = b.size && b.size > 0 ? b.size : 18_234_567;
    const version = 'v3.5.0';
    const seq = ++updateSeq;
    restartUntil = 0;
    const clientWarn = kind === 'client' && /unreachable|warn/i.test(fileName);
    const clientOffline = kind === 'client' && /offline/i.test(fileName);
    const willRollback = kind === 'server' && /rollback/i.test(fileName);
    const willFail = kind === 'server' && /crash/i.test(fileName);
    let uploadState: VersionState = 'idle';
    let uploadStage: UpdateStage = '';
    const later = (ms: number, fn: () => void) =>
      window.setTimeout(() => {
        if (seq === updateSeq) fn();
      }, ms);

    // 让 mock 的版本状态与上传结果同步，并模拟分阶段推进（校验 → 安装 → 重启/下发）
    if (kind === 'server') {
      uploadState = 'installing';
      uploadStage = 'validating';
      state.version = { ...state.version, state: 'installing', stage: 'validating', latest_version: version, last_error: '' };
      later(1200, () => {
        state.version = { ...state.version, stage: 'installing' };
      });
      later(2400, () => {
        restartUntil = Date.now() + 2400;
        state.version = { ...state.version, stage: 'restarting' };
      });
      later(4800, () => {
        restartUntil = 0;
        if (willRollback) {
          state.version = {
            ...state.version,
            state: 'rolled_back',
            stage: '',
            last_error: 'new version failed to start: health check timeout',
          };
        } else if (willFail) {
          state.version = {
            ...state.version,
            state: 'failed',
            stage: '',
            last_error: 'install failed: permission denied writing binary',
          };
        } else {
          state.version = {
            ...state.version,
            state: 'updated',
            stage: '',
            current_version: version,
            last_updated_at: now(),
            last_error: '',
          };
        }
      });
    } else if (!clientWarn) {
      uploadState = 'installing';
      uploadStage = 'validating';
      state.version = { ...state.version, state: 'installing', stage: 'validating' };
      later(800, () => {
        state.version = { ...state.version, stage: 'pushing' };
      });
      later(2400, () => {
        state.version = { ...state.version, state: 'idle', stage: '', latest_client_version: version };
      });
    }

    return {
      upload: {
        kind,
        state: uploadState,
        stage: uploadStage,
        version,
        target: 'linux-x86_64',
        sha256: 'abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789',
        size,
        filename: `pierce-${kind}-${version}-linux-x86_64.tar.gz`,
        triggered: kind === 'server' || !clientWarn,
        ...(kind === 'server'
          ? {}
          : clientWarn
            ? {
                pushed: 0,
                skipped: [{ id: 'studio-mac', name: 'studio-mac', reason: 'offline' }],
                warning: 'failed to deliver update: update_base_url is unreachable',
              }
            : clientOffline
              ? {
                  pushed: 0,
                  skipped: [
                    { id: 'office-nas', name: 'office-nas', reason: 'offline' },
                    { id: 'laptop-old', name: 'laptop-old', reason: 'offline' },
                  ],
                }
              : {
                  pushed: 1,
                  skipped: [
                    { id: 'office-nas', name: 'office-nas', reason: 'offline' },
                    { id: 'studio-mac', name: 'studio-mac', reason: 'target_mismatch', detail: 'linux-aarch64 vs linux-x86_64' },
                    { id: 'laptop-old', name: 'laptop-old', reason: 'container' },
                  ],
                }),
      },
    } as T;
  }

  if (path === '/api/settings') {
    if (m === 'GET') return { settings: clone(state.settings) } as T;
    if (m === 'PUT') {
      const b = body<Partial<Settings>>(input);
      const next: Record<string, unknown> = { ...state.settings };
      for (const key of Object.keys(state.settings) as (keyof Settings)[]) {
        const v = (b as Record<string, unknown>)[key];
        if (v === undefined) continue;
        if (key === 'tunnel_listen' || key === 'public_listen') {
          if (Array.isArray(v)) next[key] = v.map((x) => String(x).trim()).filter(Boolean);
          continue;
        }
        if (typeof state.settings[key] === 'boolean') {
          next[key] = Boolean(v);
        } else if (typeof state.settings[key] === 'number') {
          const n = Number(v);
          if (!Number.isFinite(n)) throw new ApiError(400, 'bad_request', `${key} 必须是数字`);
          next[key] = Math.round(n);
        } else {
          next[key] = String(v);
        }
      }
      state.settings = next as unknown as Settings;
      return { settings: clone(state.settings) } as T;
    }
  }

  if (m === 'POST' && path === '/api/auth/password') {
    const b = body<{ old_password?: string; new_password?: string }>(input);
    if (!b.old_password) throw new ApiError(400, 'bad_request', '旧密码不能为空');
    if (b.old_password !== mockPassword) throw new ApiError(400, 'bad_request', '旧密码不正确');
    if (!b.new_password || b.new_password.length < 6) throw new ApiError(400, 'bad_request', '新密码至少 6 位');
    mockPassword = b.new_password;
    return undefined as T;
  }

  if (path === '/api/tunnels') {
    if (m === 'GET') return { tunnels: clone(state.tunnels) } as T;
    if (m === 'POST') {
      const b = body<TunnelInput>(input);
      if (!b.name?.trim()) throw new ApiError(400, 'bad_request', '名称不能为空');
      if (state.tunnels.some((t) => t.name === b.name.trim())) throw new ApiError(409, 'conflict', '隧道名称已存在');
      const tunnel = normalizeTunnel(b, null);
      state.tunnels.push(tunnel);
      return clone(tunnel) as T;
    }
  }

  if (seg[1] === 'tunnels' && seg[2]) {
    const id = decodeURIComponent(seg[2]);
    const idx = state.tunnels.findIndex((t) => t.id === id);
    if (idx < 0) throw new ApiError(404, 'not_found', '隧道不存在');
    if (m === 'PUT') {
      const b = body<TunnelInput>(input);
      if (state.tunnels.some((t) => t.name === b.name?.trim() && t.id !== id)) {
        throw new ApiError(409, 'conflict', '隧道名称已存在');
      }
      const updated = normalizeTunnel(b, id, state.tunnels[idx]);
      state.tunnels[idx] = updated;
      return clone(updated) as T;
    }
    if (m === 'DELETE') {
      state.tunnels.splice(idx, 1);
      return undefined as T;
    }
  }

  if (m === 'POST' && path === '/api/clients/update') {
    const b = input && typeof input === 'object' ? (input as { ids?: unknown }) : {};
    const ids = Array.isArray(b.ids) ? b.ids.map((x) => String(x)) : null;
    const skipped: ClientUpdateSkipped[] = [];
    let requested = 0;
    for (const c of state.clients) {
      if (ids && !ids.includes(c.id)) continue;
      const skip = clientUpdateSkip(c);
      if (skip) {
        skipped.push(skip);
        continue;
      }
      startMockClientUpdate(c);
      requested += 1;
    }
    return { version: CLIENT_LATEST_VERSION, requested, skipped } as T;
  }

  if (path === '/api/clients') {
    if (m === 'GET') return { clients: clone(state.clients) } as T;
    if (m === 'POST') {
      const b = body<{ name?: string }>(input);
      const name = (b.name ?? '').trim();
      if (!name) throw new ApiError(400, 'bad_request', '名称不能为空');
      if (state.clients.some((c) => c.name === name)) throw new ApiError(409, 'conflict', '客户端名称已存在');
      const client: Client = {
        id: `${name}-${uid(4)}`,
        name,
        online: false,
        remote_addr: '',
        connected_at: null,
        work_conns: 0,
        idle_conns: 0,
        version: '',
        created_at: now(),
        pool_target: null,
        pool_max: null,
        direct: null,
        ready_conns: 0,
        reuse_conns: 0,
        borrow_hits: 0,
        borrow_waits: 0,
        borrow_timeouts: 0,
        wait_ms_avg: 0,
        wait_ms_max: 0,
      };
      state.clients.push(client);
      return { client: clone(client), token: uid(64) } as T;
    }
  }

  if (seg[1] === 'clients' && seg[2]) {
    const id = decodeURIComponent(seg[2]);
    const idx = state.clients.findIndex((c) => c.id === id);
    if (idx < 0) throw new ApiError(404, 'not_found', '客户端不存在');
    if (seg[3] === 'update') {
      const c = state.clients[idx];
      if (m === 'POST') {
        const skip = clientUpdateSkip(c);
        if (skip) return { version: CLIENT_LATEST_VERSION, requested: 0, skipped: [skip] } as T;
        startMockClientUpdate(c);
        return { version: CLIENT_LATEST_VERSION, requested: 1, skipped: [] } as T;
      }
      if (m === 'DELETE') {
        if (c.update?.state === 'updating') throw new ApiError(409, 'update_in_progress', '客户端已开始更换，无法取消');
        c.update = undefined;
        return undefined as T;
      }
    }
    if (m === 'PUT') {
      const b = body<{ pool_target?: number | null; pool_max?: number | null; direct?: boolean | null }>(input);
      const c = state.clients[idx];
      c.pool_target = b.pool_target ?? null;
      c.pool_max = b.pool_max ?? null;
      c.direct = b.direct ?? null;
      return { client: clone(c) } as T;
    }
    if (m === 'DELETE') {
      state.clients.splice(idx, 1);
      state.tunnels = state.tunnels.filter((t) => t.client_id !== id);
      return undefined as T;
    }
  }

  if (m === 'GET' && path === '/api/stats/history') {
    const qs = rawPath.includes('?') ? rawPath.slice(rawPath.indexOf('?') + 1) : '';
    const params = new URLSearchParams(qs);
    const rawHours = Number(params.get('hours') ?? '24');
    const hours = rawHours === 168 || rawHours === 720 ? rawHours : 24;
    const filter = (params.get('tunnel') ?? '').trim();
    const nowHour = Math.floor(Date.now() / 3600000) * 3600;
    const names = state.tunnels.map((t) => t.name);
    const hourLabel = (ts: number) => `${new Date(ts * 1000).toISOString().slice(0, 19)}Z`;
    const zeroBuckets = () =>
      Array.from({ length: hours }, (_, j): StatsHistoryBucket => {
        const ts = nowHour - (hours - 1 - j) * 3600;
        return { hour: hourLabel(ts), rx: 0, tx: 0, requests: 0, errors: 0, busy: 0 };
      });
    const makeBuckets = (name: string): StatsHistoryBucket[] => {
      const seed = hashSeed(name);
      const scale = 0.55 + 0.45 * histNoise(seed % 97);
      return Array.from({ length: hours }, (_, j): StatsHistoryBucket => {
        const ts = nowHour - (hours - 1 - j) * 3600;
        const idx = ts / 3600;
        const daily = 0.55 + 0.45 * Math.sin(((idx % 24) / 24) * Math.PI * 2 - 1.2);
        const rx = Math.round((0.25 + 0.75 * histNoise(idx * 0.37 + seed)) * daily * scale * 150 * 1024 * 1024 + 2 * 1024 * 1024);
        const tx = Math.round((0.2 + 0.8 * histNoise(idx * 0.53 + seed + 11)) * daily * scale * 70 * 1024 * 1024 + 1024 * 1024);
        const requests = Math.round(rx / (18 * 1024) + histNoise(idx + seed + 3) * 80);
        const errors = Math.round(requests * 0.002 * histNoise(idx + seed + 5));
        const busy = Math.round(requests * 0.01 * histNoise(idx + seed + 7));
        return { hour: hourLabel(ts), rx, tx, requests, errors, busy };
      });
    };
    const tunnels: Record<string, StatsHistoryBucket[]> = {};
    for (const name of names) {
      if (filter && name !== filter) continue;
      tunnels[name] = makeBuckets(name);
    }
    if (filter) {
      const buckets = tunnels[filter];
      return { buckets: buckets ?? [], tunnels } as StatsHistoryResponse as T;
    }
    const buckets = zeroBuckets();
    for (const arr of Object.values(tunnels)) {
      arr.forEach((b, i) => {
        buckets[i].rx += b.rx;
        buckets[i].tx += b.tx;
        buckets[i].requests += b.requests;
        buckets[i].errors += b.errors;
        buckets[i].busy += b.busy;
      });
    }
    return { buckets, tunnels } as StatsHistoryResponse as T;
  }

  throw new ApiError(404, 'not_found', `mock 未实现: ${m} ${path}`);
}

export function resetMock() {
  state = createState();
  mockLogs = [];
  mockLogLastAt = 0;
  mockLogSeq = 0;
}
