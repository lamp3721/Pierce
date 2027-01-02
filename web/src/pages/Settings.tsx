import { useEffect, useMemo, useState } from 'react';
import type { ReactNode } from 'react';
import { Download, HeartPulse, KeyRound, Layers, Network, Plus, RotateCcw, Save, Server, ShieldAlert, Trash2 } from 'lucide-react';
import { Card } from '../components/Card';
import { PageHeader } from '../components/PageHeader';
import { ErrorBanner, LoadingState } from '../components/State';
import { StatusDot } from '../components/StatusDot';
import { Switch } from '../components/Switch';
import { useToast } from '../components/Toast';
import { api } from '../lib/api';
import { ApiError } from '../lib/errors';
import { useEvents } from '../lib/events';
import type { EntryStatus, Settings } from '../lib/types';
import { useLoader } from '../lib/useLoader';

/** 走底部保存条的普通字段（两个地址列表单独存放在 draft 中） */
type FieldKey = Exclude<keyof Settings, 'tunnel_listen' | 'public_http_listen' | 'public_https_listen'>;

interface Draft {
  fields: Record<FieldKey, string>;
  tunnels: string[];
  publicHttp: string[];
  publicHttps: string[];
}

/** 控制台自身监听端口（不在地址列表里）；本页直接由它访问时才能拿到 */
const CONSOLE_PORT = (() => {
  try {
    return window.location.port || '';
  } catch {
    return '';
  }
})();

const ADDR_RE = /^([^\s:]+):(\d{1,5})$/;

/** 校验单个地址；peers 是其它列表，用于跨列表重复（地址与端口）检查 */
interface PeerList {
  list: string[];
  label: string;
  byPort?: boolean;
}

function addrPort(v: string): string {
  const m = /^(\S+):(\d{1,5})$/.exec(v.trim());
  return m ? m[2] : '';
}

function addrErr(raw: string, index: number, list: string[], peers: PeerList[]): string {
  const v = raw.trim();
  if (!v) return '地址不能为空';
  const m = ADDR_RE.exec(v);
  if (!m) return '格式应为 host:port，例如 0.0.0.0:5000';
  const port = Number(m[2]);
  if (!Number.isInteger(port) || port < 1 || port > 65535) return '端口必须在 1–65535';
  if (CONSOLE_PORT && m[2] === CONSOLE_PORT) return `端口 ${m[2]} 是控制台自己在用，不能写进列表`;
  const key = v.toLowerCase();
  const first = list.findIndex((x) => x.trim().toLowerCase() === key);
  if (first !== -1 && first !== index) return `与第 ${first + 1} 行重复`;
  for (const peer of peers) {
    if (peer.list.some((x) => x.trim().toLowerCase() === key)) return `该地址已在${peer.label}里`;
  }
  const p = addrPort(v);
  for (const peer of peers) {
    if (!peer.byPort || !p) continue;
    if (peer.list.some((x) => addrPort(x) === p)) return `端口 ${p} 已在${peer.label}里使用`;
  }
  return '';
}

interface FieldDef {
  key: FieldKey;
  hint: string;
  example: string;
  kind: 'text' | 'number' | 'switch';
  unit?: string;
  /** 旧后端缺字段时用于展示与比较的默认值 */
  fallback?: string;
  validate?: (v: string) => string;
}

const intRange = (min: number, max: number) => (v: string) => {
  if (!v) return '不能为空';
  if (!/^\d+$/.test(v)) return '必须是整数';
  const n = Number(v);
  if (n < min || n > max) return `取值范围 ${min}–${max}`;
  return '';
};

const portRangeErr = (v: string) => {
  if (!v) return '';
  const m = /^(\d{1,5})-(\d{1,5})$/.exec(v);
  if (!m) return '格式应为 起始-结束，例如 10000-20000';
  const a = Number(m[1]);
  const b = Number(m[2]);
  if (a < 1 || b > 65535) return '端口必须在 1–65535';
  if (a > b) return '起始端口不能大于结束端口';
  return '';
};

const POOL_FIELDS: FieldDef[] = [
  {
    key: 'pool_target',
    kind: 'number',
    example: '32',
    hint: '预建的空闲连接数，一个网页约 6 条连接',
    validate: intRange(1, 512),
  },
  {
    key: 'pool_low',
    kind: 'number',
    example: '8',
    hint: '空闲池低于此值就通知客户端补池，需 ≤ pool_target',
    validate: intRange(1, 512),
  },
  {
    key: 'pool_max',
    kind: 'number',
    example: '128',
    hint: '单客户端 work 连接上限，超过回 HELLO_ERR too_many，需 ≥ pool_target',
    validate: intRange(1, 2048),
  },
  {
    key: 'http_idle_per_tunnel',
    kind: 'number',
    example: '32',
    hint: '每条 http 隧道复用的内网连接上限，空闲 60 秒回收',
    validate: intRange(0, 1024),
  },
];

