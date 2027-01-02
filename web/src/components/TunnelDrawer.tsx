import { useEffect, useRef, useState } from 'react';
import { ChevronDown, Plus, X } from 'lucide-react';
import { Modal } from './Modal';
import { StatusDot } from './StatusDot';
import { Switch } from './Switch';
import { AddressInput } from './AddressInput';
import { TunnelPreview } from './TunnelPreview';
import { useToast } from './Toast';
import { api } from '../lib/api';
import { ApiError } from '../lib/errors';
import type { Client, DomainPath, Tunnel, TunnelInput, TunnelKind, TunnelProto } from '../lib/types';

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
  return clean || 'domain';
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
                {c.id === value && <span aria-hidden>✓</span>}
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

  const [kind, setKind] = useState<TunnelKind>('domain');
  const [name, setName] = useState('');
  const [nameTouched, setNameTouched] = useState(false);
  const [clientId, setClientId] = useState('');

  // 域名路由
  const [domains, setDomains] = useState<string[]>([]);
  const [domainInput, setDomainInput] = useState('');
  const [domainUpstream, setDomainUpstream] = useState('127.0.0.1:8080');
  const [tlsUpstream, setTlsUpstream] = useState('');
  const [paths, setPaths] = useState<DomainPath[]>([]);

  // 端口直连
  const [bindPort, setBindPort] = useState('');
  const [bindAddr, setBindAddr] = useState('');
  const [proto, setProto] = useState<TunnelProto>('tcp');
  const [portUpstream, setPortUpstream] = useState('127.0.0.1:22');

  const [enabled, setEnabled] = useState(true);
  const [errors, setErrors] = useState<Record<string, string>>({});
  const [generalError, setGeneralError] = useState('');
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    if (!open) return;
    setErrors({});
    setGeneralError('');
    setDomainInput('');

    if (editing && editing.kind === 'domain') {
      setKind('domain');
      setName(editing.name);
      setNameTouched(true);
      setClientId(editing.client_id);
      setEnabled(editing.enabled);
      setDomains([...(editing.domains ?? [])]);
      setDomainUpstream(editing.upstream ?? '');
      setTlsUpstream(editing.tls_upstream ?? '');
      setPaths([...(editing.paths ?? [])]);
    } else {
      setKind('domain');
      setName(editing?.name ?? '');
      setNameTouched(!!editing);
      setClientId(editing?.client_id ?? clients[0]?.id ?? '');
      setEnabled(editing ? editing.enabled : true);
      setDomains([]);
      setDomainUpstream('127.0.0.1:8080');
      setTlsUpstream('');
      setPaths([]);
    }

    if (editing && editing.kind === 'port') {
      setKind('port');
      setBindPort(String(editing.bind_port));
      setBindAddr(editing.bind_addr ?? '');
      setProto(editing.proto ?? 'tcp');
      setPortUpstream(editing.upstream);
    } else {
      setBindPort('');
      setBindAddr('');
      setProto('tcp');
      setPortUpstream('127.0.0.1:22');
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, editing]);

  useEffect(() => {
    if (kind !== 'domain' || nameTouched || domains.length === 0) return;
    setName(suggestName(domains[0]));
  }, [domains, kind, nameTouched]);

  const clearError = (key: string) =>
    setErrors((prev) => {
      if (!prev[key]) return prev;
      const next = { ...prev };
      delete next[key];
      return next;
    });

  const clientName = (id: string) => clients.find((c) => c.id === id)?.name ?? id;

  /** 域名冲突预检：精确域与通配分别按全等比较 */
  const domainConflict = (value: string): string => {
    if (!value) return '';
    const owner = tunnels.find(
      (t) => t.id !== editing?.id && t.kind === 'domain' && t.domains.includes(value),
    );
    if (!owner || owner.kind !== 'domain') return '';
    return `域名 ${value} 已被设备「${clientName(owner.client_id)}」的隧道「${owner.name}」占用`;
  };

  const addDomain = (raw: string) => {
    const value = raw.trim().toLowerCase().replace(/,$/, '');
    if (!value) return;
    if (!DOMAIN_RE.test(value)) {
      setErrors((prev) => ({ ...prev, domains: `域名格式无效：${value}（示例 app.example.com 或 *.example.com）` }));
      return;
    }
    const conflict = domainConflict(value);
    if (conflict) {
      setErrors((prev) => ({ ...prev, domains: conflict }));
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

  const setPath = (index: number, patch: Partial<DomainPath>) => {
    setPaths((list) => list.map((p, i) => (i === index ? { ...p, ...patch } : p)));
  };

  const removePath = (index: number) => {
    setPaths((list) => list.filter((_, i) => i !== index));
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

    if (kind === 'domain') {
      if (allDomains.length === 0) nextErrors.domains = '至少填一个域名，例如 app.example.com';
      if (!nextErrors.domains) {
        for (const d of allDomains) {
          const conflict = domainConflict(d);
          if (conflict) {
            nextErrors.domains = conflict;
            break;
          }
        }
      }

      const up = domainUpstream.trim();
      if (!up) nextErrors.domainUpstream = '请填写明文上游，例如 127.0.0.1:8080';
      else {
        const e = checkUpstream(up, '明文');
        if (e) nextErrors.domainUpstream = e;
      }

      const tls = tlsUpstream.trim();
      if (tls) {
        const e = checkUpstream(tls, 'TLS');
        if (e) nextErrors.tlsUpstream = e;
      }

      const seen = new Set<string>();
      paths.forEach((p, i) => {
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
      const upErr = checkUpstream(portUpstream, ' 端口映射');
      if (upErr) nextErrors.upstream = upErr;
    }

    setErrors(nextErrors);
    if (Object.keys(nextErrors).length > 0) return;

    const cleanPaths = paths
      .map((p) => ({ prefix: p.prefix.trim(), upstream: p.upstream.trim() }))
      .filter((p) => p.prefix || p.upstream);

    const payload: TunnelInput =
      kind === 'domain'
        ? {
            kind: 'domain',
            name: name.trim(),
            client_id: clientId,
            enabled,
            domains: allDomains,
            upstream: domainUpstream.trim(),
            ...(tlsUpstream.trim() ? { tls_upstream: tlsUpstream.trim() } : {}),
            ...(cleanPaths.length ? { paths: cleanPaths } : {}),
          }
        : {
            kind: 'port',
            name: name.trim(),
            client_id: clientId,
            enabled,
            bind_port: Number(bindPort),
            bind_addr: bindAddr.trim(),
            proto,
            upstream: portUpstream.trim(),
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
      if (e instanceof ApiError && e.code === 'conflict') setErrors({ domains: message });
      else setGeneralError(message);
    } finally {
      setSaving(false);
    }
  };

  return (
    <Modal
      open={open}
      title={editing ? `编辑隧道 · ${editing.name}` : '新建隧道'}
      subtitle="域名路由按域名送到内网；端口直连独占一个端口原样转发"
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
          <span className="td-sec-title">类型</span>
          <span className="td-sec-hint">域名路由按域名打开；端口直连独占端口</span>
        </header>
        <div className="seg tunnel-kind-tabs" role="radiogroup" aria-label="隧道类型">
          <button
            type="button"
            role="radio"
            aria-checked={kind === 'domain'}
            className={`seg-btn${kind === 'domain' ? ' active' : ''}`}
            onClick={() => setKind('domain')}
          >
            域名
          </button>
          <button
            type="button"
            role="radio"
            aria-checked={kind === 'port'}
            className={`seg-btn${kind === 'port' ? ' active' : ''}`}
            onClick={() => setKind('port')}
          >
            端口
          </button>
        </div>
      </section>

      <section className="td-sec">
        <header className="td-sec-head">
          <span className="td-sec-num">2</span>
          <span className="td-sec-title">填写参数</span>
          <span className="td-sec-hint">只列出当前类型需要的字段</span>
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
                placeholder={kind === 'domain' ? 'nas' : 'ssh'}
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

          {kind === 'domain' ? (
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
                    onChange={(e) => {
                      const v = e.target.value;
                      setDomainInput(v);
                      const t = v.trim().toLowerCase();
                      if (t && DOMAIN_RE.test(t)) {
                        const conflict = domainConflict(t);
                        if (conflict) setErrors((prev) => ({ ...prev, domains: conflict }));
                        else clearError('domains');
                      } else {
                        clearError('domains');
                      }
                    }}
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
                  <span className="hint">一个域名只能属于一条隧道；精确域与通配分别计算</span>
                )}
              </div>

              <div className="entry-scope-note">入口范围：所有公网入口端口都生效</div>

              <AddressInput
                label="明文上游（内网 HTTP）"
                value={domainUpstream}
                onChange={(v) => {
                  setDomainUpstream(v);
                  clearError('domainUpstream');
                }}
                hostPlaceholder="127.0.0.1"
                portPlaceholder="8080"
                invalid={!!errors.domainUpstream}
              />
              {errors.domainUpstream && !/^(格式应为|请填写|端口必须)/.test(errors.domainUpstream) ? (
                <div className="field-error">{errors.domainUpstream}</div>
              ) : !errors.domainUpstream ? (
                <span className="hint">明文 HTTP 按 Host 转发；有路径分流时按最长前缀命中</span>
              ) : null}

              <AddressInput
                label="TLS 上游（可选，TLS 直通）"
                value={tlsUpstream}
                onChange={(v) => {
                  setTlsUpstream(v);
                  clearError('tlsUpstream');
                }}
                hostPlaceholder="127.0.0.1"
                portPlaceholder="8443"
                optional
                invalid={!!errors.tlsUpstream}
              />
              {errors.tlsUpstream && !/^(格式应为|请填写|端口必须)/.test(errors.tlsUpstream) ? (
                <div className="field-error">{errors.tlsUpstream}</div>
              ) : !errors.tlsUpstream ? (
                <span className="hint">填了则按 SNI 原样直通、不解密（证书在内网服务上）；不填 = 不支持 TLS，收到 TLS 会断开</span>
              ) : null}

              <div className="field">
                <div className="inline" style={{ justifyContent: 'space-between' }}>
                  <span className="field-label">路径分流（可选，仅明文）</span>
                  <button
                    type="button"
                    className="btn btn-ghost btn-sm"
                    onClick={() => setPaths((list) => [...list, { prefix: '/', upstream: domainUpstream.trim() }])}
                  >
                    <Plus size={13} />
                    添加路径
                  </button>
                </div>
                {paths.map((p, i) => (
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
                  paths.some((_, i) => errors[`pathPrefix-${i}`] || errors[`pathUpstream-${i}`])) && (
                  <div className="field-error">路径前缀需以 / 开头且不重复，上游格式要正确</div>
                )}
                {paths.length === 0 && <span className="hint">不加路径时，明文的全部请求走上游</span>}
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
                value={portUpstream}
                onChange={(v) => {
                  setPortUpstream(v);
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
          upstream={domainUpstream}
          tlsUpstream={tlsUpstream}
          paths={paths}
          bindPort={bindPort}
          bindAddr={bindAddr}
          proto={proto}
          portUpstream={portUpstream}
          clientName={selectedClient?.name}
          clientOnline={selectedClient?.online ?? false}
        />
      </section>
    </Modal>
  );
}
