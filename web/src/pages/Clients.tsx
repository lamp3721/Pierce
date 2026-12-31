import { useState } from 'react';
import { Plus, Trash2 } from 'lucide-react';
import { Card } from '../components/Card';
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
import { formatDate, formatDuration } from '../lib/format';
import { useLoader } from '../lib/useLoader';

export function Clients() {
  const toast = useToast();
  const { data, loading, error, reload } = useLoader(api.clients, '加载客户端失败', 5000);
  const clients = data?.clients ?? [];

  const [createOpen, setCreateOpen] = useState(false);
  const [name, setName] = useState('');
  const [creating, setCreating] = useState(false);
  const [formError, setFormError] = useState('');
  const [issued, setIssued] = useState<{ client: Client; token: string } | null>(null);
  const [connect, setConnect] = useState({ server: `${window.location.hostname}:7000`, pool: 32 });

  const [pendingDelete, setPendingDelete] = useState<Client | null>(null);
  const [deleting, setDeleting] = useState(false);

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
        const [host, port] = settings.tunnel_listen.split(':');
        const serverHost = !host || host === '0.0.0.0' || host === '::' ? window.location.hostname : host;
        setConnect({ server: `${serverHost}:${port || '7000'}`, pool: settings.pool_target });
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
      render: (c) => (
        <div className="cell-stack">
          <span style={{ color: 'var(--text)', fontWeight: 550 }}>{c.name}</span>
          <span className="cell-sub mono">{c.id}</span>
        </div>
      ),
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
      width: 150,
      render: (c) => {
        const idle = c.idle_conns ?? 0;
        return (
          <span className="num" title={`空闲 ${idle} / 总 ${c.work_conns}`}>
            <span style={{ color: idle > 0 ? 'var(--ok)' : 'var(--text-faint)' }}>{idle}</span>
            <span style={{ color: 'var(--text-faint)' }}> / {c.work_conns}</span>
          </span>
        );
      },
    },
    {
      key: 'version',
      title: '版本',
      width: 92,
      render: (c) => <span className="mono">{c.version || '—'}</span>,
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
      width: 64,
      render: (c) => (
        <div className="row-actions">
          <button type="button" className="btn btn-icon danger" title="删除客户端" onClick={() => setPendingDelete(c)}>
            <Trash2 size={15} />
          </button>
        </div>
      ),
    },
  ];

  return (
    <>
      <Card
        title="客户端"
        subtitle={`共 ${clients.length} 个 · 在线 ${clients.filter((c) => c.online).length} 个`}
        flush
        actions={
          <>
            <RefreshButton onClick={() => void reload()} loading={loading} />
            <button type="button" className="btn btn-primary btn-sm" onClick={openCreate}>
              <Plus size={15} />
              新建客户端
            </button>
          </>
        }
      >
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
              code={`server    = "${connect.server}"\nclient_id = "${issued.client.id}"\ntoken     = "${issued.token}"\npool      = ${connect.pool}`}
              copiedText="client.toml 已复制"
            />

            <CodeBlock
              title="启动客户端"
              code={`pierce-core client --config client.toml`}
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
