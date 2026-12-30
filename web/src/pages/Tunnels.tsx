import { useCallback, useEffect, useMemo, useState } from 'react';
import { Pencil, Plus, RefreshCw, Trash2, X } from 'lucide-react';
import { Card } from '../components/Card';
import { Table } from '../components/Table';
import type { Column } from '../components/Table';
import { ConfirmDialog, Modal } from '../components/Modal';
import { StatusDot } from '../components/StatusDot';
import { Switch } from '../components/Switch';
import { useToast } from '../components/Toast';
import { api } from '../lib/api';
import { ApiError } from '../lib/errors';
import type { Client, Tunnel, TunnelInput, TunnelMode } from '../lib/types';
import { formatBytes, formatNumber } from '../lib/format';

interface FormState {
  name: string;
  client_id: string;
  mode: TunnelMode;
  domains: string[];
  path_prefix: string;
  local: string;
  enabled: boolean;
  /** 表单里按字符串保存，提交前校验 1–65535 */
  bind_port: string;
  bind_addr: string;
}

const EMPTY_FORM: FormState = {
  name: '',
  client_id: '',
  mode: 'https',
  domains: [],
  path_prefix: '/',
  local: '',
  enabled: true,
  bind_port: '',
  bind_addr: '',
};

/** 四种模式的人话说明（契约 §2） */
const MODE_OPTIONS: { value: TunnelMode; label: string; desc: string }[] = [
  { value: 'https', label: 'https', desc: '边缘终止 HTTPS，直通内网 HTTP，最快（内网只有明文 HTTP 时选它）' },
  { value: 'http', label: 'http', desc: '边缘解析 HTTP，支持路径路由、X-Forwarded-*、HTTP/2' },
  { value: 'tcp', label: 'tcp', desc: 'SNI 透传，内网自己持证书，端到端加密' },
  {
    value: 'port',
    label: 'port 端口直达（独占公开端口）',
    desc: '公网该端口直接转到内网 local，不做任何解析，最快',
  },
];

const modeDesc = (m: TunnelMode) => MODE_OPTIONS.find((o) => o.value === m)?.desc ?? '';

function toInput(t: Tunnel, patch: Partial<TunnelInput> = {}): TunnelInput {
  return {
    name: t.name,
    client_id: t.client_id,
    mode: t.mode,
    bind_port: t.bind_port ?? null,
    bind_addr: t.bind_addr ?? '',
    domains: t.domains ?? [],
    path_prefix: t.path_prefix ?? '',
    local: t.local,
    enabled: t.enabled,
    ...patch,
  };
}

