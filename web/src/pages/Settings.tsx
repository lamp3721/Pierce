import { useEffect, useMemo, useState } from 'react';
import { Globe, HeartPulse, KeyRound, Layers, RotateCcw, Save, ShieldAlert } from 'lucide-react';
import { Card } from '../components/Card';
import { ErrorBanner } from '../components/State';
import { useToast } from '../components/Toast';
import { api } from '../lib/api';
import { ApiError } from '../lib/errors';
import type { Settings } from '../lib/types';
import { useLoader } from '../lib/useLoader';

type SettingKey = keyof Settings;

interface FieldDef {
  key: SettingKey;
  hint: string;
  example: string;
  kind: 'text' | 'number';
  validate?: (v: string) => string;
}

interface GroupDef {
  id: string;
  title: string;
  subtitle: string;
  icon: typeof Globe;
  fields: FieldDef[];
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

const optionalListenErr = (v: string) => {
  if (!v) return '';
  return listenErr(v);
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

const GROUPS: GroupDef[] = [
  {
    id: 'gateway',
    title: '网关',
    subtitle: '按域名（Host / SNI）分流：80/443 是标准入口，8443 是合并入口',
    icon: Globe,
    fields: [
      {
        key: 'vhost_http_listen',
        kind: 'text',
        example: '0.0.0.0:80',
        hint: '域名分流入口（明文 HTTP）：按 Host 路由到 http / https 模式的隧道；留空 = 不启用',
        validate: optionalListenErr,
      },
      {
        key: 'vhost_https_listen',
        kind: 'text',
        example: '0.0.0.0:443',
        hint: '域名分流入口（HTTPS）：按 SNI 路由到 https / http / tcp 模式的隧道；留空 = 不启用',
        validate: optionalListenErr,
      },
      {
        key: 'gateway_listen',
        kind: 'text',
        example: '0.0.0.0:8443',
        hint: '合并入口：同一端口同时接 HTTPS 终止、SNI 路由、明文 HTTP（还可兼作 ALPN 隧道入口）',
        validate: listenErr,
      },
      {
        key: 'tunnel_listen',
        kind: 'text',
        example: '0.0.0.0:7000',
        hint: '客户端接入端口，pierce-client 配置里的 server 填它',
        validate: listenErr,
      },
    ],
  },
  {
    id: 'pool',
    title: '连接池',
    subtitle: '客户端预建的 work 连接数，决定首包要不要等建连',
    icon: Layers,
    fields: [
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
    ],
  },
  {
    id: 'limit',
    title: '访问限制',
    subtitle: '限制 port 端口直达模式可以独占哪些公开端口',
    icon: ShieldAlert,
    fields: [
      {
        key: 'port_range',
        kind: 'text',
        example: '10000-20000（留空 = 不限制）',
        hint: 'port 模式的 bind_port 必须落在该范围，否则报 port_not_allowed；80/443 与网关/分流入口端口永远保留，port 模式不能占用',
        validate: portRangeErr,
      },
    ],
  },
  {
    id: 'heartbeat',
    title: '心跳',
    subtitle: '控制连接保活，3 次无响应即判死并重连',
    icon: HeartPulse,
    fields: [
      {
        key: 'heartbeat_sec',
        kind: 'number',
        example: '15',
        hint: 'control 连接心跳间隔（秒），45 秒无 PONG 判死重连',
        validate: intRange(5, 300),
      },
    ],
  },
];

const ALL_FIELDS = GROUPS.flatMap((g) => g.fields);

const toDraft = (s: Settings): Record<SettingKey, string> => ({
  gateway_listen: s.gateway_listen,
  tunnel_listen: s.tunnel_listen,
  vhost_http_listen: s.vhost_http_listen,
  vhost_https_listen: s.vhost_https_listen,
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
  onChange,
}: {
  field: FieldDef;
  value: string;
  error?: string;
  onChange: (v: string) => void;
}) {
  return (
    <div className="setting-row">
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
          onChange={(e) => onChange(field.kind === 'number' ? e.target.value.replace(/[^\d]/g, '').slice(0, 6) : e.target.value)}
        />
        {error && <div className="field-error">{error}</div>}
      </div>
    </div>
  );
}

export function SettingsPage() {
  const toast = useToast();
  const { data, loading, error, reload, setData } = useLoader(api.settings, '加载设置失败');
  const saved = data?.settings ?? null;

  const [draft, setDraft] = useState<Record<SettingKey, string> | null>(null);
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState('');
  const [serverFieldError, setServerFieldError] = useState<{ key: string; message: string } | null>(null);

  useEffect(() => {
    if (saved) setDraft(toDraft(saved));
  }, [saved]);

  const errors = useMemo(() => {
    const out: Record<string, string> = {};
    if (!draft) return out;
    for (const f of ALL_FIELDS) {
      const e = f.validate?.(draft[f.key].trim()) ?? '';
      if (e) out[f.key] = e;
    }
    if (!out.pool_low && Number(draft.pool_low) > Number(draft.pool_target)) out.pool_low = 'pool_low 不能大于 pool_target';
    if (!out.pool_max && Number(draft.pool_max) < Number(draft.pool_target)) out.pool_max = 'pool_max 不能小于 pool_target';
    if (!out.gateway_listen && !out.tunnel_listen && draft.gateway_listen.trim() === draft.tunnel_listen.trim()) {
      out.tunnel_listen = '不能与 gateway_listen 相同';
    }
    return out;
  }, [draft]);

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

  const fieldError = (key: SettingKey) => errors[key] ?? (serverFieldError?.key === key ? serverFieldError.message : undefined);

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

      {GROUPS.map((g) => (
        <Card key={g.id} title={g.title} subtitle={g.subtitle} actions={<span className="stat-icon" style={{ width: 30, height: 30 }}><g.icon size={16} /></span>}>
          <div className="setting-list">
            {g.fields.map((f) => (
              <SettingRow
                key={f.key}
                field={f}
                value={draft?.[f.key] ?? ''}
                error={fieldError(f.key)}
                onChange={(v) => {
                  setDraft((prev) => (prev ? { ...prev, [f.key]: v } : prev));
                  setSaveError('');
                  if (serverFieldError?.key === f.key) setServerFieldError(null);
                }}
              />
            ))}
          </div>
        </Card>
      ))}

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