const LIMIT_FIELDS: FieldDef[] = [
  {
    key: 'port_range',
    kind: 'text',
    example: '10000-20000（留空 = 不限制）',
    hint: 'port 模式的 bind_port 必须落在该范围；80/443 与各入口端口永远保留，port 模式不能占用',
    validate: portRangeErr,
  },
];

const HEARTBEAT_FIELDS: FieldDef[] = [
  {
    key: 'heartbeat_sec',
    kind: 'number',
    example: '15',
    hint: 'control 连接心跳间隔（秒），45 秒无 PONG 判死重连',
    validate: intRange(5, 300),
  },
];

const optionalUrlErr = (v: string) => {
  if (!v) return '';
  if (!/^https?:\/\/[^\s]+$/i.test(v)) return '格式应为 http(s)://… 的地址，留空表示不使用';
  return '';
};

const UPDATE_SOURCE_FIELDS: FieldDef[] = [
  {
    key: 'update_dir',
    kind: 'text',
    fallback: './update',
    example: './update（留空 = 关闭本机更新包）',
    hint: '放更新包的本地目录：把发布包 tar.gz 放进去，客户端就从本机拉，不用走 GitHub；留空 = 关闭本机更新包',
  },
  {
    key: 'update_base_url',
    kind: 'text',
    fallback: '',
    example: 'https://pierce.example.com/update（留空 = 按请求自动推导）',
    hint: '更新资源对外基础 URL；留空则按当前访问地址自动推导',
    validate: optionalUrlErr,
  },
  {
    key: 'update_url',
    kind: 'text',
    fallback: '',
    example: 'https://…/manifest.json（留空 = 只用本机更新包）',
    hint: '版本清单地址；留空 = 只用本机更新包，不走 GitHub',
    validate: optionalUrlErr,
  },
];

const UPDATE_CHECK_FIELDS: FieldDef[] = [
  {
    key: 'update_interval_sec',
    kind: 'number',
    unit: '秒',
    fallback: '3600',
    example: '3600（默认 1 小时）',
    hint: '检查周期：多久查一次版本清单；默认 3600 秒（1 小时），范围 60–86400 秒',
    validate: intRange(60, 86400),
  },
  {
    key: 'update_timeout_sec',
    kind: 'number',
    unit: '秒',
    fallback: '300',
    example: '300（默认 5 分钟）',
    hint: '清单拉取与健康检查的总超时；默认 300 秒，范围 1–3600 秒',
    validate: intRange(1, 3600),
  },
  {
    key: 'update_stall_timeout_sec',
    kind: 'number',
    unit: '秒',
    fallback: '60',
    example: '60（默认 1 分钟）',
    hint: '下载静默超时：连续这么久没有新字节才放弃（有进展会重置）；默认 60 秒，范围 1–600 秒',
    validate: intRange(1, 600),
  },
];

const UPDATE_SAFETY_FIELDS: FieldDef[] = [
  {
    key: 'update_keep_backups',
    kind: 'number',
    unit: '个',
    fallback: '1',
    example: '1（默认保留 1 个）',
    hint: '保留上一版 .bak 的个数；默认 1 个，范围 0–10 个（0 = 不保留）',
    validate: intRange(0, 10),
  },
  {
    key: 'update_check_insecure',
    kind: 'switch',
    fallback: 'false',
    example: '关闭（默认）',
    hint: '跳过 TLS 校验：开启后可能装到伪造包，只在自签证书的内网使用',
  },
];

const UPDATE_GROUPS: { title: string; fields: FieldDef[] }[] = [
  { title: '包来源', fields: UPDATE_SOURCE_FIELDS },
  { title: '检查与下载', fields: UPDATE_CHECK_FIELDS },
  { title: '留档与安全', fields: UPDATE_SAFETY_FIELDS },
];

const UPDATE_FIELDS: FieldDef[] = [...UPDATE_SOURCE_FIELDS, ...UPDATE_CHECK_FIELDS, ...UPDATE_SAFETY_FIELDS];
const UPDATE_FIELD_KEYS = UPDATE_FIELDS.map((f) => f.key as string);

