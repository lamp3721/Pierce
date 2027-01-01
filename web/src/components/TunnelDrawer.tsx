import { useEffect, useRef, useState } from 'react';
import { Check, ChevronDown, Globe, Lock, Plug, ShieldCheck, X } from 'lucide-react';
import { Modal } from './Modal';
import { StatusDot } from './StatusDot';
import { Switch } from './Switch';
import { TunnelPreview } from './TunnelPreview';
import { useToast } from './Toast';
import { api } from '../lib/api';
import { ApiError } from '../lib/errors';
import type { Client, Tunnel, TunnelInput, TunnelMode } from '../lib/types';

interface TunnelDrawerProps {
  open: boolean;
  editing: Tunnel | null;
  clients: Client[];
  tunnels: Tunnel[];
  onClose: () => void;
  onSaved: (tunnel: Tunnel, created: boolean) => void;
}

const MODES: {
  value: TunnelMode;
  title: string;
  desc: string;
  use: string;
  cert: string;
  crypt: string;
  icon: typeof Globe;
}[] = [
  {
    value: 'port',
    title: 'port 端口直达',
    desc: 'Server 端独占一个公开端口，不看也不改内容，原样转给内网',
    use: 'SSH / 数据库 / RDP / 裸 80·443',
    cert: '内网自持（SSH 密钥 / 数据库凭据）',
    crypt: '端到端由两端协议决定，Server 端不参与',
    icon: Plug,
  },
  {
    value: 'tcp',
    title: 'tcp 透传（只看域名）',
    desc: 'Server 端只看域名（SNI）决定转给谁，内容不解密，证书在内网',
    use: '内网自带 TLS 的 HTTPS / 任意 TLS 协议',
    cert: '内网',
    crypt: '浏览器 ↔ Server 端 TLS，隧道段仍是密文',
    icon: Lock,
  },
  {
    value: 'https',
    title: 'https 解开转发（默认）',
    desc: 'Server 端用托管证书解开 HTTPS，再以明文转给内网 HTTP 服务（默认）',
    use: '内网只有 HTTP、要对外 HTTPS：省 CPU',
    cert: 'Server 端托管（控制台上传）',
    crypt: '浏览器 ↔ Server 端 TLS；隧道段默认明文，可开 tls=true',
    icon: ShieldCheck,
  },
  {
    value: 'http',
    title: 'http 读懂再转发',
    desc: 'Server 端解开 HTTPS 并读懂 HTTP：可按路径分流、给内网带真实客户端 IP（X-Forwarded-For）、支持 HTTP/2',
    use: '需要 path 路由、请求头透传、h2',
    cert: 'Server 端托管（控制台上传）',
    crypt: '浏览器 ↔ Server 端 TLS；隧道段默认明文，可开 tls=true',
    icon: Globe,
  },
];

