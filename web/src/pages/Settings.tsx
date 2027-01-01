import { useEffect, useMemo, useState } from 'react';
import { HeartPulse, KeyRound, Layers, Network, RotateCcw, Save, Server, ShieldAlert } from 'lucide-react';
import { Card } from '../components/Card';
import { ErrorBanner } from '../components/State';
import { StatusDot } from '../components/StatusDot';
import { Switch } from '../components/Switch';
import { useToast } from '../components/Toast';
import { api } from '../lib/api';
import { ApiError } from '../lib/errors';
import { useEvents } from '../lib/events';
import type { IngressEntry, IngressStatus, Settings } from '../lib/types';
import { useLoader } from '../lib/useLoader';

/** 走底部保存条的字段（ingress_enabled 由卡片开关立即生效，不进 draft） */
type DraftKey = Exclude<keyof Settings, 'ingress_enabled'>;

interface FieldDef {
  key: DraftKey;
  hint: string;
  example: string;
  kind: 'text' | 'number';
  validate?: (v: string) => string;
}

const intRange = (min: number, max: number) => (v: string) => {
  if (!v) return '不能为空';
  if (!/^\d+$/.test(v)) return '必须是整数';
  const n = Number(v);
  if (n < min || n > max) return `取值范围 ${min}–${max}`;
  return '';
};

const listenErr = (v: string) => {
  if (!v) return '不能为空';
  if (!/^[^\s:]+:\d{1,5}$/.test(v)) return '格式应为 host:port，例如 0.0.0.0:8443';
  const port = Number(v.split(':').pop());
  if (!Number.isInteger(port) || port < 1 || port > 65535) return '端口必须是 1–65535';
  return '';
};

const optionalListenErr = (v: string) => (v ? listenErr(v) : '');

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

/** 卡 A：域名分流入口的两个地址 */
const INGRESS_FIELDS: FieldDef[] = [
  {
    key: 'ingress_http_listen',
    kind: 'text',
    example: '0.0.0.0:80',
    hint: '明文 HTTP 入口：按访问的域名找到对应隧道后转发；留空 = 该入口不监听',
    validate: optionalListenErr,
  },
  {
    key: 'ingress_https_listen',
    kind: 'text',
    example: '0.0.0.0:443',
    hint: 'HTTPS 入口：按访问的域名找到对应隧道后转发；留空 = 该入口不监听',
    validate: optionalListenErr,
  },
];

/** 卡 B：隧道接入（8443 公网入口 + 7000 客户端接入） */
const ACCESS_FIELDS: FieldDef[] = [
  {
    key: 'gateway_listen',
    kind: 'text',
    example: '0.0.0.0:8443',
    hint: '公网入口：访问和客户端接入都走这一个端口。HTTPS 在这解密并按域名分流，纯 HTTP 也走这里，客户端设 tls=true 时也用它接入',
    validate: listenErr,
  },
  {
    key: 'tunnel_listen',
    kind: 'text',
    example: '0.0.0.0:7000',
    hint: '客户端接入端口，client.toml 里的 server 填它',
    validate: listenErr,
  },
];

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

const ALL_FIELDS: FieldDef[] = [...INGRESS_FIELDS, ...ACCESS_FIELDS, ...POOL_FIELDS, ...LIMIT_FIELDS, ...HEARTBEAT_FIELDS];

const toDraft = (s: Settings): Record<DraftKey, string> => ({
  gateway_listen: s.gateway_listen,
  tunnel_listen: s.tunnel_listen,
  ingress_http_listen: s.ingress_http_listen,
  ingress_https_listen: s.ingress_https_listen,
  pool_target: String(s.pool_target),
  pool_low: String(s.pool_low),
  pool_max: String(s.pool_max),
  http_idle_per_tunnel: String(s.http_idle_per_tunnel),
  port_range: s.port_range,
  heartbeat_sec: String(s.heartbeat_sec),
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
        <label className="setting-label" htmlFor={`set-${field.key}`}>
          {field.key}
        </label>
        <div className="setting-hint">{field.hint}</div>
        <div className="setting-default">
          默认/示例 <code>{field.example}</code>
        </div>
      </div>
      <div className="setting-control">
        <input
          id={`set-${field.key}`}
          className={`input mono${error ? ' invalid' : ''}`}
          inputMode={field.kind === 'number' ? 'numeric' : undefined}
          value={value}
          disabled={disabled}
          onChange={(e) => onChange(field.kind === 'number' ? e.target.value.replace(/[^\d]/g, '').slice(0, 6) : e.target.value)}
        />
        {error && <div className="field-error">{error}</div>}
      </div>
    </div>
  );
}

/** 单个入口的监听状态行 */
function IngressEntryRow({ label, entry }: { label: string; entry: IngressEntry }) {
  const hasAddr = !!entry.addr;
  const state = entry.error ? 'err' : entry.listening ? 'on' : hasAddr ? 'warn' : 'off';
  const text = entry.error ? entry.error : entry.listening ? '监听中' : hasAddr ? '未监听' : '未启用';
  return (
    <span className={`ingress-entry${entry.error ? ' is-err' : ''}`}>
      <StatusDot state={state} />
      <span className="ingress-entry-label">{label}</span>
      <span className="mono">{entry.addr || '—'}</span>
      <span className="ingress-entry-state">{text}</span>
    </span>
  );
}