const ALL_FIELDS: FieldDef[] = [...POOL_FIELDS, ...LIMIT_FIELDS, ...HEARTBEAT_FIELDS, ...UPDATE_FIELDS];

const TUNNEL_QUICK = ['5000'];
const PUBLIC_HTTP_QUICK = ['80'];
const PUBLIC_HTTPS_QUICK = ['443'];

const toDraft = (s: Settings): Draft => ({
  fields: {
    pool_target: String(s.pool_target),
    pool_low: String(s.pool_low),
    pool_max: String(s.pool_max),
    http_idle_per_tunnel: String(s.http_idle_per_tunnel),
    port_range: s.port_range,
    heartbeat_sec: String(s.heartbeat_sec),
    update_dir: s.update_dir ?? './update',
    update_base_url: s.update_base_url ?? '',
    update_url: s.update_url ?? '',
    update_interval_sec: String(s.update_interval_sec ?? 3600),
    update_timeout_sec: String(s.update_timeout_sec ?? 300),
    update_stall_timeout_sec: String(s.update_stall_timeout_sec ?? 60),
    update_keep_backups: String(s.update_keep_backups ?? 1),
    update_check_insecure: s.update_check_insecure ? '1' : '0',
  },
  tunnels: [...(s.tunnel_listen ?? [])],
  publicHttp: Array.isArray(s.public_http_listen) ? [...s.public_http_listen] : ['0.0.0.0:80'],
  publicHttps: Array.isArray(s.public_https_listen) ? [...s.public_https_listen] : ['0.0.0.0:443'],
});

function SettingRow({
  field,
  value,
  error,
  disabled,
  onChange,
}: {
  field: FieldDef;
  value: string;
  error?: string;
  disabled?: boolean;
  onChange: (v: string) => void;
}) {
  return (
    <div className={`setting-row${disabled ? ' is-disabled' : ''}`}>
      <div className="setting-meta">
        {field.kind === 'switch' ? (
          <span className="setting-label">{field.key}</span>
        ) : (
          <label className="setting-label" htmlFor={`set-${field.key}`}>
            {field.key}
          </label>
        )}
        <div className="setting-hint">{field.hint}</div>
        <div className="setting-default">
          默认/示例 <code>{field.example}</code>
        </div>
      </div>
      <div className="setting-control">
        {field.kind === 'switch' ? (
          <div className="switch-field">
            <Switch checked={value === '1'} label={field.key} disabled={disabled} onChange={(next) => onChange(next ? '1' : '0')} />
            <span className="hint">{value === '1' ? '已开启：跳过 TLS 校验，可能装到伪造包' : '未开启：正常校验 TLS 证书'}</span>
          </div>
        ) : (
          <div className={`input-unit-wrap${field.unit ? ' has-unit' : ''}`}>
            <input
              id={`set-${field.key}`}
              className={`input mono${error ? ' invalid' : ''}`}
              inputMode={field.kind === 'number' ? 'numeric' : undefined}
              value={value}
              disabled={disabled}
              onChange={(e) => onChange(field.kind === 'number' ? e.target.value.replace(/[^\d]/g, '').slice(0, 6) : e.target.value)}
            />
            {field.unit && <span className="input-unit">{field.unit}</span>}
          </div>
        )}
        {error && <div className="field-error">{error}</div>}
      </div>
    </div>
  );
}

/** 单个地址的监听状态：监听中 / 未监听 / 绑定失败（悬停看原因） */
function entryState(addr: string, live: EntryStatus[] | undefined): { state: 'on' | 'off' | 'warn' | 'err'; text: string; title: string } {
  const hit = live?.find((e) => e.addr === addr.trim());
  if (!hit) return { state: 'warn', text: '未监听', title: '服务端还没报告这个地址的监听状态' };
  if (hit.error) return { state: 'err', text: '绑定失败', title: hit.error };
  if (hit.listening) return { state: 'on', text: '监听中', title: `${hit.addr} 正在监听` };
  return { state: 'warn', text: '未监听', title: `${hit.addr} 没有监听成功` };
}

