import { ApiError } from './errors';
import { mockEnabled, mockEvents, mockRequest, mockVersion } from './mock';
import type {
  Client,
  ClientUpdateResult,
  LoginResponse,
  LogsResponse,
  Overview,
  Settings,
  StatsHistoryResponse,
  Tunnel,
  TunnelInput,
  UpdateUploadKind,
  UpdateUploadResponse,
  User,
  VersionInfo,
} from './types';

const TOKEN_KEY = 'pierce.token';
const USER_KEY = 'pierce.user';

export function getToken(): string | null {
  try {
    return localStorage.getItem(TOKEN_KEY);
  } catch {
    return null;
  }
}

export function setToken(token: string | null) {
  try {
    if (token) localStorage.setItem(TOKEN_KEY, token);
    else localStorage.removeItem(TOKEN_KEY);
  } catch {
    /* ignore */
  }
}

export function getStoredUser(): User | null {
  try {
    const raw = localStorage.getItem(USER_KEY);
    return raw ? (JSON.parse(raw) as User) : null;
  } catch {
    return null;
  }
}

export function setStoredUser(user: User | null) {
  try {
    if (user) localStorage.setItem(USER_KEY, JSON.stringify(user));
    else localStorage.removeItem(USER_KEY);
  } catch {
    /* ignore */
  }
}

export function clearSession() {
  setToken(null);
  setStoredUser(null);
}

let unauthorizedHandler: (() => void) | null = null;

/** 统一的 401 处理：清 token + 通知上层跳登录 */
export function setUnauthorizedHandler(fn: (() => void) | null) {
  unauthorizedHandler = fn;
}

function handleUnauthorized() {
  clearSession();
  unauthorizedHandler?.();
}

function authHeaders(): Record<string, string> {
  const token = getToken();
  return token ? { Authorization: `Bearer ${token}` } : {};
}

export async function request<T>(method: string, path: string, body?: unknown): Promise<T> {
  if (await mockEnabled()) {
    return mockRequest<T>(method, path, body);
  }

  let res: Response;
  try {
    res = await fetch(path, {
      method,
      headers: {
        Accept: 'application/json',
        ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
        ...authHeaders(),
      },
      body: body !== undefined ? JSON.stringify(body) : undefined,
    });
  } catch {
    throw new ApiError(0, 'network_error', '无法连接控制面，请检查网络或服务状态');
  }

  if (res.status === 204) return undefined as T;

  const text = await res.text();
  let data: unknown = null;
  if (text) {
    try {
      data = JSON.parse(text);
    } catch {
      data = null;
    }
  }
  const errBody = (data as { error?: { code?: string; message?: string } } | null)?.error;

  if (res.status === 401) {
    // 登录 / 改密码接口的 401 属于凭证错误，交给页面提示，不做会话失效跳转
    const credentialError =
      path === '/api/auth/login' ||
      (path === '/api/auth/password' && /密码|password/i.test(errBody?.message ?? ''));
    if (!credentialError) handleUnauthorized();
    throw new ApiError(401, errBody?.code ?? 'unauthorized', errBody?.message || '登录已失效，请重新登录');
  }

  if (!res.ok) {
    const code = errBody?.code ?? `http_${res.status}`;
    const rawMsg = errBody?.message || res.statusText || '请求失败';
    // 写接口已落库但数据面未确认生效：给出可操作的中文说明，不吞成「保存失败」
    if ((res.status === 502 || res.status === 500) && code === 'apply_failed') {
      throw new ApiError(
        res.status,
        code,
        `已保存到数据库，但数据面未确认生效：${rawMsg}，请稍后重试或查看日志页`,
      );
    }
    throw new ApiError(res.status, code, rawMsg);
  }
  return data as T;
}

