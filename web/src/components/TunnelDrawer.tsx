import { useEffect, useRef, useState } from 'react';
import { Check, ChevronDown, Globe, Plug, Plus, X } from 'lucide-react';
import { Modal } from './Modal';
import { StatusDot } from './StatusDot';
import { Switch } from './Switch';
import { AddressInput } from './AddressInput';
import { TunnelPreview } from './TunnelPreview';
import { useToast } from './Toast';
import { api } from '../lib/api';
import { ApiError } from '../lib/errors';
import type { Client, SiteBackend, SitePath, Tunnel, TunnelInput, TunnelKind, TunnelProto } from '../lib/types';

interface TunnelDrawerProps {
  open: boolean;
  editing: Tunnel | null;
  clients: Client[];
  tunnels: Tunnel[];
  onClose: () => void;
  onSaved: (tunnel: Tunnel, created: boolean) => void;
}

const DOMAIN_RE = /^(\*\.)?([a-z0-9]([a-z0-9-]*[a-z0-9])?)(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$/i;
const LOCAL_RE = /^[^\s:]+:\d{1,5}$/;
const UNIX_RE = /^unix:/i;
const SOCK_PATH_RE = /\.sock$/i;

function isUnixLocal(raw: string): boolean {
  const v = raw.trim();
  if (!v || /\s/.test(v)) return false;
  if (UNIX_RE.test(v)) return v.slice(5).trim().length > 0;
  return SOCK_PATH_RE.test(v);
}

function checkUpstream(raw: string, label: string): string {
  const t = raw.trim();
  if (!t) return `请填写${label}的上游，例如 127.0.0.1:80`;
  if (UNIX_RE.test(t)) {
    if (!isUnixLocal(t)) return 'unix: 后面要跟 socket 路径，例如 unix:/run/app.sock';
    return '';
  }
  if (isUnixLocal(t)) return '';
  if (LOCAL_RE.test(t)) {
    const port = Number(t.split(':').pop());
    if (!Number.isInteger(port) || port < 1 || port > 65535) return '端口必须是 1–65535';
    return '';
  }
  return '格式应为 host:port（如 127.0.0.1:80）或 unix:/run/app.sock';
}

function suggestName(domain: string): string {
  const base = domain.replace(/^\*\./, '').split('.')[0] ?? '';
  const clean = base
    .toLowerCase()
    .replace(/[^a-z0-9-]+/g, '-')
    .replace(/^-+|-+$/g, '');
  return clean || 'site';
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

  const [kind, setKind] = useState<TunnelKind>('site');
  const [name, setName] = useState('');
  const [nameTouched, setNameTouched] = useState(false);
  const [clientId, setClientId] = useState('');

  // site
  const [domains, setDomains] = useState<string[]>([]);
  const [domainInput, setDomainInput] = useState('');
  const [httpUpstream, setHttpUpstream] = useState('127.0.0.1:80');
  const [httpPaths, setHttpPaths] = useState<SitePath[]>([]);
  const [httpBackend, setHttpBackend] = useState<SiteBackend>('plain');
  const [httpTlsVerify, setHttpTlsVerify] = useState(true);
  const [httpSni, setHttpSni] = useState('');
  const [httpsUpstream, setHttpsUpstream] = useState('127.0.0.1:443');
  const [httpsBackend, setHttpsBackend] = useState<SiteBackend>('plain');

  // port
  const [bindPort, setBindPort] = useState('');
  const [bindAddr, setBindAddr] = useState('');
  const [proto, setProto] = useState<TunnelProto>('tcp');
  const [upstream, setUpstream] = useState('127.0.0.1:22');

  const [enabled, setEnabled] = useState(true);
  const [errors, setErrors] = useState<Record<string, string>>({});
  const [generalError, setGeneralError] = useState('');
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    if (!open) return;
    setErrors({});
    setGeneralError('');
    setDomainInput('');

    if (editing && editing.kind === 'site') {
      setKind('site');
      setName(editing.name);
      setNameTouched(true);
      setClientId(editing.client_id);
      setEnabled(editing.enabled);
      setDomains([...(editing.domains ?? [])]);
      setHttpUpstream(editing.http?.upstream ?? '');
      setHttpPaths([...(editing.http?.paths ?? [])]);
      setHttpBackend(editing.http?.backend === 'tls' ? 'tls' : 'plain');
      setHttpTlsVerify(editing.http?.tls_verify !== false);
      setHttpSni(editing.http?.tls_sni ?? '');
      setHttpsUpstream(editing.https?.upstream ?? '');
      setHttpsBackend(editing.https?.backend ?? 'plain');
    } else {
      if (editing?.kind !== 'port') setKind('site');
      setName(editing?.name ?? '');
      setNameTouched(!!editing);
      setClientId(editing?.client_id ?? clients[0]?.id ?? '');
      setEnabled(editing ? editing.enabled : true);
      setDomains([]);
      setHttpUpstream('127.0.0.1:80');
      setHttpPaths([]);
      setHttpBackend('plain');
      setHttpTlsVerify(true);
      setHttpSni('');
      setHttpsUpstream('127.0.0.1:443');
      setHttpsBackend('plain');
    }

    if (editing && editing.kind === 'port') {
      setKind('port');
      setBindPort(String(editing.bind_port));
      setBindAddr(editing.bind_addr ?? '');
      setProto(editing.proto ?? 'tcp');
      setUpstream(editing.upstream);
    } else {
      setBindPort('');
      setBindAddr('');
      setProto('tcp');
      setUpstream('127.0.0.1:22');
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, editing]);

  useEffect(() => {
    if (kind !== 'site' || nameTouched || domains.length === 0) return;
    setName(suggestName(domains[0]));
  }, [domains, kind, nameTouched]);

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
    const owner = tunnels.find((t) => t.id !== editing?.id && t.kind === 'site' && t.domains.includes(value));
    if (owner) {
      setErrors((prev) => ({ ...prev, domains: `域名 ${value} 已被站点 ${owner.name} 使用` }));
      return;
    }
    clearError('domains');
    setDomains((list) => (list.includes(value) ? list : [...list, value]));
    setDomainInput('');
  };

  const selectedClient = clients.find((c) => c.id === clientId);

  const checkName = (v: string) => {
    if (!v.trim()) return '请输入隧道名称';
    if (tunnels.some((t) => t.name === v.trim() && t.id !== editing?.id)) return '隧道名称已存在';
    return '';
  };

  const setPath = (index: number, patch: Partial<SitePath>) => {
    setHttpPaths((list) => list.map((p, i) => (i === index ? { ...p, ...patch } : p)));
  };

  const removePath = (index: number) => {
    setHttpPaths((list) => list.filter((_, i) => i !== index));
  };

  const submit = async () => {
    const nextErrors: Record<string, string> = {};
    const allDomains = [...domains];
    const pending = domainInput.trim().toLowerCase();
    if (pending) {
      if (!DOMAIN_RE.test(pending)) nextErrors.domains = `域名格式无效：${pending}`;
      else if (!allDomains.includes(pending)) allDomains.push(pending);
    }

    const nameErr = checkName(name);
    if (nameErr) nextErrors.name = nameErr;
    if (!clientId) nextErrors.client = '请选择所属客户端';

    if (kind === 'site') {
      if (allDomains.length === 0) nextErrors.domains = '至少填一个域名，例如 app.example.com';
      const owner = tunnels.find(
        (t) => t.id !== editing?.id && t.kind === 'site' && t.domains.some((d) => allDomains.includes(d)),
      );
      if (owner && owner.kind === 'site' && !nextErrors.domains) {
        nextErrors.domains = `域名 ${allDomains.find((d) => owner.domains.includes(d))} 已被站点 ${owner.name} 使用`;
      }

      const http = httpUpstream.trim();
      const https = httpsUpstream.trim();
      if (!http && !https) nextErrors.httpUpstream = '至少填写明文或 TLS 任意一侧的上游';
      if (http) {
        const e = checkUpstream(http, '明文侧');
        if (e) nextErrors.httpUpstream = e;
      }
      if (https) {
        const e = checkUpstream(https, 'TLS 侧');
        if (e) nextErrors.httpsUpstream = e;
      }
      const seen = new Set<string>();
      httpPaths.forEach((p, i) => {
        const prefix = p.prefix.trim();
        if (!prefix) nextErrors[`pathPrefix-${i}`] = '请填写路径前缀';
        else if (!prefix.startsWith('/')) nextErrors[`pathPrefix-${i}`] = '路径必须以 / 开头';
        else if (seen.has(prefix)) nextErrors[`pathPrefix-${i}`] = '路径重复';
        else seen.add(prefix);
        const e = checkUpstream(p.upstream, ' 路径');
        if (e) nextErrors[`pathUpstream-${i}`] = e;
      });
    } else {
      const portErr = (() => {
        if (!bindPort.trim()) return '必须填写独占端口';
        const n = Number(bindPort);
        if (!Number.isInteger(n) || n < 1 || n > 65535) return 'bind_port 必须是 1–65535 的整数';
        const clash = tunnels.find((t) => t.kind === 'port' && t.bind_port === n && t.id !== editing?.id);
        return clash ? `端口 ${n} 已被端口映射 ${clash.name} 占用` : '';
      })();
      if (portErr) nextErrors.bindPort = portErr;
      if (bindAddr.trim() && !/^[0-9a-fA-F:.]+$/.test(bindAddr.trim())) {
        nextErrors.bindAddr = 'bind_addr 应为 IP 地址，留空表示 0.0.0.0';
      }
      const upErr = checkUpstream(upstream, ' 端口映射');
      if (upErr) nextErrors.upstream = upErr;
    }

    setErrors(nextErrors);
    if (Object.keys(nextErrors).length > 0) return;

    const cleanPaths = httpPaths
      .map((p) => ({ prefix: p.prefix.trim(), upstream: p.upstream.trim() }))
      .filter((p) => p.prefix || p.upstream);

    const payload: TunnelInput =
      kind === 'site'
        ? {
            kind: 'site',
            name: name.trim(),
            client_id: clientId,
            enabled,
            domains: allDomains,
            ...(httpUpstream.trim()
              ? {
                  http: {
                    upstream: httpUpstream.trim(),
                    backend: httpBackend,
                    ...(httpBackend === 'tls'
                      ? {
                          tls_verify: httpTlsVerify,
                          ...(httpSni.trim() ? { tls_sni: httpSni.trim() } : {}),
                        }
                      : {}),
                    ...(cleanPaths.length ? { paths: cleanPaths } : {}),
                  },
                }
              : {}),
            ...(httpsUpstream.trim()
              ? {
                  https: {
                    upstream: httpsUpstream.trim(),
                    backend: httpsBackend,
                    ...(editing?.kind === 'site' && editing.https?.paths?.length ? { paths: editing.https.paths } : {}),
                  },
                }
              : {}),
          }
        : {
            kind: 'port',
            name: name.trim(),
            client_id: clientId,
            enabled,
            bind_port: Number(bindPort),
            bind_addr: bindAddr.trim(),
            proto,
            upstream: upstream.trim(),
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

  const httpPortLabel = '全部入口端口';
  const httpsPortLabel = '全部入口端口';

  return (
    <Modal
      open={open}
      title={editing ? `编辑隧道 · ${editing.name}` : '新建隧道'}
      subtitle="先选形态，再填上游；保存后立即热生效"
      onClose={onClose}
      width={860}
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
      <section className="td-sec">
        <header className="td-sec-head">
          <span className="td-sec-num">1</span>
          <span className="td-sec-title">选择形态</span>
          <span className="td-sec-hint">站点管域名与明文 / TLS 侧，端口映射独占一个端口</span>
        </header>
        <div className="kind-grid" role="radiogroup" aria-label="隧道形态">
          <button
            type="button"
            role="radio"
            aria-checked={kind === 'site'}
            className={`kind-option${kind === 'site' ? ' active' : ''}`}
            onClick={() => setKind('site')}
          >
            <span className="kind-icon">
              <Globe size={16} />
            </span>
            <span className="kind-text">
              <b>站点（域名）</b>
              <small>一个域名同时管明文与 TLS 两侧，一条记录就够</small>
            </span>
            <span className="kind-check" aria-hidden>
              <Check size={11} strokeWidth={3} />
            </span>
          </button>
          <button
            type="button"
            role="radio"
            aria-checked={kind === 'port'}
            className={`kind-option${kind === 'port' ? ' active' : ''}`}
            onClick={() => setKind('port')}
          >
            <span className="kind-icon">
              <Plug size={16} />
            </span>
            <span className="kind-text">
              <b>端口映射</b>
              <small>独占端口，适合 SSH / 数据库 / 任意 TCP·UDP</small>
            </span>
            <span className="kind-check" aria-hidden>
              <Check size={11} strokeWidth={3} />
            </span>
          </button>
        </div>
      </section>

      <section className="td-sec">
        <header className="td-sec-head">
          <span className="td-sec-num">2</span>
          <span className="td-sec-title">填写参数</span>
          <span className="td-sec-hint">只列出当前形态需要的字段</span>
        </header>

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
                  clearError('name');
                }}
                placeholder={kind === 'site' ? 'nas' : 'ssh'}
              />
              {errors.name ? <div className="field-error">{errors.name}</div> : <span className="hint">用于列表与日志识别</span>}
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

          {kind === 'site' ? (
            <>
              <div className="field">
                <span className="field-label">域名（回车添加，支持 *.example.com）</span>
                <div className={`chip-input${errors.domains ? ' invalid' : ''}`}>
                  {domains.map((d) => (
                    <span className="chip" key={d}>
                      {d}
                      <button type="button" aria-label={`移除 ${d}`} onClick={() => setDomains((list) => list.filter((x) => x !== d))}>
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
                  <span className="hint">同一域名一条站点；明文侧与 TLS 侧可以分别指向内网不同上游</span>
                )}
              </div>

              <div className="entry-scope-note">入口范围：所有公网入口端口都生效</div>

              <div className="v3-block">
                <div className="v3-block-head">
                  <span className="v3-block-title">明文侧</span>
                  <span className="v3-block-hint">留空 = 不使用明文侧</span>
                </div>
                <AddressInput
                  label="上游（内网目标）"
                  value={httpUpstream}
                  onChange={(v) => {
                    setHttpUpstream(v);
                    clearError('httpUpstream');
                  }}
                  hostPlaceholder="127.0.0.1"
                  portPlaceholder="80"
                  invalid={!!errors.httpUpstream}
                />
                {errors.httpUpstream && !/^(格式应为|请填写|端口必须)/.test(errors.httpUpstream) ? (
                  <div className="field-error">{errors.httpUpstream}</div>
                ) : !errors.httpUpstream ? (
                  <span className="hint">明文侧；有路径分流时按最长前缀命中</span>
                ) : null}
                <div className="field">
                  <span className="field-label">出站协议（Server 端 → 内网）</span>
                  <div className="seg" role="radiogroup" aria-label="明文侧出站协议">
                    {(['plain', 'tls'] as const).map((b) => (
                      <button
                        key={b}
                        type="button"
                        role="radio"
                        aria-checked={httpBackend === b}
                        className={`seg-btn${httpBackend === b ? ' active' : ''}`}
                        onClick={() => {
                          setHttpBackend(b);
                          if (b === 'plain') {
                            setHttpTlsVerify(true);
                            setHttpSni('');
                          }
                        }}
                      >
                        {b === 'plain' ? '明文' : 'TLS'}
                      </button>
                    ))}
                  </div>
                  <span className="hint">
                    {httpBackend === 'plain'
                      ? 'Server 端以明文 HTTP 转发给内网'
                      : 'Server 端向内网重新发起 TLS，适合内网只开 HTTPS 的服务'}
                  </span>
                </div>
                {httpBackend === 'tls' && (
                  <div className="field-row">
                    <div className="field">
                      <span className="field-label">校验上游证书</span>
                      <div className="switch-field">
                        <Switch checked={httpTlsVerify} label="校验上游证书" onChange={setHttpTlsVerify} />
                        <span className="hint">
                          {httpTlsVerify ? '默认开启：按系统根证书校验上游证书' : '已关闭：不校验上游证书，仅内网自签时使用'}
                        </span>
                      </div>
                    </div>
                    <div className="field">
                      <label htmlFor="td-http-sni">SNI 覆盖（可选）</label>
                      <input
                        id="td-http-sni"
                        className="input mono"
                        value={httpSni}
                        onChange={(e) => setHttpSni(e.target.value)}
                        placeholder="留空 = 上游主机名"
                      />
                      <span className="hint">上游是 IP 或证书名不一致时填写；留空 = 用上游主机名</span>
                    </div>
                  </div>
                )}

                <div className="field">
                  <div className="inline" style={{ justifyContent: 'space-between' }}>
                    <span className="field-label">路径分流（可选）</span>
                    <button
                      type="button"
                      className="btn btn-ghost btn-sm"
                      onClick={() => setHttpPaths((list) => [...list, { prefix: '/', upstream: httpUpstream.trim() }])}
                    >
                      <Plus size={13} />
                      添加路径
                    </button>
                  </div>
                  {httpPaths.map((p, i) => (
                    <div className="path-row" key={i}>
                      <input
                        className={`input mono${errors[`pathPrefix-${i}`] ? ' invalid' : ''}`}
                        value={p.prefix}
                        placeholder="/api"
                        aria-label={`路径 ${i + 1}`}
                        onChange={(e) => {
                          setPath(i, { prefix: e.target.value });
                          clearError(`pathPrefix-${i}`);
                        }}
                      />
                      <span className="path-arrow" aria-hidden>
                        →
                      </span>
                      <AddressInput
                        value={p.upstream}
                        onChange={(v) => {
                          setPath(i, { upstream: v });
                          clearError(`pathUpstream-${i}`);
                        }}
                        hostPlaceholder="127.0.0.1"
                        portPlaceholder="8080"
                        invalid={!!errors[`pathUpstream-${i}`]}
                      />
                      <button type="button" className="btn btn-icon danger" title="移除路径" onClick={() => removePath(i)}>
                        <X size={14} />
                      </button>
                    </div>
                  ))}
                  {(errors[Object.keys(errors).find((k) => k.startsWith('path')) ?? ''] ||
                    httpPaths.some((_, i) => errors[`pathPrefix-${i}`] || errors[`pathUpstream-${i}`])) && (
                    <div className="field-error">路径前缀需以 / 开头且不重复，上游格式要正确</div>
                  )}
                  {httpPaths.length === 0 && <span className="hint">不加路径时，明文侧全部请求走上游</span>}
                </div>
              </div>

              <div className="v3-block">
                <div className="v3-block-head">
                  <span className="v3-block-title">TLS 侧</span>
                  <span className="v3-block-hint">留空 = 不使用 TLS 侧</span>
                </div>
                {!httpsUpstream.trim() && (
                  <div className="inline-tip" role="note">
                    TLS 侧留空：https 会用该域名的托管证书（没有则默认证书）终止后按明文侧处理。
                  </div>
                )}
                <AddressInput
                  label="上游（内网目标）"
                  value={httpsUpstream}
                  onChange={(v) => {
                    setHttpsUpstream(v);
                    clearError('httpsUpstream');
                  }}
                  hostPlaceholder="127.0.0.1"
                  portPlaceholder="443"
                  invalid={!!errors.httpsUpstream}
                />
                {errors.httpsUpstream && !/^(格式应为|请填写|端口必须)/.test(errors.httpsUpstream) ? (
                  <div className="field-error">{errors.httpsUpstream}</div>
                ) : !errors.httpsUpstream ? (
                  <span className="hint">TLS 侧会按下面的内网协议处理</span>
                ) : null}
                <div className="field">
                  <span className="field-label">出站协议（Server 端 → 内网）</span>
                  <div className="seg" role="radiogroup" aria-label="TLS 侧出站协议">
                    {(['plain', 'tls'] as const).map((b) => (
                      <button
                        key={b}
                        type="button"
                        role="radio"
                        aria-checked={httpsBackend === b}
                        className={`seg-btn${httpsBackend === b ? ' active' : ''}`}
                        onClick={() => setHttpsBackend(b)}
                      >
                        {b === 'plain' ? '明文' : 'TLS'}
                      </button>
                    ))}
                  </div>
                  <span className="hint">
                    {httpsBackend === 'plain'
                      ? '用该域名的托管证书终止 TLS，再以明文转给内网；需要先在证书页上传证书'
                      : '不解密，按 SNI 直接转给内网，证书留在内网'}
                  </span>
                </div>
              </div>
            </>
          ) : (
            <>
              <div className="field-row">
                <div className="field">
                  <label htmlFor="td-bind-port">独占端口 bind_port</label>
                  <input
                    id="td-bind-port"
                    className={`input mono${errors.bindPort ? ' invalid' : ''}`}
                    inputMode="numeric"
                    value={bindPort}
                    onChange={(e) => {
                      setBindPort(e.target.value.replace(/[^\d]/g, '').slice(0, 5));
                      clearError('bindPort');
                    }}
                    placeholder="2222"
                  />
                  {errors.bindPort ? <div className="field-error">{errors.bindPort}</div> : <span className="hint">1–65535，独占监听；冲突只影响本条</span>}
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
              <div className="field">
                <span className="field-label">传输协议</span>
                <div className="seg" role="radiogroup" aria-label="传输协议">
                  {(['tcp', 'udp'] as const).map((p) => (
                    <button
                      key={p}
                      type="button"
                      role="radio"
                      aria-checked={proto === p}
                      className={`seg-btn${proto === p ? ' active' : ''}`}
                      onClick={() => setProto(p)}
                    >
                      {p.toUpperCase()}
                    </button>
                  ))}
                </div>
              </div>
              <AddressInput
                label="上游 upstream"
                value={upstream}
                onChange={(v) => {
                  setUpstream(v);
                  clearError('upstream');
                }}
                hostPlaceholder="127.0.0.1"
                portPlaceholder={proto === 'udp' ? '53' : '22'}
                allowUnix
                invalid={!!errors.upstream}
              />
              {errors.upstream && !/^(格式应为|请填写|端口必须)/.test(errors.upstream) ? (
                <div className="field-error">{errors.upstream}</div>
              ) : !errors.upstream ? (
                <span className="hint">地址:端口，或 unix:/run/app.sock（相对路径按客户端配置目录解析）</span>
              ) : null}
            </>
          )}

          <div className="field">
            <span className="field-label">启用状态</span>
            <div className="inline" style={{ height: 38 }}>
              <Switch checked={enabled} label="启用隧道" onChange={setEnabled} />
              <span style={{ fontSize: 12.5, color: 'var(--text-dim)' }}>{enabled ? '保存后立即下发到数据面' : '保存但不参与路由'}</span>
            </div>
          </div>

          {generalError && <div className="error-text">{generalError}</div>}
        </div>
      </section>

      <section className="td-sec">
        <header className="td-sec-head">
          <span className="td-sec-num">3</span>
          <span className="td-sec-title">链路预览</span>
          <span className="td-sec-hint">跟着上面的参数实时变化</span>
        </header>
        <TunnelPreview
          kind={kind}
          domains={domains}
          httpUpstream={httpUpstream}
          httpPortLabel={httpPortLabel}
          httpBackend={httpBackend}
          httpPaths={httpPaths}
          httpsUpstream={httpsUpstream}
          httpsPortLabel={httpsPortLabel}
          httpsBackend={httpsBackend}
          bindPort={bindPort}
          bindAddr={bindAddr}
          proto={proto}
          upstream={upstream}
          clientName={selectedClient?.name}
          clientOnline={selectedClient?.online ?? false}
        />
      </section>
    </Modal>
  );
}