/** 一张地址列表卡：客户端接入 / 公网访问共用的编辑器 */
function EntryListCard({
  title,
  subtitle,
  icon,
  list,
  dirty,
  errors,
  live,
  quickPorts,
  placeholder,
  emptyError,
  onChange,
  onRemove,
  onAdd,
  onQuick,
}: {
  title: ReactNode;
  subtitle: string;
  icon: ReactNode;
  list: string[];
  dirty?: boolean;
  errors: string[];
  live: EntryStatus[];
  quickPorts: string[];
  placeholder: string;
  emptyError?: string;
  onChange: (index: number, v: string) => void;
  onRemove: (index: number) => void;
  onAdd: () => void;
  onQuick: (port: string) => void;
}) {
  return (
    <Card
      title={
        <>
          {title}
          {dirty && <span className="dirty-mark"> · 未保存</span>}
        </>
      }
      subtitle={subtitle}
      actions={
        <span className="stat-icon" style={{ width: 30, height: 30 }}>
          {icon}
        </span>
      }
    >
      <div className="entry-list">
        {list.map((addr, i) => {
          const st = entryState(addr, live);
          const err = errors[i] ?? '';
          return (
            <div className="entry-row" key={i}>
              <StatusDot state={st.state} title={st.title} />
              <div className="entry-input">
                <input
                  className={`input mono${err ? ' invalid' : ''}`}
                  value={addr}
                  placeholder={placeholder}
                  aria-label={`${title} ${i + 1}`}
                  onChange={(e) => onChange(i, e.target.value)}
                />
                {err && <div className="field-error">{err}</div>}
              </div>
              <span className={`entry-state${st.state === 'err' ? ' is-err' : ''}`}>{st.text}</span>
              <button
                type="button"
                className="btn btn-icon danger"
                title="移除这个地址"
                aria-label={`移除地址 ${addr || i + 1}`}
                onClick={() => onRemove(i)}
              >
                <Trash2 size={15} />
              </button>
            </div>
          );
        })}

        {list.length === 0 &&
          (emptyError ? (
            <div className="field-error entry-empty">{emptyError}</div>
          ) : (
            <div className="hint">还没有地址；点下面的「添加地址」或快捷端口加一个，保存后生效。</div>
          ))}
      </div>

      <div className="entry-tools">
        <button type="button" className="btn btn-ghost btn-sm" onClick={onAdd}>
          <Plus size={14} />
          添加地址
        </button>
        <span className="entry-quick-label">快捷端口</span>
        {quickPorts.map((port) => (
          <button key={port} type="button" className="chip entry-chip" onClick={() => onQuick(port)} title={`添加 0.0.0.0:${port}`}>
            :{port}
          </button>
        ))}
      </div>
    </Card>
  );
}

const SETTING_GROUPS = [
  { id: 'entries', label: '入口' },
  { id: 'update', label: '更新' },
  { id: 'pool', label: '连接池' },
  { id: 'limit', label: '访问限制' },
  { id: 'heartbeat', label: '心跳' },
  { id: 'password', label: '密码' },
] as const;
type GroupId = (typeof SETTING_GROUPS)[number]['id'];