export const api = {
  async login(username: string, password: string): Promise<LoginResponse> {
    const res = await request<LoginResponse>('POST', '/api/auth/login', { username, password });
    setToken(res.token);
    setStoredUser(res.user);
    return res;
  },
  me: () => request<{ user: User }>('GET', '/api/auth/me'),
  overview: () => request<Overview>('GET', '/api/overview'),

  tunnels: () => request<{ tunnels: Tunnel[] }>('GET', '/api/tunnels'),
  createTunnel: (input: TunnelInput) => request<Tunnel>('POST', '/api/tunnels', input),
  updateTunnel: (id: string, input: TunnelInput) =>
    request<Tunnel>('PUT', `/api/tunnels/${encodeURIComponent(id)}`, input),
  deleteTunnel: (id: string) => request<void>('DELETE', `/api/tunnels/${encodeURIComponent(id)}`),

  clients: () => request<{ clients: Client[] }>('GET', '/api/clients'),
  createClient: (name: string) => request<{ client: Client; token: string }>('POST', '/api/clients', { name }),
  updateClientConfig: (id: string, body: { pool_target: number | null; pool_max: number | null; direct: boolean | null }) =>
    request<{ client: Client }>('PUT', `/api/clients/${encodeURIComponent(id)}`, body),
  deleteClient: (id: string) => request<void>('DELETE', `/api/clients/${encodeURIComponent(id)}`),
  updateClient: (id: string) => request<ClientUpdateResult>('POST', `/api/clients/${encodeURIComponent(id)}/update`),
  updateAllClients: (ids?: string[]) =>
    request<ClientUpdateResult>('POST', '/api/clients/update', ids ? { ids } : undefined),
  cancelClientUpdate: (id: string) =>
    request<void>('DELETE', `/api/clients/${encodeURIComponent(id)}/update`),

  settings: () => request<{ settings: Settings }>('GET', '/api/settings'),
  updateSettings: (patch: Partial<Settings>) => request<{ settings: Settings }>('PUT', '/api/settings', patch),
  changePassword: (old_password: string, new_password: string) =>
    request<void>('POST', '/api/auth/password', { old_password, new_password }),

  version: () => request<{ version: VersionInfo }>('GET', '/api/version'),

  statsHistory: (params?: { hours?: number; tunnel?: string }) => {
    const q = new URLSearchParams();
    if (params?.hours) q.set('hours', String(params.hours));
    if (params?.tunnel) q.set('tunnel', params.tunnel);
    const qs = q.toString();
    return request<StatsHistoryResponse>('GET', `/api/stats/history${qs ? `?${qs}` : ''}`);
  },

  uploadUpdate: async (kind: UpdateUploadKind, file: File): Promise<UpdateUploadResponse> => {
    if (await mockEnabled()) {
      return mockRequest<UpdateUploadResponse>('POST', '/api/update/upload', {
        kind,
        fileName: file.name,
        size: file.size,
      });
    }
    const body = new FormData();
    body.append('kind', kind);
    body.append('file', file);
    let res: Response;
    try {
      res = await fetch('/api/update/upload', {
        method: 'POST',
        headers: { Accept: 'application/json', ...authHeaders() },
        body,
      });
    } catch {
      throw new ApiError(0, 'network_error', '无法连接控制面，请检查网络或服务状态');
    }
    const text = await res.text();
    let data: unknown = null;
    if (text) {
      try {
        data = JSON.parse(text);
      } catch {
        data = null;
      }
    }
    const errBody = (data as { error?: { code?: string; message?: string } } | null)?.error;
    if (res.status === 401) {
      handleUnauthorized();
      throw new ApiError(401, errBody?.code ?? 'unauthorized', errBody?.message || '登录已失效，请重新登录');
    }
    if (!res.ok) {
      throw new ApiError(res.status, errBody?.code ?? `http_${res.status}`, errBody?.message || res.statusText || '上传失败');
    }
    return data as UpdateUploadResponse;
  },

  logs: (params?: { limit?: number; level?: string; since?: number }) => {
    const q = new URLSearchParams();
    if (params?.limit != null) q.set('limit', String(params.limit));
    if (params?.level && params.level !== 'all') q.set('level', params.level);
    if (params?.since != null && params.since > 0) q.set('since', String(params.since));
    const qs = q.toString();
    return request<LogsResponse>('GET', `/api/logs${qs ? `?${qs}` : ''}`);
  },

};

export type SseStatus = 'connecting' | 'connected' | 'error';