export function Tunnels() {
  const toast = useToast();
  const [tunnels, setTunnels] = useState<Tunnel[]>([]);
  const [clients, setClients] = useState<Client[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [busyId, setBusyId] = useState<string | null>(null);

  const [formOpen, setFormOpen] = useState(false);
  const [editing, setEditing] = useState<Tunnel | null>(null);
  const [form, setForm] = useState<FormState>(EMPTY_FORM);
  const [domainInput, setDomainInput] = useState('');
  const [saving, setSaving] = useState(false);
  const [formError, setFormError] = useState('');

  const [pendingDelete, setPendingDelete] = useState<Tunnel | null>(null);
  const [deleting, setDeleting] = useState(false);

  const clientName = useMemo(() => {
    const map = new Map<string, string>();
    for (const c of clients) map.set(c.id, c.name);
    return map;
  }, [clients]);

  const load = useCallback(async (silent = false) => {
    if (!silent) setLoading(true);
    try {
      const [t, c] = await Promise.all([api.tunnels(), api.clients()]);
      setTunnels(t.tunnels);
      setClients(c.clients);
      setError('');
    } catch (e) {
      setError(e instanceof ApiError ? e.message : '加载隧道失败');
    } finally {
      if (!silent) setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const openCreate = () => {
    setEditing(null);
    setForm({ ...EMPTY_FORM, client_id: clients[0]?.id ?? '', domains: [] });
    setDomainInput('');
    setFormError('');
    setFormOpen(true);
  };

  const openEdit = (t: Tunnel) => {
    setEditing(t);
    setForm({
      name: t.name,
      client_id: t.client_id,
      mode: t.mode,
      domains: [...(t.domains ?? [])],
      path_prefix: t.path_prefix ?? '',
      local: t.local ?? '',
      enabled: t.enabled,
      bind_port: t.bind_port != null ? String(t.bind_port) : '',
      bind_addr: t.bind_addr ?? '',
    });
    setDomainInput('');
    setFormError('');
    setFormOpen(true);
  };

  const addDomain = (raw: string) => {
    const value = raw.trim().toLowerCase().replace(/,$/, '');
    if (!value) return;
    if (/\s/.test(value)) {
      setFormError('域名不能包含空格');
      return;
    }
    setFormError('');
    setForm((f) => (f.domains.includes(value) ? f : { ...f, domains: [...f.domains, value] }));
    setDomainInput('');
  };

  const submit = async () => {
    const isPort = form.mode === 'port';
    const domains = [...form.domains];
    const pendingDomain = domainInput.trim().toLowerCase();
    if (pendingDomain && !domains.includes(pendingDomain)) domains.push(pendingDomain);

    if (!form.name.trim()) return setFormError('请输入隧道名称');
    if (!form.client_id) return setFormError('请选择所属客户端');
    if (!isPort && domains.length === 0) return setFormError('至少填写一个域名');
    if (!form.local.trim()) return setFormError('请填写本地目标，例如 127.0.0.1:8080');

    let bindPort: number | null = null;
    if (isPort) {
      const raw = form.bind_port.trim();
      if (!raw) return setFormError('port 模式必须填写 bind_port（1–65535）');
      const n = Number(raw);
      if (!Number.isInteger(n) || n < 1 || n > 65535) return setFormError('bind_port 必须是 1–65535 的整数');
      const clash = tunnels.find((t) => t.mode === 'port' && t.bind_port === n && t.id !== editing?.id);
      if (clash) return setFormError(`端口 ${n} 已被隧道 ${clash.name} 占用`);
      bindPort = n;
    }

    const payload: TunnelInput = {
      name: form.name.trim(),
      client_id: form.client_id,
      mode: form.mode,
      bind_port: isPort ? bindPort : null,
      bind_addr: isPort ? form.bind_addr.trim() : '',
      domains: isPort ? [] : domains,
      path_prefix: form.mode === 'http' ? form.path_prefix.trim() || '/' : '',
      local: form.local.trim(),
      enabled: form.enabled,
    };

    setSaving(true);
    setFormError('');
    try {
      if (editing) {
        const updated = await api.updateTunnel(editing.id, payload);
        setTunnels((list) => list.map((t) => (t.id === editing.id ? updated : t)));
        toast.success(`隧道 ${updated.name} 已更新`);
      } else {
        const created = await api.createTunnel(payload);
        setTunnels((list) => [...list, created]);
        toast.success(`隧道 ${created.name} 已创建`);
      }
      setFormOpen(false);
      void load(true);
    } catch (e) {
      setFormError(e instanceof ApiError ? e.message : '保存失败');
    } finally {
      setSaving(false);
    }
  };

  const toggleEnabled = async (t: Tunnel, next: boolean) => {
    setBusyId(t.id);
    setTunnels((list) => list.map((x) => (x.id === t.id ? { ...x, enabled: next } : x)));
    try {
      const updated = await api.updateTunnel(t.id, toInput(t, { enabled: next }));
      setTunnels((list) => list.map((x) => (x.id === t.id ? updated : x)));
      toast.success(`隧道 ${t.name} 已${next ? '启用' : '停用'}`);
    } catch (e) {
      setTunnels((list) => list.map((x) => (x.id === t.id ? { ...x, enabled: t.enabled } : x)));
      toast.error(e instanceof ApiError ? e.message : '切换失败');
    } finally {
      setBusyId(null);
    }
  };

  const confirmDelete = async () => {
    if (!pendingDelete) return;
    setDeleting(true);
    try {
      await api.deleteTunnel(pendingDelete.id);
      setTunnels((list) => list.filter((t) => t.id !== pendingDelete.id));
      toast.success(`已删除隧道 ${pendingDelete.name}`);
      setPendingDelete(null);
    } catch (e) {
      toast.error(e instanceof ApiError ? e.message : '删除失败');
    } finally {
      setDeleting(false);
    }
  };

  const columns: Column<Tunnel>[] = [
    {
      key: 'enabled',
      title: '启用',
      width: 66,
      render: (t) => (
        <Switch checked={t.enabled} disabled={busyId === t.id} label={`切换 ${t.name} 启用状态`} onChange={(next) => void toggleEnabled(t, next)} />
      ),
    },
    {
      key: 'name',
      title: '名称',
      render: (t) => {
        const err = t.stats?.error?.trim();
        return (
          <div className="cell-stack">
            <span style={{ color: 'var(--text)', fontWeight: 550 }}>{t.name}</span>
            {err && (
              <span className="cell-sub" style={{ color: '#fca5a5' }}>
                {err}
              </span>
            )}
          </div>
        );
      },
    },
    {
      key: 'mode',
      title: '模式',
      width: 82,
      render: (t) => (
        <span className={`badge-mode ${t.mode}`} title={modeDesc(t.mode)}>
          {t.mode}
        </span>
      ),
    },
    {
      key: 'domains',
      title: '域名 / 端口',
      render: (t) => {
        if (t.mode === 'port') {
          const pub = t.bind_addr ? `${t.bind_addr}:${t.bind_port}` : `${t.bind_port ?? '—'}`;
          return (
            <span className="mono" style={{ color: 'var(--text-dim)' }}>
              端口 {pub} → {t.local}
            </span>
          );
        }
        return t.domains?.length ? (
          <div className="chips-inline">
            {t.domains.map((d) => (
              <span className="chip" key={d}>
                {d}
              </span>
            ))}
          </div>
        ) : (
          <span style={{ color: 'var(--text-faint)' }}>—</span>
        );
      },
    },
    {
      key: 'path_prefix',
      title: 'path',
      width: 96,
      render: (t) => <span className="mono">{t.mode === 'http' ? t.path_prefix || '/' : '—'}</span>,
    },
    {
      key: 'local',
      title: '本地目标',
      render: (t) => <span className="mono">{t.local}</span>,
    },
    {
      key: 'client',
      title: '所属客户端',
      render: (t) => (
        <div className="cell-stack">
          <span>{clientName.get(t.client_id) ?? t.client_id}</span>
          <span className="cell-sub mono">{t.client_id}</span>
        </div>
      ),
    },
    {
      key: 'online',
      title: '在线',
      width: 96,
      render: (t) => {
        const err = t.stats?.error?.trim();
        if (err) {
          const code = err.split(':')[0].trim();
          return (
            <span className="inline" style={{ fontSize: 12.5 }} title={err}>
              <StatusDot state="err" />
              <span style={{ color: '#fca5a5' }}>{code}</span>
            </span>
          );
        }
        const online = !!t.stats?.online && t.enabled;
        return (
          <span className="inline" style={{ fontSize: 12.5 }}>
            <StatusDot state={online ? 'on' : t.enabled ? 'warn' : 'off'} />
            {online ? '在线' : t.enabled ? '离线' : '停用'}
          </span>
        );
      },
    },
    {
      key: 'traffic',
      title: '流量',
      align: 'right',
      render: (t) => (
        <div className="cell-stack" style={{ alignItems: 'flex-end' }}>
          <span className="num" style={{ color: 'var(--rx)' }}>
            ↓ {formatBytes(t.stats?.rx_bytes ?? 0)}
          </span>
          <span className="num" style={{ color: 'var(--tx)' }}>
            ↑ {formatBytes(t.stats?.tx_bytes ?? 0)}
          </span>
          <span className="cell-sub">{formatNumber(t.stats?.requests ?? 0)} 请求</span>
        </div>
      ),
    },
    {
      key: 'actions',
      title: '',
      align: 'right',
      width: 76,
      render: (t) => (
        <div className="row-actions">
          <button type="button" className="btn btn-icon" title="编辑隧道" onClick={() => openEdit(t)}>
            <Pencil size={15} />
          </button>
          <button type="button" className="btn btn-icon danger" title="删除隧道" onClick={() => setPendingDelete(t)}>
            <Trash2 size={15} />
          </button>
        </div>
      ),
    },
  ];

  return (
    <>
      <Card
        title="隧道"
        subtitle={`共 ${tunnels.length} 条，启用 ${tunnels.filter((t) => t.enabled).length} 条`}
        flush
        actions={
          <>
            <button type="button" className="btn btn-ghost btn-sm" onClick={() => void load()} disabled={loading}>
              <RefreshCw size={14} />
              刷新
            </button>
            <button type="button" className="btn btn-primary btn-sm" onClick={openCreate}>
              <Plus size={15} />
              新建隧道
            </button>
          </>
        }
      >
        {error && (
          <div className="banner" style={{ margin: 14 }}>
            {error}
          </div>
        )}
        <Table
          columns={columns}
          rows={tunnels}
          rowKey={(t) => t.id}
          loading={loading}
          emptyText="还没有隧道，点击「新建隧道」把公网域名指向内网服务"
        />
      </Card>

      <Modal
        open={formOpen}
        title={editing ? `编辑隧道 · ${editing.name}` : '新建隧道'}
        subtitle={
          form.mode === 'port'
            ? '端口直达：独占一个公开端口，accept 后直接搬字节，不嗅探不解析'
            : '域名匹配忽略大小写与端口，支持 *.example.com 通配'
        }
        onClose={() => setFormOpen(false)}
        width={620}
        footer={
          <>
            <button type="button" className="btn btn-ghost" onClick={() => setFormOpen(false)} disabled={saving}>
              取消
            </button>
            <button type="button" className="btn btn-primary" onClick={() => void submit()} disabled={saving}>
              {saving && <span className="spinner" />}
              {editing ? '保存修改' : '创建隧道'}
            </button>
          </>
        }
      >
        <div className="form-stack">
          <div className="field-row">
            <div className="field">
              <label htmlFor="tun-name">名称</label>
              <input
                id="tun-name"
                className="input"
                value={form.name}
                onChange={(e) => setForm({ ...form, name: e.target.value })}
                placeholder="web1"
              />
            </div>
            <div className="field">
              <label htmlFor="tun-client">所属客户端</label>
              <select
                id="tun-client"
                className="select"
                value={form.client_id}
                onChange={(e) => setForm({ ...form, client_id: e.target.value })}
              >
                {clients.length === 0 && <option value="">（请先创建客户端）</option>}
                {clients.map((c) => (
                  <option key={c.id} value={c.id}>
                    {c.name} {c.online ? '· 在线' : '· 离线'}
                  </option>
                ))}
              </select>
            </div>
          </div>

          <div className="field">
            <span className="field-label">模式</span>
            <div className="segmented">
              {MODE_OPTIONS.map((o) => (
                <button
                  key={o.value}
                  type="button"
                  title={o.desc}
                  className={form.mode === o.value ? 'active' : ''}
                  onClick={() =>
                    setForm({
                      ...form,
                      mode: o.value,
                      path_prefix: o.value === 'http' ? form.path_prefix || '/' : '',
                    })
                  }
                >
                  {o.label}
                </button>
              ))}
            </div>
            <span className="hint">{modeDesc(form.mode)}</span>
          </div>

          {form.mode !== 'port' && (
            <div className="field">
              <span className="field-label">域名（可多个，回车添加）</span>
              <div className="chip-input">
                {form.domains.map((d) => (
                  <span className="chip" key={d}>
                    {d}
                    <button
                      type="button"
                      aria-label={`移除 ${d}`}
                      onClick={() => setForm({ ...form, domains: form.domains.filter((x) => x !== d) })}
                    >
                      <X size={12} />
                    </button>
                  </span>
                ))}
                <input
                  value={domainInput}
                  onChange={(e) => setDomainInput(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' || e.key === ',' || e.key === ' ') {
                      e.preventDefault();
                      addDomain(domainInput);
                    } else if (e.key === 'Backspace' && !domainInput && form.domains.length) {
                      setForm({ ...form, domains: form.domains.slice(0, -1) });
                    }
                  }}
                  onBlur={() => addDomain(domainInput)}
                  placeholder="app.example.com"
                />
              </div>
              <span className="hint">通配写法 *.example.com；同一域名多条隧道时按最长 path_prefix 匹配</span>
            </div>
          )}

          {form.mode === 'port' && (
            <>
              <div className="field-row">
                <div className="field">
                  <label htmlFor="tun-bind-port">bind_port（公开端口 1–65535，必填）</label>
                  <input
                    id="tun-bind-port"
                    className="input mono"
                    inputMode="numeric"
                    value={form.bind_port}
                    onChange={(e) => setForm({ ...form, bind_port: e.target.value.replace(/[^\d]/g, '').slice(0, 5) })}
                    placeholder="2222"
                  />
                  <span className="hint">服务端为该隧道独占监听此端口；与网关/其它隧道冲突会 bind_failed，不影响其它隧道</span>
                </div>
                <div className="field">
                  <label htmlFor="tun-bind-addr">bind_addr（可选）</label>
                  <input
                    id="tun-bind-addr"
                    className="input mono"
                    value={form.bind_addr}
                    onChange={(e) => setForm({ ...form, bind_addr: e.target.value })}
                    placeholder="0.0.0.0"
                  />
                  <span className="hint">留空 = 监听 0.0.0.0，也可填某块网卡地址</span>
                </div>
              </div>
              <div className="hint">端口直达不参与 8443 的 SNI / Host 路由，因此不需要域名与 path_prefix。</div>
            </>
          )}

          <div className="field-row">
            <div className="field">
              <label htmlFor="tun-local">本地目标</label>
              <input
                id="tun-local"
                className="input mono"
                value={form.local}
                onChange={(e) => setForm({ ...form, local: e.target.value })}
                placeholder={form.mode === 'tcp' || form.mode === 'port' ? '127.0.0.1:22' : '127.0.0.1:8080'}
              />
              <span className="hint">
                {form.mode === 'port'
                  ? 'host:port，内网侧任意 TCP 服务（80/443/22/3306…）'
                  : form.mode === 'tcp'
                    ? 'host:port，内网侧带 TLS 的服务'
                    : 'host:port，内网侧明文 HTTP 服务'}
              </span>
            </div>
            <div className="field">
              <label htmlFor="tun-path">path_prefix</label>
              <input
                id="tun-path"
                className="input mono"
                value={form.path_prefix}
                onChange={(e) => setForm({ ...form, path_prefix: e.target.value })}
                placeholder="/"
                disabled={form.mode !== 'http'}
              />
              <span className="hint">{form.mode === 'http' ? '默认 /，表示该域名下全部路径' : '仅 http 模式生效（L7 路径路由）'}</span>
            </div>
          </div>

          <div className="field">
            <span className="field-label">启用状态</span>
            <div className="inline" style={{ height: 38 }}>
              <Switch checked={form.enabled} label="启用隧道" onChange={(next) => setForm({ ...form, enabled: next })} />
              <span style={{ fontSize: 12.5, color: 'var(--text-dim)' }}>
                {form.enabled ? '启用后立即下发到数据面' : '保存后不参与路由'}
              </span>
            </div>
          </div>

          {formError && <div className="error-text">{formError}</div>}
        </div>
      </Modal>

      <ConfirmDialog
        open={!!pendingDelete}
        title="删除隧道"
        message={
          <>
            确认删除隧道 <b className="mono">{pendingDelete?.name}</b>？
            {pendingDelete?.mode === 'port'
              ? `公网端口 ${pendingDelete.bind_port ?? '—'} 的独占监听将立即释放。`
              : '对应域名将立即停止转发。'}
          </>
        }
        busy={deleting}
        onConfirm={() => void confirmDelete()}
        onCancel={() => setPendingDelete(null)}
      />
    </>
  );
}