function IngressStatusBadge({ enabled, status }: { enabled: boolean; status: IngressStatus | null }) {
  if (!enabled) return <span className="pill">已关闭，未占用 80/443</span>;
  if (!status) return <span className="pill pill--warn">状态获取中</span>;
  const fail = [status.http, status.https].some((e) => !!e.error);
  if (fail) return <span className="pill pill--err">绑定失败</span>;
  const listening = [status.http, status.https].filter((e) => e.listening).length;
  const configured = [status.http, status.https].filter((e) => !!e.addr).length;
  if (listening > 0 && listening === configured) return <span className="pill pill--ok">监听中</span>;
  if (listening > 0) return <span className="pill pill--warn">部分监听</span>;
  return <span className="pill pill--warn">等待监听</span>;
}

export function SettingsPage() {
  const toast = useToast();
  const { overview } = useEvents();
  const { data, loading, error, reload, setData } = useLoader(api.settings, '加载设置失败');
  const saved = data?.settings ?? null;

  const [draft, setDraft] = useState<Record<DraftKey, string> | null>(null);
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState('');
  const [serverFieldError, setServerFieldError] = useState<{ key: string; message: string } | null>(null);

  const [toggling, setToggling] = useState(false);
  const [toggleError, setToggleError] = useState('');
  /** 开关刚切换后先用接口返回的状态，随后由 SSE 覆盖 */
  const [pokedIngress, setPokedIngress] = useState<IngressStatus | null>(null);

  // 只在首次拿到设置时填充草稿；开关切换不会重置未保存的改动
  useEffect(() => {
    if (saved && !draft) setDraft(toDraft(saved));
  }, [saved, draft]);

  const ingressOn = saved?.ingress_enabled ?? false;
  const liveIngress = overview?.server.ingress ?? null;
  // 开关切换后返回的快照只用于过渡；SSE 一推送就交回实时状态，
  // 否则绑定失败（后发生的）永远盖不住切换瞬间的「监听中」。
  useEffect(() => {
    if (!liveIngress) return;
    setPokedIngress(null);
  }, [liveIngress]);
  const ingressStatus = pokedIngress ?? liveIngress;

  const errors = useMemo(() => {
    const out: Record<string, string> = {};
    if (!draft) return out;
    for (const f of ALL_FIELDS) {
      // 入口关闭时地址不生效，不做校验，也不阻塞保存
      if (!ingressOn && (f.key === 'ingress_http_listen' || f.key === 'ingress_https_listen')) continue;
      const e = f.validate?.(draft[f.key].trim()) ?? '';
      if (e) out[f.key] = e;
    }
    if (!out.pool_low && Number(draft.pool_low) > Number(draft.pool_target)) out.pool_low = 'pool_low 不能大于 pool_target';
    if (!out.pool_max && Number(draft.pool_max) < Number(draft.pool_target)) out.pool_max = 'pool_max 不能小于 pool_target';
    if (!out.gateway_listen && !out.tunnel_listen && draft.gateway_listen.trim() === draft.tunnel_listen.trim()) {
      out.tunnel_listen = '不能与 gateway_listen 相同';
    }
    return out;
  }, [draft, ingressOn]);

  const patch = useMemo(() => {
    const out: Partial<Settings> = {};
    if (!saved || !draft) return out;
    for (const f of ALL_FIELDS) {
      const raw = draft[f.key].trim();
      if (raw === String(saved[f.key])) continue;
      (out as Record<string, unknown>)[f.key] = f.kind === 'number' ? Number(raw) : raw;
    }
    return out;
  }, [draft, saved]);

  const dirtyKeys = Object.keys(patch);
  const hasErrors = Object.keys(errors).length > 0;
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

  const toggleIngress = async (next: boolean) => {
    setToggling(true);
    setToggleError('');
    try {
      const res = await api.updateSettings({ ingress_enabled: next });
      // 只更新已保存值，保留底部保存条里未提交的改动
      setData({ settings: res.settings });
      setPokedIngress(null);
      try {
        const o = await api.overview();
        setPokedIngress(o.server.ingress);
      } catch {
        /* 状态由 SSE 兜底 */
      }
      toast.success(next ? '已热生效：域名分流入口已打开' : '已热生效：域名分流入口已关闭，:80/:443 已释放');
    } catch (e) {
      setToggleError(e instanceof ApiError ? e.message : '切换失败');
    } finally {
      setToggling(false);
    }
  };

  const fieldError = (key: DraftKey) => errors[key] ?? (serverFieldError?.key === key ? serverFieldError.message : undefined);

  const onChange = (key: DraftKey, v: string) => {
    setDraft((prev) => (prev ? { ...prev, [key]: v } : prev));
    setSaveError('');
    if (serverFieldError?.key === key) setServerFieldError(null);
  };

  const ingressErrors = [ingressStatus?.http, ingressStatus?.https]
    .filter((e): e is IngressEntry => !!e && !!e.error)
    .map((e) => `${e.addr || '入口'}: ${e.error}`);

  return (
    <>
      {error && (
        <div className="banner-embed">
          <ErrorBanner message={error} onRetry={() => void reload()} retrying={loading} />
        </div>
      )}

      {!draft && !error && (
        <Card>
          <div className="loading-block">
            <span className="spinner" />
            <span>正在加载设置…</span>
          </div>
        </Card>
      )}

      <Card
        title="域名分流入口"
        subtitle="打开即独占 :80 / :443，按访问的域名把公网流量分到各客户端的隧道"
        actions={
          <span className="stat-icon" style={{ width: 30, height: 30 }}>
            <Network size={16} />
          </span>
        }
      >
        <div className="form-stack">
          <div className={`ingress-head${ingressOn ? ' is-on' : ''}`}>
            <div className="ingress-head-main">
              <div className="ingress-title">启用 80 / 443 域名分流</div>
              <div className="ingress-desc">
                {ingressOn
                  ? '正在占用 :80 / :443，按域名把请求转到对应隧道'
                  : '关闭时不占用任何端口，:80 / :443 可被 port 模式的隧道独占'}
              </div>
            </div>
            <div className="ingress-status">
              <IngressStatusBadge enabled={ingressOn} status={ingressStatus} />
              <Switch
                checked={ingressOn}
                disabled={!saved || toggling}
                label="启用域名分流入口"
                onChange={(next) => void toggleIngress(next)}
              />
            </div>
          </div>

          {ingressOn && ingressStatus && (
            <div className="ingress-entries">
              <IngressEntryRow label="HTTP" entry={ingressStatus.http} />
              <IngressEntryRow label="HTTPS" entry={ingressStatus.https} />
            </div>
          )}

          {ingressOn && ingressErrors.length > 0 && (
            <div className="ingress-error">
              绑定失败：{ingressErrors.join('；')}。请检查端口是否被其它服务占用，或改下面的监听地址。
            </div>
          )}

          {toggleError && <div className="error-text">{toggleError}</div>}

          <div className="setting-list">
            {INGRESS_FIELDS.map((f) => (
              <SettingRow
                key={f.key}
                field={f}
                value={draft?.[f.key] ?? ''}
                error={ingressOn ? fieldError(f.key) : undefined}
                disabled={!ingressOn}
                onChange={(v) => onChange(f.key, v)}
              />
            ))}
          </div>

          <div className="ingress-rules">
            <b>路由规则</b> 按访问的域名匹配隧道里填的域名：精确域名优先于 <code>*.example.com</code> 通配；
            同一域名有多条隧道时，取最长 <code>path_prefix</code> 的那条（仅 http 模式按路径区分）。
          </div>
        </div>
      </Card>

      <Card
        title="隧道接入"
        subtitle="公网入口与客户端接入端口：8443 给访问和客户端接入共用，7000 是原来的客户端接入端口"
        actions={
          <span className="stat-icon" style={{ width: 30, height: 30 }}>
            <Server size={16} />
          </span>
        }
      >
        <div className="setting-list">
          {ACCESS_FIELDS.map((f) => (
            <SettingRow
              key={f.key}
              field={f}
              value={draft?.[f.key] ?? ''}
              error={fieldError(f.key)}
              onChange={(v) => onChange(f.key, v)}
            />
          ))}
        </div>
      </Card>

      <Card
        title="连接池"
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
              value={draft?.[f.key] ?? ''}
              error={fieldError(f.key)}
              onChange={(v) => onChange(f.key, v)}
            />
          ))}
        </div>
      </Card>

      <Card
        title="访问限制"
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
              value={draft?.[f.key] ?? ''}
              error={fieldError(f.key)}
              onChange={(v) => onChange(f.key, v)}
            />
          ))}
        </div>
      </Card>

      <Card
        title="心跳"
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
              value={draft?.[f.key] ?? ''}
              error={fieldError(f.key)}
              onChange={(v) => onChange(f.key, v)}
            />
          ))}
        </div>
      </Card>

      <PasswordCard />

      {draft && (
        <div className="save-bar">
          <div className="save-bar-inner">
            <span className="save-bar-text">
              {saveError ? (
                <span className="error-text">{saveError}</span>
              ) : hasErrors ? (
                <span className="error-text">有字段校验未通过，修正后才能保存</span>
              ) : dirtyKeys.length > 0 ? (
                `有 ${dirtyKeys.length} 项未保存的改动：${dirtyKeys.join('、')}`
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
            <button type="button" className="btn btn-primary" onClick={() => void submit()} disabled={saving}>
              {saving && <span className="spinner" />}
              修改密码
            </button>
          </div>
        </div>
      </div>
    </Card>
  );
}