/**
 * 订阅 /api/events。EventSource 无法携带 Authorization 头，因此用 fetch 流式读取 SSE，
 * 断线指数退避重连，401 交给统一处理。
 */
export function subscribeEvents(
  onStats: (o: Overview) => void,
  onStatus: (s: SseStatus) => void,
  onVersion?: (v: VersionInfo) => void,
): () => void {
  let stopped = false;
  let controller: AbortController | null = null;
  let retryTimer: number | undefined;
  let attempt = 0;
  let mockTimer: number | undefined;

  const stop = () => {
    stopped = true;
    controller?.abort();
    if (retryTimer) window.clearTimeout(retryTimer);
    if (mockTimer) window.clearInterval(mockTimer);
  };

  const parseBlock = (block: string) => {
    let event = 'message';
    const dataLines: string[] = [];
    for (const line of block.split('\n')) {
      if (!line || line.startsWith(':')) continue;
      if (line.startsWith('event:')) event = line.slice(6).trim();
      else if (line.startsWith('data:')) dataLines.push(line.slice(5).trimStart());
    }
    if (!dataLines.length) return;
    // version 事件与 stats 同一条连接推送，形状不同，分开解析。
    // 服务端（Go events.go）推的是 {"version": VersionInfo}，与 GET /api/version
    // 同形；这里必须拆掉外层 version，否则各字段都是 undefined。
    if (event === 'version') {
      try {
        const raw = JSON.parse(dataLines.join('\n')) as VersionInfo | { version?: VersionInfo };
        const payload = (raw as { version?: VersionInfo }).version ?? (raw as VersionInfo);
        if (payload && typeof payload === 'object') onVersion?.(payload);
      } catch {
        /* 忽略坏帧 */
      }
      return;
    }
    if (event !== 'stats' && event !== 'message') return;
    try {
      onStats(JSON.parse(dataLines.join('\n')) as Overview);
    } catch {
      /* 忽略坏帧 */
    }
  };

  const connect = async () => {
    if (stopped) return;
    if (await mockEnabled()) {
      onStatus('connected');
      onStats(mockEvents());
      onVersion?.(mockVersion());
      mockTimer = window.setInterval(() => {
        if (stopped) return;
        onStats(mockEvents());
        onVersion?.(mockVersion());
      }, 2000);
      return;
    }

    onStatus(attempt === 0 ? 'connecting' : 'error');
    controller = new AbortController();
    let watchdog: number | undefined;
    try {
      const res = await fetch('/api/events', {
        headers: { Accept: 'text/event-stream', ...authHeaders() },
        signal: controller.signal,
      });
      if (res.status === 401) {
        handleUnauthorized();
        return;
      }
      if (!res.ok || !res.body) throw new Error(`SSE ${res.status}`);

      attempt = 0;
      onStatus('connected');

      // 看门狗：服务端每 2s 推送一次，超过 8s 没有任何字节视为连接已死（半开连接/代理不传递关闭）
      let lastDataAt = Date.now();
      const current = controller;
      watchdog = window.setInterval(() => {
        if (Date.now() - lastDataAt > 8000) current.abort();
      }, 2000);

      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      let buffer = '';
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        lastDataAt = Date.now();
        buffer += decoder.decode(value, { stream: true }).replace(/\r\n/g, '\n');
        let idx = buffer.indexOf('\n\n');
        while (idx >= 0) {
          parseBlock(buffer.slice(0, idx));
          buffer = buffer.slice(idx + 2);
          idx = buffer.indexOf('\n\n');
        }
      }
      throw new Error('SSE 连接已关闭');
    } catch {
      if (stopped) return;
      onStatus('error');
      attempt += 1;
      const delay = Math.min(1000 * 2 ** Math.min(attempt - 1, 4), 10000);
      retryTimer = window.setTimeout(() => void connect(), delay);
    } finally {
      if (watchdog) window.clearInterval(watchdog);
    }
  };

  void connect();
  return stop;
}

/** dev 下是否启用了 mock 预览（用于界面提示） */
export function isMockActive(): Promise<boolean> {
  return mockEnabled();
}