const DOMAIN_RE = /^(\*\.)?([a-z0-9]([a-z0-9-]*[a-z0-9])?)(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$/i;
const LOCAL_RE = /^[^\s:]+:\d{1,5}$/;

const DEFAULT_LOCAL: Record<TunnelMode, string> = {
  https: '127.0.0.1:8080',
  http: '127.0.0.1:8080',
  tcp: '127.0.0.1:22',
  port: '127.0.0.1:22',
};

function suggestName(domain: string): string {
  const base = domain.replace(/^\*\./, '').split('.')[0] ?? '';
  const clean = base
    .toLowerCase()
    .replace(/[^a-z0-9-]+/g, '-')
    .replace(/^-+|-+$/g, '');
  return clean || 'tunnel';
}

function buildPreview(
  mode: TunnelMode,
  domains: string[],
  pathPrefix: string,
  local: string,
  bindPort: string,
  bindAddr: string,
): string {
  const target = local.trim() || '<本地目标>';
  const domain = domains[0] ?? '<域名>';
  const more = domains.length > 1 ? ` +${domains.length - 1}` : '';

  if (mode === 'port') {
    const port = bindPort.trim() || '<端口>';
    const pub = bindAddr.trim() ? `${bindAddr.trim()}:${port}` : `:${port}`;
    return `公网 ${pub} → 内网 ${target}：端口直达，不看也不改内容`;
  }
  if (mode === 'tcp') {
    return `tls://${domain}${more} → ${target} · Server 端只看域名（SNI）决定转给谁，内容不解密，证书在内网`;
  }
  if (mode === 'https') return `https://${domain}${more} → ${target} · Server 端用托管证书解开 HTTPS，再以明文转给内网 HTTP 服务`;
  return `https://${domain}${more}${pathPrefix.trim() || '/'} → ${target} · Server 端解开 HTTPS 并读懂 HTTP：按路径分流、带真实客户端 IP（X-Forwarded-For）`;
}

interface ClientPickerProps {
  clients: Client[];
  value: string;
  onChange: (id: string) => void;
  error?: string;
}

function ClientPicker({ clients, value, onChange, error }: ClientPickerProps) {
  const [open, setOpen] = useState(false);
  const boxRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!open) return;
    const onDoc = (e: MouseEvent) => {
      if (boxRef.current && !boxRef.current.contains(e.target as Node)) setOpen(false);
    };
    document.addEventListener('mousedown', onDoc);
    return () => document.removeEventListener('mousedown', onDoc);
  }, [open]);

  const current = clients.find((c) => c.id === value);

  return (
    <div className="field">
      <span className="field-label">所属客户端</span>
      <div className="dropdown" ref={boxRef}>
        <button type="button" className={`dropdown-trigger${error ? ' invalid' : ''}`} onClick={() => setOpen((o) => !o)} aria-expanded={open}>
          {current ? (
            <>
              <StatusDot state={current.online ? 'on' : 'off'} />
              <span className="ellipsis">{current.name}</span>
              <span className="dropdown-meta">{current.online ? '在线' : '离线'}</span>
            </>
          ) : (
            <span className="dropdown-placeholder">请选择客户端</span>
          )}
          <ChevronDown size={14} style={{ marginLeft: 'auto', color: 'var(--text-faint)' }} />
        </button>
        {open && (
          <div className="dropdown-panel">
            {clients.length === 0 && <div className="dropdown-empty">还没有客户端，请先到「客户端」页创建</div>}
            {clients.map((c) => (
              <button
                key={c.id}
                type="button"
                className={`dropdown-item${c.id === value ? ' active' : ''}`}
                onClick={() => {
                  onChange(c.id);
                  setOpen(false);
                }}
              >
                <StatusDot state={c.online ? 'on' : 'off'} />
                <span className="ellipsis">{c.name}</span>
                <span className="dropdown-meta">
                  {c.online ? '在线' : '离线'}
                  {c.work_conns ? ` · ${c.idle_conns ?? 0}/${c.work_conns}` : ''}
                </span>
                {c.id === value && <Check size={14} />}
              </button>
            ))}
          </div>
        )}
      </div>
      {error ? <div className="field-error">{error}</div> : <span className="hint">客户端是真正发起内网连接的那一端</span>}
    </div>
  );
}