export function SettingsPage() {
  const toast = useToast();
  const [mobileGroup, setMobileGroup] = useState<GroupId>('entries');
  const { overview } = useEvents();
  const { data, loading, error, reload, setData } = useLoader(api.settings, '加载设置失败');
  const saved = data?.settings ?? null;

  const [draft, setDraft] = useState<Draft | null>(null);
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState('');
  const [serverFieldError, setServerFieldError] = useState<{ key: string; message: string } | null>(null);

  // 只在首次拿到设置时填充草稿；之后保存成功再同步
  useEffect(() => {
    if (saved && !draft) setDraft(toDraft(saved));
  }, [saved, draft]);

  const liveEntries = overview?.server.entry ?? [];
  const liveTunnels = liveEntries.filter((e) => e.role === 'tunnel');
  const livePublicHttp = liveEntries.filter((e) => e.role === 'public_http');
  const livePublicHttps = liveEntries.filter((e) => e.role === 'public_https');

  const errors = useMemo(() => {
    const out: Record<string, string> = {};
    if (!draft) return out;
    for (const f of ALL_FIELDS) {
      const e = f.validate?.(draft.fields[f.key].trim()) ?? '';
      if (e) out[f.key] = e;
    }
    if (!out.pool_low && Number(draft.fields.pool_low) > Number(draft.fields.pool_target)) out.pool_low = 'pool_low 不能大于 pool_target';
    if (!out.pool_max && Number(draft.fields.pool_max) < Number(draft.fields.pool_target)) out.pool_max = 'pool_max 不能小于 pool_target';
    return out;
  }, [draft]);

  const entryErrors = useMemo(() => {
    if (!draft) return { tunnels: [], publicHttp: [], publicHttps: [] };
    return {
      tunnels: draft.tunnels.map((v, i) =>
        addrErr(v, i, draft.tunnels, [
          { list: draft.publicHttp, label: '明文入口列表', byPort: true },
          { list: draft.publicHttps, label: 'TLS 入口列表', byPort: true },
        ]),
      ),
      publicHttp: draft.publicHttp.map((v, i) =>
        addrErr(v, i, draft.publicHttp, [
          { list: draft.tunnels, label: '客户端接入列表', byPort: true },
          { list: draft.publicHttps, label: 'TLS 入口列表', byPort: true },
        ]),
      ),
      publicHttps: draft.publicHttps.map((v, i) =>
        addrErr(v, i, draft.publicHttps, [
          { list: draft.tunnels, label: '客户端接入列表', byPort: true },
          { list: draft.publicHttp, label: '明文入口列表', byPort: true },
        ]),
      ),
    };
  }, [draft]);
  const entriesInvalid =
    entryErrors.tunnels.some(Boolean) ||
    entryErrors.publicHttp.some(Boolean) ||
    entryErrors.publicHttps.some(Boolean) ||
    draft?.tunnels.length === 0;

  const patchRaw = useMemo(() => {
    const out: Partial<Settings> = {};
    if (!saved || !draft) return out;
    for (const f of ALL_FIELDS) {
      const raw = draft.fields[f.key].trim();
      if (f.kind === 'switch') {
        const savedBool = saved[f.key] === true;
        const rawBool = raw === '1';
        if (rawBool === savedBool) continue;
        (out as Record<string, unknown>)[f.key] = rawBool;
        continue;
      }
      const savedRaw = (saved as unknown as Record<string, unknown>)[f.key];
      const savedStr = savedRaw === undefined || savedRaw === null ? (f.fallback ?? '') : String(savedRaw);
      if (raw === savedStr) continue;
      (out as Record<string, unknown>)[f.key] = f.kind === 'number' ? Number(raw) : raw;
    }
    const prevTunnels = saved.tunnel_listen ?? [];
    const nextTunnels = draft.tunnels.map((v) => v.trim());
    if (nextTunnels.length !== prevTunnels.length || nextTunnels.some((v, i) => v !== prevTunnels[i])) out.tunnel_listen = nextTunnels;
    const prevHttp = Array.isArray(saved.public_http_listen) ? saved.public_http_listen : ['0.0.0.0:80'];
    const nextHttp = draft.publicHttp.map((v) => v.trim());
    if (nextHttp.length !== prevHttp.length || nextHttp.some((v, i) => v !== prevHttp[i])) out.public_http_listen = nextHttp;
    const prevHttps = Array.isArray(saved.public_https_listen) ? saved.public_https_listen : ['0.0.0.0:443'];
    const nextHttps = draft.publicHttps.map((v) => v.trim());
    if (nextHttps.length !== prevHttps.length || nextHttps.some((v, i) => v !== prevHttps[i])) out.public_https_listen = nextHttps;
    return out;
  }, [draft, saved]);

  const dirtyKeys = Object.keys(patchRaw);

  // 保存更新配置时，把整组更新字段都带上（避免旧后端缺字段被默认值覆盖）
  const patch = useMemo(() => {
    const out: Partial<Settings> = { ...patchRaw };
    if (!draft || !UPDATE_FIELD_KEYS.some((k) => dirtyKeys.includes(k))) return out;
    for (const f of UPDATE_FIELDS) {
      if (f.kind === 'switch') (out as Record<string, unknown>)[f.key] = draft.fields[f.key] === '1';
      else if (f.kind === 'number') (out as Record<string, unknown>)[f.key] = Number(draft.fields[f.key].trim());
      else (out as Record<string, unknown>)[f.key] = draft.fields[f.key].trim();
    }
    return out;
  }, [patchRaw, draft, dirtyKeys]);
  const hasErrors = Object.keys(errors).length > 0 || entriesInvalid;
  const canSave = dirtyKeys.length > 0 && !hasErrors && !saving;

  const reset = () => {
    if (saved) setDraft(toDraft(saved));
    setSaveError('');
    setServerFieldError(null);
  };

  const save = async () => {
    if (!canSave) return;
    setSaving(true);
    setSaveError('');
    setServerFieldError(null);
    try {
      const res = await api.updateSettings(patch);
      setData({ settings: res.settings });
      setDraft(toDraft(res.settings));
      toast.success('已热生效');
    } catch (e) {
      const message = e instanceof ApiError ? e.message : '保存失败';
      const hit = ALL_FIELDS.find((f) => message.includes(f.key));
      if (hit) setServerFieldError({ key: hit.key, message });
      else setSaveError(message);
    } finally {
      setSaving(false);
    }
  };

  const fieldError = (key: FieldKey) => errors[key] ?? (serverFieldError?.key === key ? serverFieldError.message : undefined);

  const onChange = (key: FieldKey, v: string) => {
    setDraft((prev) => (prev ? { ...prev, fields: { ...prev.fields, [key]: v } } : prev));
    setSaveError('');
    if (serverFieldError?.key === key) setServerFieldError(null);
  };

  type EntryListKey = 'tunnels' | 'publicHttp' | 'publicHttps';
  const patchList = (which: EntryListKey, fn: (list: string[]) => string[]) => {
    setDraft((prev) => (prev ? { ...prev, [which]: fn(prev[which]) } : prev));
    setSaveError('');
  };

  const addEntry = (which: EntryListKey) => {
    patchList(which, (list) => [...list, '']);
  };

  const addQuickEntry = (which: EntryListKey, port: string) => {
    const addr = `0.0.0.0:${port}`;
    patchList(which, (list) => (list.some((v) => v.trim().toLowerCase() === addr) ? list : [...list, addr]));
  };

  const changeEntry = (which: EntryListKey, index: number, v: string) => {
    patchList(which, (list) => list.map((x, i) => (i === index ? v : x)));
  };

  const removeEntry = (which: EntryListKey, index: number) => {
    patchList(which, (list) => list.filter((_, i) => i !== index));
  };

  const dirty = (keys: string[]) => keys.some((k) => dirtyKeys.includes(k));
  const cellClass = (g: GroupId) => `settings-cell${mobileGroup === g ? ' is-active' : ''}`;

  return (
    <>
      <PageHeader title="设置" desc="所有修改保存后立即热生效；未保存的分组会标注「未保存」" />

      <div className="settings-tabs" role="tablist" aria-label="设置分组">
        {SETTING_GROUPS.map((g) => (
          <button
            key={g.id}
            type="button"
            role="tab"
            aria-selected={mobileGroup === g.id}
            className={`settings-tab${mobileGroup === g.id ? ' active' : ''}`}
            onClick={() => setMobileGroup(g.id)}
          >
            {g.label}
          </button>
        ))}
      </div>

      {error && (
        <div className="banner-embed">
          <ErrorBanner message={error} onRetry={() => void reload()} retrying={loading} />
        </div>
      )}

      {!draft && !error && (
        <Card>
          <LoadingState text="正在加载设置…" />
        </Card>
      )}

      <div className="settings-board">
        <div className={cellClass('entries')} data-group="entries">
          <EntryListCard
            title="客户端接入地址"
            subtitle="默认只开 5000 一个端口给内网 pierce-client 接入，浏览器访问不会走它；需要第二个入口再添加"
            icon={<Server size={16} />}
            list={draft?.tunnels ?? []}
            errors={entryErrors.tunnels}
            live={liveTunnels}
            quickPorts={TUNNEL_QUICK}
            placeholder="0.0.0.0:5000"
            dirty={dirty(['tunnel_listen'])}
            emptyError={draft && draft.tunnels.length === 0 ? '客户端接入至少保留一个地址' : undefined}
            onChange={(i, v) => changeEntry('tunnels', i, v)}
            onRemove={(i) => removeEntry('tunnels', i)}
            onAdd={() => addEntry('tunnels')}
            onQuick={(port) => addQuickEntry('tunnels', port)}
          />
        </div>

        <div className={cellClass('entries')} data-group="entries">
          <EntryListCard
            title="明文入口"
            subtitle="浏览器用 http:// 访问的端口；只给浏览器和外部访问用，按域名分到你配的隧道；不需要就删掉"
            icon={<Network size={16} />}
            list={draft?.publicHttp ?? []}
            errors={entryErrors.publicHttp}
            live={livePublicHttp}
            quickPorts={PUBLIC_HTTP_QUICK}
            placeholder="0.0.0.0:80"
            dirty={dirty(['public_http_listen'])}
            onChange={(i, v) => changeEntry('publicHttp', i, v)}
            onRemove={(i) => removeEntry('publicHttp', i)}
            onAdd={() => addEntry('publicHttp')}
            onQuick={(port) => addQuickEntry('publicHttp', port)}
          />
        </div>

        <div className={cellClass('entries')} data-group="entries">
          <EntryListCard
            title="TLS 入口"
            subtitle="浏览器用 https:// 访问的端口；只给浏览器和外部访问用，按域名分到你配的隧道；不需要就删掉"
            icon={<Network size={16} />}
            list={draft?.publicHttps ?? []}
            errors={entryErrors.publicHttps}
            live={livePublicHttps}
            quickPorts={PUBLIC_HTTPS_QUICK}
            placeholder="0.0.0.0:443"
            dirty={dirty(['public_https_listen'])}
            onChange={(i, v) => changeEntry('publicHttps', i, v)}
            onRemove={(i) => removeEntry('publicHttps', i)}
            onAdd={() => addEntry('publicHttps')}
            onQuick={(port) => addQuickEntry('publicHttps', port)}
          />
        </div>

        <div className={`${cellClass('update')} settings-cell--wide`} data-group="update">
          <Card
            title={
              <>
                更新
                {dirty([...UPDATE_FIELD_KEYS]) && <span className="dirty-mark"> · 未保存</span>}
              </>
            }
            subtitle="保存后立即生效，无需重启 · 客户端更新包的来源、检查下载与留档策略"
            actions={
              <span className="stat-icon" style={{ width: 30, height: 30 }}>
                <Download size={16} />
              </span>
            }
          >
            <div className="update-groups">
              {UPDATE_GROUPS.map((g) => (
                <section className="update-group" key={g.title}>
                  <h3 className="update-group-title">{g.title}</h3>
                  <div className="update-grid">
                    {g.fields.map((f) => (
                      <SettingRow
                        key={f.key}
                        field={f}
                        value={draft?.fields[f.key] ?? ''}
                        error={fieldError(f.key)}
                        onChange={(v) => onChange(f.key, v)}
                      />
                    ))}
                  </div>
                </section>
              ))}
            </div>
          </Card>
        </div>

        <div className={cellClass('pool')} data-group="pool">
          <Card
            title={
              <>
                连接池
                {dirty(['pool_target', 'pool_low', 'pool_max', 'http_idle_per_tunnel']) && (
                  <span className="dirty-mark"> · 未保存</span>
                )}
              </>
            }
            subtitle="客户端预建的 work 连接数，决定首包要不要等建连"
            actions={
              <span className="stat-icon" style={{ width: 30, height: 30 }}>
                <Layers size={16} />
              </span>
            }
          >
            <div className="setting-list">
              {POOL_FIELDS.map((f) => (
                <SettingRow
                  key={f.key}
                  field={f}
                  value={draft?.fields[f.key] ?? ''}
                  error={fieldError(f.key)}
                  onChange={(v) => onChange(f.key, v)}
                />
              ))}
            </div>
          </Card>
        </div>

        <div className={cellClass('limit')} data-group="limit">
          <Card
            title={
              <>
                访问限制
                {dirty(['port_range']) && <span className="dirty-mark"> · 未保存</span>}
              </>
            }
            subtitle="限制 port 端口直达模式可以独占哪些公开端口"
            actions={
              <span className="stat-icon" style={{ width: 30, height: 30 }}>
                <ShieldAlert size={16} />
              </span>
            }
          >
            <div className="setting-list">
              {LIMIT_FIELDS.map((f) => (
                <SettingRow
                  key={f.key}
                  field={f}
                  value={draft?.fields[f.key] ?? ''}
                  error={fieldError(f.key)}
                  onChange={(v) => onChange(f.key, v)}
                />
              ))}
            </div>
          </Card>
        </div>

        <div className={cellClass('heartbeat')} data-group="heartbeat">
          <Card
            title={
              <>
                心跳
                {dirty(['heartbeat_sec']) && <span className="dirty-mark"> · 未保存</span>}
              </>
            }
            subtitle="控制连接保活，3 次无响应即判死并重连"
            actions={
              <span className="stat-icon" style={{ width: 30, height: 30 }}>
                <HeartPulse size={16} />
              </span>
            }
          >
            <div className="setting-list">
              {HEARTBEAT_FIELDS.map((f) => (
                <SettingRow
                  key={f.key}
                  field={f}
                  value={draft?.fields[f.key] ?? ''}
                  error={fieldError(f.key)}
                  onChange={(v) => onChange(f.key, v)}
                />
              ))}
            </div>
          </Card>
        </div>

        <div className={cellClass('password')} data-group="password">
          <PasswordCard />
        </div>
      </div>

      {draft && (
        <div className={`save-bar${dirtyKeys.length > 0 ? ' is-dirty' : ''}`}>
          <div className="save-bar-inner">
            <span className="save-bar-text">
              {saveError ? (
                <span className="error-text">{saveError}</span>
              ) : hasErrors ? (
                <span className="error-text">有字段校验未通过，修正后才能保存</span>
              ) : dirtyKeys.length > 0 ? (
                `有 ${dirtyKeys.length} 项未保存的改动：${dirtyKeys
                  .map((k) =>
                    k === 'tunnel_listen'
                      ? '客户端接入地址'
                      : k === 'public_http_listen'
                        ? '明文入口'
                        : k === 'public_https_listen'
                          ? 'TLS 入口'
                          : k,
                  )
                  .join('、')}`
              ) : (
                '当前没有未保存的改动'
              )}
            </span>
            <div className="save-bar-actions">
              <button type="button" className="btn btn-ghost" onClick={reset} disabled={dirtyKeys.length === 0 || saving}>
                <RotateCcw size={14} />
                重置
              </button>
              <button type="button" className="btn btn-primary" onClick={() => void save()} disabled={!canSave}>
                {saving ? <span className="spinner" /> : <Save size={15} />}
                保存并生效
              </button>
            </div>
          </div>
        </div>
      )}
    </>
  );
}

