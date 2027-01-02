import { useEffect, useState } from 'react';
import { Plus, RefreshCw, Settings2, Trash2 } from 'lucide-react';
import { Card } from '../components/Card';
import { PageHeader } from '../components/PageHeader';
import { CodeBlock } from '../components/CodeBlock';
import { Table } from '../components/Table';
import type { Column } from '../components/Table';
import { ConfirmDialog, Modal } from '../components/Modal';
import { ErrorBanner, RefreshButton } from '../components/State';
import { StatusDot } from '../components/StatusDot';
import { useToast } from '../components/Toast';
import { api } from '../lib/api';
import { ApiError } from '../lib/errors';
import type { Client } from '../lib/types';
import { formatDate, formatDuration, formatNumber } from '../lib/format';
import { useLoader } from '../lib/useLoader';
import { useEvents } from '../lib/events';
import { isVersionUpToDate, normVersion } from '../lib/version';
import { clientDeployLabel, describeSkipReason, skipClientLabel } from '../lib/clientDeploy';

export function Clients() {
  const toast = useToast();
  const { version } = useEvents();
  const latest = version?.latest_client_version?.trim() ?? '';
  const { data, loading, error, reload, setData } = useLoader(api.clients, '加载客户端失败', 5000);
  const clients = data?.clients ?? [];
  const onlineClients = clients.filter((c) => c.online);
  const allOnlineLatest =
    !!latest && onlineClients.length > 0 && onlineClients.every((c) => isVersionUpToDate(c.version, latest));

  const [createOpen, setCreateOpen] = useState(false);
  const [name, setName] = useState('');
  const [creating, setCreating] = useState(false);
  const [formError, setFormError] = useState('');
  const [issued, setIssued] = useState<{ client: Client; token: string } | null>(null);
  const [connect, setConnect] = useState({ server: `${window.location.hostname}:5000` });

  const [pendingDelete, setPendingDelete] = useState<Client | null>(null);
  const [deleting, setDeleting] = useState(false);

  // 服务端下发配置（每客户端覆盖）：pool_target / pool_max / direct
  const [editing, setEditing] = useState<Client | null>(null);
  const [cfgTarget, setCfgTarget] = useState('');
  const [cfgMax, setCfgMax] = useState('');
  const [cfgDirect, setCfgDirect] = useState<'auto' | 'on' | 'off'>('auto');
  const [cfgSaving, setCfgSaving] = useState(false);
  const [cfgError, setCfgError] = useState('');

  // 客户端更新：单行请求中 / 全部更新中
  const [rowBusy, setRowBusy] = useState<string | null>(null);
  const [allUpdating, setAllUpdating] = useState(false);

  // 有更新请求在流转时临时加快刷新，及时呈现 requested → updating → updated
  const hasActiveUpdate = clients.some((c) => c.update && (c.update.state === 'requested' || c.update.state === 'updating'));
  useEffect(() => {
    if (!hasActiveUpdate) return;
    const timer = window.setInterval(() => void reload(true), 700);
    return () => window.clearInterval(timer);
  }, [hasActiveUpdate, reload]);

  const applyRequested = (ids: string[], version: string) => {
    if (ids.length === 0) return;
    const t = Math.floor(Date.now() / 1000);
    setData((prev) =>
      prev
        ? {
            ...prev,
            clients: prev.clients.map((c) =>
              ids.includes(c.id)
                ? {
                    ...c,
                    update: {
                      state: 'requested' as const,
                      target_version: version,
                      error: '',
                      requested_at: t,
                      updated_at: c.update?.updated_at ?? 0,
                    },
                  }
                : c,
            ),
          }
        : prev,
    );
  };

  const runClientUpdate = async (c: Client) => {
    if (rowBusy) return;
    if (c.deploy === 'container') {
      toast.push('容器部署：请更新镜像并重建容器', 'info');
      return;
    }
    setRowBusy(c.id);
    try {
      const res = await api.updateClient(c.id);
      if (res.requested > 0) {
        applyRequested([c.id], res.version);
        toast.success(`已向 ${c.name} 请求更新${res.version ? ` → ${res.version}` : ''}`);
      } else if (res.skipped.length > 0) {
        toast.push(res.skipped.map((s) => `${skipClientLabel(s)}：${describeSkipReason(s)}`).join('；'), 'info');
      } else {
        toast.push('没有可执行的更新', 'info');
      }
      void reload(true);
    } catch (e) {
      toast.error(e instanceof ApiError ? e.message : '请求更新失败，请稍后再试');
    } finally {
      setRowBusy(null);
    }
  };

  const runUpdateAll = async () => {
    if (allUpdating) return;
    setAllUpdating(true);
    try {
      const res = await api.updateAllClients();
      const skippedText = res.skipped
        .map((s) => `${skipClientLabel(s)}（${describeSkipReason(s)}）`)
        .join('、');
      const msg = `已请求更新 ${res.requested} 个客户端${
        res.skipped.length ? `；跳过 ${res.skipped.length} 个：${skippedText}` : ''
      }${res.version ? ` · ${res.version}` : ''}`;
      if (res.requested > 0) toast.success(msg);
      else toast.push(msg, 'info');
      const skippedIds = new Set(res.skipped.map((s) => s.id));
      applyRequested(
        clients.filter((c) => c.online && !skippedIds.has(c.id)).map((c) => c.id),
        res.version,
      );
      void reload(true);
    } catch (e) {
      toast.error(e instanceof ApiError ? e.message : '批量更新请求失败，请稍后再试');
    } finally {
      setAllUpdating(false);
    }
  };

  const openConfig = (c: Client) => {
    setEditing(c);
    setCfgTarget(c.pool_target == null ? '' : String(c.pool_target));
    setCfgMax(c.pool_max == null ? '' : String(c.pool_max));
    setCfgDirect(c.direct == null ? 'auto' : c.direct ? 'on' : 'off');
    setCfgError('');
  };

  const submitConfig = async () => {
    if (!editing) return;
    const t = cfgTarget.trim();
    const m = cfgMax.trim();
    if ((t && !/^\d+$/.test(t)) || (m && !/^\d+$/.test(m))) {
      setCfgError('连接池必须是正整数，留空表示继承全局');
      return;
    }
    setCfgSaving(true);
    setCfgError('');
    try {
      await api.updateClientConfig(editing.id, {
        pool_target: t ? Number(t) : null,
        pool_max: m ? Number(m) : null,
        direct: cfgDirect === 'auto' ? null : cfgDirect === 'on',
      });
      toast.success(`已下发配置到 ${editing.name}`);
      setEditing(null);
      void reload(true);
    } catch (e) {
      setCfgError(e instanceof ApiError ? e.message : '保存失败');
    } finally {
      setCfgSaving(false);
    }
  };

  const openCreate = () => {
    setName('');
    setFormError('');
    setIssued(null);
    setCreateOpen(true);
  };

  const submitCreate = async () => {
    const trimmed = name.trim();
    if (!trimmed) {
      setFormError('请输入客户端名称');
      return;
    }
    setCreating(true);
    setFormError('');
    try {
      const res = await api.createClient(trimmed);
      setIssued(res);
      toast.success(`客户端 ${res.client.name} 已创建`);
      void reload(true);
      // 尽量用真实设置拼出可直接复制的 client.toml
      try {
        const { settings } = await api.settings();
        const first = settings.tunnel_listen?.[0] ?? `${window.location.hostname}:5000`;
        const [host, port] = first.split(':');
        const serverHost = !host || host === '0.0.0.0' || host === '::' ? window.location.hostname : host;
        setConnect({ server: `${serverHost}:${port || '5000'}` });
      } catch {
        /* 设置读不到就用默认值 */
      }
    } catch (e) {
      setFormError(e instanceof ApiError ? e.message : '创建失败');
    } finally {
      setCreating(false);
    }
  };

  const confirmDelete = async () => {
    if (!pendingDelete) return;
    setDeleting(true);
    try {
      await api.deleteClient(pendingDelete.id);
      toast.success(`已删除客户端 ${pendingDelete.name}`);
      setPendingDelete(null);
      void reload(true);
    } catch (e) {
      toast.error(e instanceof ApiError ? e.message : '删除失败');
    } finally {
      setDeleting(false);
    }
  };

  const columns: Column<Client>[] = [
    {
      key: 'name',
      title: '客户端',
      render: (c) => {
        const deploy = clientDeployLabel(c);
        return (
          <div className="cell-stack">
            <span style={{ color: 'var(--text)', fontWeight: 550 }}>{c.name}</span>
            <span className="cell-sub client-sub-line">
              <span className="mono">{c.id}</span>
              {deploy && <span className={`pill client-deploy${c.deploy ? ` ${c.deploy}` : ''}`}>{deploy}</span>}
            </span>
          </div>
        );
      },
    },
    {
      key: 'online',
      title: '状态',
      width: 92,
      render: (c) => (
        <span className="inline" style={{ fontSize: 12.5 }}>
          <StatusDot state={c.online ? 'on' : 'off'} />
          {c.online ? '在线' : '离线'}
        </span>
      ),
    },
    {
      key: 'remote_addr',
      title: 'remote_addr',
      render: (c) => <span className="mono">{c.remote_addr || '—'}</span>,
    },
    {
      key: 'conns',
      title: '连接（空闲/总数）',
      align: 'center',
      width: 220,
      render: (c) => {
        const idle = c.idle_conns ?? 0;
        return (
          <div className="cell-stack">
            <span className="num" title={`空闲 ${idle} / 总 ${c.work_conns}`}>
              <span style={{ color: idle > 0 ? 'var(--ok)' : 'var(--text-faint)' }}>{idle}</span>
              <span style={{ color: 'var(--text-faint)' }}> / {c.work_conns}</span>
            </span>
            <span
              className="cell-sub mono"
              title={`借出命中 ${c.borrow_hits} · 等待 ${c.borrow_waits} · 超时 ${c.borrow_timeouts} · 平均 ${c.wait_ms_avg}ms · 就绪 ${c.ready_conns} · 复用 ${c.reuse_conns}`}
            >
              借出命中 {formatNumber(c.borrow_hits)} · 等待 {formatNumber(c.borrow_waits)} · 最长{' '}
              {formatNumber(c.wait_ms_max)}ms
            </span>
          </div>
        );
      },
    },
    {
      key: 'pool',
      title: '连接池（下发）',
      width: 140,
      render: (c) => {
        const custom = c.pool_target != null || c.pool_max != null || c.direct != null;
        const parts = [c.pool_target ?? '—', c.pool_max ?? '—'].join(' / ');
        return (
          <div className="cell-stack">
            <span className="mono">{parts}</span>
            <span className="cell-sub">
              {custom ? '自定义 · 服务端下发' : '继承全局'}
              {c.direct == null ? '' : c.direct ? ' · 强制直连' : ' · 禁用直连'}
            </span>
          </div>
        );
      },
    },
    {
      key: 'version',
      title: '版本',
      width: 156,
      render: (c) => {
        const u = c.update;
        const active = u?.state === 'requested' || u?.state === 'updating';
        const upToDate = !active && isVersionUpToDate(c.version, latest);
        const pill = upToDate
          ? { tone: '', label: '已是最新', title: `v${normVersion(latest)}` }
          : !u || u.state === 'idle'
            ? null
            : u.state === 'requested'
              ? { tone: 'pill--accent', label: `已请求${u.target_version ? ` → ${u.target_version}` : ''}`, title: undefined }
              : u.state === 'updating'
                ? { tone: 'pill--warn', label: '重启自检中', title: u.target_version ? `目标版本 ${u.target_version}` : undefined }
                : u.state === 'updated'
                  ? { tone: 'pill--ok', label: `已更新${u.target_version ? ` ${u.target_version}` : ''}`, title: undefined }
                  : { tone: 'pill--err', label: '更新失败', title: u.error || undefined };
        const updating = u?.state === 'updating';
        const failed = u?.state === 'failed';
        const failReason = failed ? (u?.error?.trim() || '客户端未上报失败原因') : '';
        return (
          <div className="cell-stack client-version-cell">
            <span className="mono">{c.version || '—'}</span>
            {pill && (
              <span className={`pill client-update-pill ${pill.tone}`.trim()} title={failed ? failReason : pill.title}>
                {active && <span className="spinner" style={{ width: 9, height: 9, borderWidth: 1.5 }} />}
                {pill.label}
              </span>
            )}
            {updating && (
              <span className="cell-sub client-update-stage">安装完成，正在重启并自检…（结果会在重启后显示）</span>
            )}
            {failed && (
              <span className="cell-sub client-update-error" title={failReason}>
                上次更新失败：
                <span className="client-update-reason">{failReason}</span>
              </span>
            )}
          </div>
        );
      },
    },
    {
      key: 'connected_at',
      title: '连接时间',
      render: (c) =>
        c.connected_at ? (
          <div className="cell-stack">
            <span className="mono">{formatDate(c.connected_at)}</span>
            <span className="cell-sub">已连接 {formatDuration(Date.now() / 1000 - c.connected_at)}</span>
          </div>
        ) : (
          <span style={{ color: 'var(--text-faint)' }}>未连接</span>
        ),
    },
    {
      key: 'actions',
      title: '',
      align: 'right',
      width: 164,
      render: (c) => {
        const u = c.update;
        const active = u?.state === 'requested' || u?.state === 'updating';
        const failed = u?.state === 'failed';
        const container = c.deploy === 'container';
        const busy = active || rowBusy === c.id;
        const showUpdate = container || (!active && !isVersionUpToDate(c.version, latest));
        return (
          <div className="row-actions client-row-actions">
            {showUpdate && (
              <button
                type="button"
                className="btn btn-ghost btn-sm client-update-btn"
                disabled={busy || container}
                title={
                  container
                    ? '容器部署：请更新镜像并重建容器'
                    : failed
                      ? u?.error || '上次更新失败，点击重试'
                      : '向该客户端下发更新'
                }
                onClick={() => void runClientUpdate(c)}
              >
                <RefreshCw size={12} className={busy ? 'ver-spin' : undefined} />
                更新
              </button>
            )}
            <button type="button" className="btn btn-icon" title="客户端配置（服务端下发）" onClick={() => openConfig(c)}>
              <Settings2 size={15} />
            </button>
            <button type="button" className="btn btn-icon danger" title="删除客户端" onClick={() => setPendingDelete(c)}>
              <Trash2 size={15} />
            </button>
          </div>
        );
      },
    },
  ];

  return (
    <>
      <PageHeader
        title="客户端"
        desc={`共 ${clients.length} 个 · 在线 ${clients.filter((c) => c.online).length} 个 · 更新到 ${latest || '未知版本'}`}
        actions={
          <>
            <RefreshButton onClick={() => void reload()} loading={loading} />
            <button
              type="button"
              className="btn btn-ghost btn-sm client-update-all"
              onClick={() => void runUpdateAll()}
              disabled={allUpdating || clients.length === 0 || allOnlineLatest}
              title={allOnlineLatest ? `所有在线客户端都已是最新（v${normVersion(latest)}）` : '向所有在线客户端下发更新'}
            >
              {allUpdating ? <span className="spinner" style={{ width: 12, height: 12, borderWidth: 1.5 }} /> : <RefreshCw size={14} />}
              全部更新
            </button>
            <button type="button" className="btn btn-primary btn-sm" onClick={openCreate}>
              <Plus size={15} />
              新建客户端
            </button>
          </>
        }
      />
      <Card flush>
        {error && (
          <div className="banner-embed">
            <ErrorBanner message={error} onRetry={() => void reload()} retrying={loading} />
          </div>
        )}
        <Table
          columns={columns}
          rows={clients}
          rowKey={(c) => c.id}
          loading={loading}
          hideEmpty={!!error}
          emptyText="暂无客户端 — 点击右上角「新建客户端」生成一次性接入 token"
        />
      </Card>

      <Modal
        open={createOpen}
        title={issued ? '客户端已创建' : '新建客户端'}
        subtitle={issued ? '请立即保存接入 token，它只会显示这一次' : '客户端名用于区分接入端，例如 home / office-nas'}
        onClose={() => setCreateOpen(false)}
        width={issued ? 620 : 460}
        footer={
          issued ? (
            <button type="button" className="btn btn-primary" onClick={() => setCreateOpen(false)}>
              我已保存
            </button>
          ) : (
            <>
              <button type="button" className="btn btn-ghost" onClick={() => setCreateOpen(false)} disabled={creating}>
                取消
              </button>
              <button type="button" className="btn btn-primary" onClick={() => void submitCreate()} disabled={creating}>
                {creating && <span className="spinner" />}
                创建
              </button>
            </>
          )
        }
      >
        {issued ? (
          <div className="form-stack">
            <div className="token-box">
              <div style={{ fontSize: 12.5, color: 'var(--text-dim)' }}>
                客户端 <b className="mono">{issued.client.name}</b>（id: <span className="mono">{issued.client.id}</span>）
              </div>
              <CodeBlock title="一次性接入 token（只显示这一次）" code={issued.token} copiedText="token 已复制" />
              <div className="hint">关闭后无法再次查看该 token；若丢失请删除该客户端后重新创建。</div>
            </div>

            <CodeBlock
              title="client.toml（可直接保存使用）"
              code={`server    = "${connect.server}"\nclient_id = "${issued.client.id}"\ntoken     = "${issued.token}"`}
              copiedText="client.toml 已复制"
            />

            <CodeBlock
              title="启动客户端"
              code={`pierce-client --config client.toml`}
              copiedText="启动命令已复制"
            />
          </div>
        ) : (
          <div className="form-stack">
            <div className="field">
              <label htmlFor="client-name">客户端名称</label>
              <input
                id="client-name"
                className="input"
                value={name}
                onChange={(e) => setName(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter') void submitCreate();
                }}
                placeholder="例如 home"
              />
              <span className="hint">名称即客户端 id，创建后用于隧道绑定。</span>
            </div>
            {formError && <div className="error-text">{formError}</div>}
          </div>
        )}
      </Modal>

      <Modal
        open={!!editing}
        title={`客户端配置${editing ? ` · ${editing.name}` : ''}`}
        subtitle="保存后通过控制连接下发给客户端并热生效，自动写回客户端本地配置文件；留空 = 继承全局设置"
        onClose={() => setEditing(null)}
        width={520}
        footer={
          <>
            <button type="button" className="btn btn-ghost" onClick={() => setEditing(null)} disabled={cfgSaving}>
              取消
            </button>
            <button type="button" className="btn btn-primary" onClick={() => void submitConfig()} disabled={cfgSaving}>
              {cfgSaving && <span className="spinner" />}
              保存并下发
            </button>
          </>
        }
      >
        <div className="form-stack">
          <div className="field">
            <label htmlFor="cfg-target">空闲连接池 pool_target</label>
            <input
              id="cfg-target"
              className="input mono"
              inputMode="numeric"
              value={cfgTarget}
              onChange={(e) => setCfgTarget(e.target.value.replace(/[^\d]/g, '').slice(0, 5))}
              placeholder="留空 = 继承全局"
            />
            <span className="hint">客户端预建的空闲 work 连接数（1–1024）</span>
          </div>
          <div className="field">
            <label htmlFor="cfg-max">连接池上限 pool_max</label>
            <input
              id="cfg-max"
              className="input mono"
              inputMode="numeric"
              value={cfgMax}
              onChange={(e) => setCfgMax(e.target.value.replace(/[^\d]/g, '').slice(0, 5))}
              placeholder="留空 = 继承全局"
            />
            <span className="hint">该客户端 work 连接总数上限（1–4096，需 ≥ pool_target）</span>
          </div>
          <div className="field">
            <label htmlFor="cfg-direct">绑定直连 direct</label>
            <select id="cfg-direct" className="input" value={cfgDirect} onChange={(e) => setCfgDirect(e.target.value as 'auto' | 'on' | 'off')}>
              <option value="auto">自动（单隧道时启用绑定直连）</option>
              <option value="on">强制开启</option>
              <option value="off">强制关闭</option>
            </select>
            <span className="hint">隧道本身在「隧道」页管理，同样由服务端下发</span>
          </div>
          {cfgError && <div className="error-text">{cfgError}</div>}
        </div>
      </Modal>

      <ConfirmDialog
        open={!!pendingDelete}
        title="删除客户端"
        message={
          <>
            确认删除客户端 <b className="mono">{pendingDelete?.name}</b>？该客户端的接入 token 将立即失效，关联隧道也会失去接入能力。
          </>
        }
        busy={deleting}
        onConfirm={() => void confirmDelete()}
        onCancel={() => setPendingDelete(null)}
      />
    </>
  );
}