export function TunnelDrawer({ open, editing, clients, tunnels, onClose, onSaved }: TunnelDrawerProps) {
  const toast = useToast();

  const [mode, setMode] = useState<TunnelMode>('https');
  const [name, setName] = useState('');
  const [nameTouched, setNameTouched] = useState(false);
  const [clientId, setClientId] = useState('');
  const [domains, setDomains] = useState<string[]>([]);
  const [domainInput, setDomainInput] = useState('');
  const [pathPrefix, setPathPrefix] = useState('/');
  const [bindPort, setBindPort] = useState('');
  const [bindAddr, setBindAddr] = useState('');
  const [local, setLocal] = useState('');
  const [enabled, setEnabled] = useState(true);
  const [errors, setErrors] = useState<Record<string, string>>({});
  const [generalError, setGeneralError] = useState('');
  const [saving, setSaving] = useState(false);

  // 打开时按编辑对象或默认值初始化
  useEffect(() => {
    if (!open) return;
    setErrors({});
    setGeneralError('');
    setDomainInput('');
    if (editing) {
      setMode(editing.mode);
      setName(editing.name);
      setNameTouched(true);
      setClientId(editing.client_id);
      setDomains([...(editing.domains ?? [])]);
      setPathPrefix(editing.path_prefix || '/');
      setBindPort(editing.bind_port != null ? String(editing.bind_port) : '');
      setBindAddr(editing.bind_addr ?? '');
      setLocal(editing.local ?? '');
      setEnabled(editing.enabled);
    } else {
      setMode('https');
      setName('');
      setNameTouched(false);
      setClientId(clients[0]?.id ?? '');
      setDomains([]);
      setPathPrefix('/');
      setBindPort('');
      setBindAddr('');
      setLocal('');
      setEnabled(true);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, editing]);

  // 名称跟随第一个域名自动建议（用户手动改过就不再覆盖）
  useEffect(() => {
    if (nameTouched || domains.length === 0) return;
    setName(suggestName(domains[0]));
  }, [domains, nameTouched]);

  const clearError = (key: string) =>
    setErrors((prev) => {
      if (!prev[key]) return prev;
      const next = { ...prev };
      delete next[key];
      return next;
    });

  const addDomain = (raw: string) => {
    const value = raw.trim().toLowerCase().replace(/,$/, '');
    if (!value) return;
    if (!DOMAIN_RE.test(value)) {
      setErrors((prev) => ({ ...prev, domains: `域名格式无效：${value}（示例 app.example.com 或 *.example.com）` }));
      return;
    }
    clearError('domains');
    setDomains((list) => (list.includes(value) ? list : [...list, value]));
    setDomainInput('');
  };

  const preview = buildPreview(mode, domains, pathPrefix, local, bindPort, bindAddr);
  const selectedClient = clients.find((c) => c.id === clientId);

  // 就地校验：提交时全量校验，出错后边改边复验
  const checkName = (v: string) => {
    if (!v.trim()) return '请输入隧道名称';
    if (tunnels.some((t) => t.name === v.trim() && t.id !== editing?.id)) return '隧道名称已存在';
    return '';
  };
  const checkLocal = (v: string) => {
    if (!v.trim()) return '请填写本地目标，例如 127.0.0.1:8080';
    if (!LOCAL_RE.test(v.trim())) return '格式应为 host:port，例如 127.0.0.1:8080';
    return '';
  };
  const checkBindPort = (raw: string) => {
    if (!raw.trim()) return 'port 模式必须填写公开端口（1–65535）';
    const n = Number(raw);
    if (!Number.isInteger(n) || n < 1 || n > 65535) return 'bind_port 必须是 1–65535 的整数';
    const clash = tunnels.find((t) => t.mode === 'port' && t.bind_port === n && t.id !== editing?.id);
    return clash ? `端口 ${n} 已被隧道 ${clash.name} 占用` : '';
  };
  const checkPath = (v: string) => (v.trim() && !v.trim().startsWith('/') ? 'path_prefix 必须以 / 开头' : '');

  const revalidate = (key: string, value: string) => {
    setErrors((prev) => {
      if (!prev[key]) return prev;
      const next = { ...prev };
      const msg =
        key === 'name'
          ? checkName(value)
          : key === 'local'
            ? checkLocal(value)
            : key === 'bindPort'
              ? checkBindPort(value)
              : key === 'path'
                ? checkPath(value)
                : '';
      if (msg) next[key] = msg;
      else delete next[key];
      return next;
    });
  };

  const submit = async () => {
    const nextErrors: Record<string, string> = {};
    const allDomains = [...domains];
    const pending = domainInput.trim().toLowerCase();
    if (pending) {
      if (DOMAIN_RE.test(pending)) {
        if (!allDomains.includes(pending)) allDomains.push(pending);
      } else {
        nextErrors.domains = `域名格式无效：${pending}`;
      }
    }

    const nameErr = checkName(name);
    if (nameErr) nextErrors.name = nameErr;

    if (!clientId) nextErrors.client = '请选择所属客户端';

    if (mode !== 'port' && allDomains.length === 0) {
      nextErrors.domains = mode === 'tcp' ? 'tcp 按 SNI 路由，至少填一个域名' : '至少填一个域名，例如 app.example.com';
    }
    if (mode === 'http') {
      const pathErr = checkPath(pathPrefix);
      if (pathErr) nextErrors.path = pathErr;
    }

    const localErr = checkLocal(local);
    if (localErr) nextErrors.local = localErr;

    if (mode === 'port') {
      const portErr = checkBindPort(bindPort);
      if (portErr) nextErrors.bindPort = portErr;
      if (bindAddr.trim() && !/^[0-9a-fA-F:.]+$/.test(bindAddr.trim())) {
        nextErrors.bindAddr = 'bind_addr 应为 IP 地址，留空表示 0.0.0.0';
      }
    }

    setErrors(nextErrors);
    if (Object.keys(nextErrors).length > 0) return;

    const payload: TunnelInput = {
      name: name.trim(),
      client_id: clientId,
      mode,
      bind_port: mode === 'port' ? Number(bindPort.trim()) : null,
      bind_addr: mode === 'port' ? bindAddr.trim() : '',
      domains: mode === 'port' ? [] : allDomains,
      path_prefix: mode === 'http' ? pathPrefix.trim() || '/' : '',
      local: local.trim(),
      enabled,
    };

    setSaving(true);
    setGeneralError('');
    try {
      if (editing) {
        const updated = await api.updateTunnel(editing.id, payload);
        toast.success(`隧道 ${updated.name} 已更新`);
        onSaved(updated, false);
      } else {
        const created = await api.createTunnel(payload);
        toast.success(`隧道 ${created.name} 已创建`);
        onSaved(created, true);
      }
      onClose();
    } catch (e) {
      const message = e instanceof ApiError ? e.message : '保存失败';
      if (e instanceof ApiError && e.code === 'conflict') setErrors({ name: message });
      else setGeneralError(message);
    } finally {
      setSaving(false);
    }
  };

  return (
    <Modal
      open={open}
      title={editing ? `编辑隧道 · ${editing.name}` : '新建隧道'}
      subtitle="先选模式，再填参数；下方链路预览实时显示最终效果"
      onClose={onClose}
      width={720}
      panelClassName="modal-tunnel"
      backdropClassName="modal-backdrop-tunnel"
      footer={
        <>
          <span className="modal-foot-note">
            {editing ? `最后更新 ${new Date(editing.updated_at * 1000).toLocaleString('zh-CN')}` : '保存后立即热生效，无需重启'}
          </span>
          <button type="button" className="btn btn-ghost" onClick={onClose} disabled={saving}>
            取消
          </button>
          <button type="button" className="btn btn-primary" onClick={() => void submit()} disabled={saving}>
            {saving && <span className="spinner" />}
            {editing ? '保存修改' : '创建隧道'}
          </button>
        </>
      }
    >
      <section className="modal-section">
        <div className="modal-section-title">1 · 选择模式</div>
        <div className="mode-grid">
          {MODES.map((m) => (
            <button
              key={m.value}
              type="button"
              className={`mode-card${mode === m.value ? ' active' : ''}`}
              onClick={() => setMode(m.value)}
              aria-pressed={mode === m.value}
            >
              <span className="mode-card-icon">
                <m.icon size={16} />
              </span>
              <span className="mode-card-body">
                <span className="mode-card-title">
                  {m.title}
                  {mode === m.value && <Check size={13} />}
                </span>
                <span className="mode-card-desc">{m.desc}</span>
                <span className="mode-card-use">适用：{m.use}</span>
                <span className="mode-card-facts">
                  <span>证书：{m.cert}</span>
                  <span>加密范围：{m.crypt}</span>
                </span>
              </span>
            </button>
          ))}
        </div>
      </section>

      <TunnelPreview
        key={mode}
        mode={mode}
        domains={domains}
        pathPrefix={pathPrefix}
        local={local}
        bindPort={bindPort}
        bindAddr={bindAddr}
        clientName={selectedClient?.name}
        clientOnline={selectedClient?.online ?? false}
        summary={preview}
      />

      <section className="modal-section">
        <div className="modal-section-title">2 · 填写参数</div>
        <div className="form-stack">
          <div className="field-row">
            <div className="field">
              <label htmlFor="td-name">名称</label>
              <input
                id="td-name"
                className={`input${errors.name ? ' invalid' : ''}`}
                value={name}
                onChange={(e) => {
                  setName(e.target.value);
                  setNameTouched(true);
                  revalidate('name', e.target.value);
                }}
                placeholder="web1"
              />
              {errors.name ? (
                <div className="field-error">{errors.name}</div>
              ) : (
                <span className="hint">不填时按第一个域名自动建议</span>
              )}
            </div>
            <ClientPicker
              clients={clients}
              value={clientId}
              onChange={(id) => {
                setClientId(id);
                clearError('client');
              }}
              error={errors.client}
            />
          </div>

          {mode !== 'port' && (
            <div className="field">
              <span className="field-label">域名（回车添加，支持 *.example.com）</span>
              <div className={`chip-input${errors.domains ? ' invalid' : ''}`}>
                {domains.map((d) => (
                  <span className="chip" key={d}>
                    {d}
                    <button
                      type="button"
                      aria-label={`移除 ${d}`}
                      onClick={() => setDomains((list) => list.filter((x) => x !== d))}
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
                    } else if (e.key === 'Backspace' && !domainInput && domains.length) {
                      setDomains((list) => list.slice(0, -1));
                    }
                  }}
                  onBlur={() => addDomain(domainInput)}
                  placeholder="app.example.com"
                />
              </div>
              {errors.domains ? (
                <div className="field-error">{errors.domains}</div>
              ) : (
                <span className="hint">匹配忽略大小写与端口；同一域名多条隧道时按最长 path_prefix 命中</span>
              )}
            </div>
          )}

          {mode === 'http' && (
            <div className="field">
              <label htmlFor="td-path">path_prefix</label>
              <input
                id="td-path"
                className={`input mono${errors.path ? ' invalid' : ''}`}
                value={pathPrefix}
                onChange={(e) => {
                  setPathPrefix(e.target.value);
                  revalidate('path', e.target.value);
                }}
                placeholder="/"
              />
              {errors.path ? <div className="field-error">{errors.path}</div> : <span className="hint">默认 / 表示该域名下全部路径；仅 http 模式生效</span>}
            </div>
          )}

          {mode === 'port' && (
            <div className="field-row">
              <div className="field">
                <label htmlFor="td-bind-port">公开端口 bind_port</label>
                <input
                  id="td-bind-port"
                  className={`input mono${errors.bindPort ? ' invalid' : ''}`}
                  inputMode="numeric"
                  value={bindPort}
                  onChange={(e) => {
                    const v = e.target.value.replace(/[^\d]/g, '').slice(0, 5);
                    setBindPort(v);
                    revalidate('bindPort', v);
                  }}
                  placeholder="2222"
                />
                {errors.bindPort ? (
                  <div className="field-error">{errors.bindPort}</div>
                ) : (
                  <span className="hint">1–65535，服务端独占监听；冲突会 bind_failed，不影响其它隧道</span>
                )}
              </div>
              <div className="field">
                <label htmlFor="td-bind-addr">bind_addr（可选）</label>
                <input
                  id="td-bind-addr"
                  className={`input mono${errors.bindAddr ? ' invalid' : ''}`}
                  value={bindAddr}
                  onChange={(e) => {
                    setBindAddr(e.target.value);
                    clearError('bindAddr');
                  }}
                  placeholder="0.0.0.0"
                />
                {errors.bindAddr ? <div className="field-error">{errors.bindAddr}</div> : <span className="hint">留空 = 监听 0.0.0.0</span>}
              </div>
            </div>
          )}

          <div className="field">
            <label htmlFor="td-local">本地目标 local</label>
            <input
              id="td-local"
              className={`input mono${errors.local ? ' invalid' : ''}`}
              value={local}
              onChange={(e) => {
                setLocal(e.target.value);
                revalidate('local', e.target.value);
              }}
              placeholder={DEFAULT_LOCAL[mode]}
            />
            {errors.local ? (
              <div className="field-error">{errors.local}</div>
            ) : (
              <span className="hint">
                {mode === 'port'
                  ? 'host:port，内网侧任意 TCP 服务（80/443/22/3306…）'
                  : mode === 'tcp'
                    ? 'host:port，内网侧带 TLS 的服务'
                    : 'host:port，内网侧明文 HTTP 服务'}
              </span>
            )}
          </div>

          <div className="field">
            <span className="field-label">启用状态</span>
            <div className="inline" style={{ height: 38 }}>
              <Switch checked={enabled} label="启用隧道" onChange={setEnabled} />
              <span style={{ fontSize: 12.5, color: 'var(--text-dim)' }}>
                {enabled ? '保存后立即下发到数据面' : '保存但不参与路由'}
              </span>
            </div>
          </div>

          {generalError && <div className="error-text">{generalError}</div>}
        </div>
      </section>
    </Modal>
  );
}