function PasswordCard() {
  const toast = useToast();
  const [oldPw, setOldPw] = useState('');
  const [nextPw, setNextPw] = useState('');
  const [confirmPw, setConfirmPw] = useState('');
  const [errs, setErrs] = useState<Record<string, string>>({});
  const [saving, setSaving] = useState(false);

  const submit = async () => {
    const next: Record<string, string> = {};
    if (!oldPw) next.old = '请输入旧密码';
    if (nextPw.length < 6) next.next = '新密码至少 6 位';
    if (confirmPw !== nextPw) next.confirm = '两次输入的新密码不一致';
    setErrs(next);
    if (Object.keys(next).length > 0) return;

    setSaving(true);
    try {
      await api.changePassword(oldPw, nextPw);
      toast.success('密码已修改，下次登录请使用新密码');
      setOldPw('');
      setNextPw('');
      setConfirmPw('');
      setErrs({});
    } catch (e) {
      const message = e instanceof ApiError ? e.message : '修改失败';
      if (/旧密码|old_password/i.test(message)) setErrs({ old: message });
      else setErrs({ next: message });
    } finally {
      setSaving(false);
    }
  };

  return (
    <Card
      title="修改密码"
      subtitle="控制台登录密码，保存后立即生效"
      actions={
        <span className="stat-icon" style={{ width: 30, height: 30 }}>
          <KeyRound size={16} />
        </span>
      }
    >
      <div className="form-stack">
        <div className="field-row">
          <div className="field">
            <label htmlFor="pw-old">旧密码</label>
            <input
              id="pw-old"
              type="password"
              className={`input${errs.old ? ' invalid' : ''}`}
              value={oldPw}
              onChange={(e) => {
                setOldPw(e.target.value);
                setErrs((p) => ({ ...p, old: '' }));
              }}
              autoComplete="current-password"
            />
            {errs.old && <div className="field-error">{errs.old}</div>}
          </div>
          <div className="field">
            <label htmlFor="pw-new">新密码</label>
            <input
              id="pw-new"
              type="password"
              className={`input${errs.next ? ' invalid' : ''}`}
              value={nextPw}
              onChange={(e) => {
                setNextPw(e.target.value);
                setErrs((p) => ({ ...p, next: '' }));
              }}
              autoComplete="new-password"
            />
            {errs.next ? <div className="field-error">{errs.next}</div> : <span className="hint">至少 6 位</span>}
          </div>
        </div>
        <div className="field-row">
          <div className="field">
            <label htmlFor="pw-confirm">确认新密码</label>
            <input
              id="pw-confirm"
              type="password"
              className={`input${errs.confirm ? ' invalid' : ''}`}
              value={confirmPw}
              onChange={(e) => {
                setConfirmPw(e.target.value);
                setErrs((p) => ({ ...p, confirm: '' }));
              }}
              autoComplete="new-password"
            />
            {errs.confirm && <div className="field-error">{errs.confirm}</div>}
          </div>
          <div className="field" style={{ justifyContent: 'flex-end' }}>
            <button type="button" className="btn btn-ghost" onClick={() => void submit()} disabled={saving}>
              {saving && <span className="spinner" />}
              修改密码
            </button>
          </div>
        </div>
      </div>
    </Card>
  );
}
