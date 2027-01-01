import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Pencil, Plus, Trash2 } from 'lucide-react';
import { Card } from '../components/Card';
import { PageHeader } from '../components/PageHeader';
import { Table } from '../components/Table';
import type { Column } from '../components/Table';
import { ConfirmDialog } from '../components/Modal';
import { ErrorBanner, RefreshButton } from '../components/State';
import { StatusDot } from '../components/StatusDot';
import { Switch } from '../components/Switch';
import { useToast } from '../components/Toast';
import { TunnelDrawer } from '../components/TunnelDrawer';
import { api } from '../lib/api';
import { ApiError } from '../lib/errors';
import type { Tunnel, TunnelInput, TunnelMode } from '../lib/types';
import { formatBytes, formatNumber } from '../lib/format';
import { useLoader } from '../lib/useLoader';
import { useEvents } from '../lib/events';

const MODE_HINT: Record<TunnelMode, string> = {
  port: '端口直达：Server 端不看也不改内容，原样转发',
  tcp: 'Server 端只看域名（SNI）决定转给谁，内容不解密，证书在内网',
  https: 'Server 端用托管证书解开 HTTPS，再以明文转给内网 HTTP 服务（默认）',
  http: 'Server 端解开 HTTPS 并读懂 HTTP：可按路径分流、给内网带真实客户端 IP（X-Forwarded-For）、支持 HTTP/2',
};

function toInput(t: Tunnel, patch: Partial<TunnelInput> = {}): TunnelInput {
  return {
    name: t.name,
    client_id: t.client_id,
    mode: t.mode,
    proto: t.proto ?? 'tcp',
    bind_port: t.bind_port ?? null,
    bind_addr: t.bind_addr ?? '',
    domains: t.domains ?? [],
    path_prefix: t.path_prefix ?? '',
    local: t.local,
    enabled: t.enabled,
    ...patch,
  };
}

const POLL_MS = 4500;
/** 刚保存/切换的行在这段时间内优先保留本地值，避免被旧轮询快照冲掉 */
const RECENT_MS = 15000;

export function Tunnels() {
  const toast = useToast();
  const { overview } = useEvents();
  const portErrors = overview?.server.apply?.port_errors ?? {};
  const tunnelsRef = useRef<Tunnel[]>([]);
  const recentRef = useRef<Map<string, number>>(new Map());

  const loadAll = useCallback(async () => {
    const [t, c] = await Promise.all([api.tunnels(), api.clients()]);
    const nowMs = Date.now();
    const local = tunnelsRef.current;
    const remoteIds = new Set(t.tunnels.map((x) => x.id));
    const merged = t.tunnels.map((remote) => {
      const localRow = local.find((x) => x.id === remote.id);
      const savedAt = recentRef.current.get(remote.id) ?? 0;
      // 本地刚保存的行（updated_at 不旧于远端）保留配置字段，统计用远端补齐
      if (localRow && nowMs - savedAt < RECENT_MS && localRow.updated_at >= remote.updated_at) {
        return { ...localRow, stats: remote.stats ?? localRow.stats };
      }
      return remote;
    });
    for (const localRow of local) {
      const savedAt = recentRef.current.get(localRow.id) ?? 0;
      if (!remoteIds.has(localRow.id) && nowMs - savedAt < RECENT_MS) merged.push(localRow);
    }
    return { tunnels: merged, clients: c.clients };
  }, []);
  const { data, loading, error, reload, setData } = useLoader(loadAll, '加载隧道失败', POLL_MS);
  const tunnels = data?.tunnels ?? [];
  const clients = data?.clients ?? [];

  useEffect(() => {
    tunnelsRef.current = tunnels;
  }, [tunnels]);

  const [busyId, setBusyId] = useState<string | null>(null);
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [editing, setEditing] = useState<Tunnel | null>(null);
  const [pendingDelete, setPendingDelete] = useState<Tunnel | null>(null);
  const [deleting, setDeleting] = useState(false);

  const clientName = useMemo(() => {
    const map = new Map<string, string>();
    for (const c of clients) map.set(c.id, c.name);
    return map;
  }, [clients]);

  const patchTunnels = useCallback(
    (updater: (list: Tunnel[]) => Tunnel[]) => {
      setData((prev) => {
        if (!prev) return prev;
        const next = updater(prev.tunnels);
        tunnelsRef.current = next;
        return { ...prev, tunnels: next };
      });
    },
    [setData],
  );

  const openCreate = () => {
    setEditing(null);
    setDrawerOpen(true);
  };

  const openEdit = (t: Tunnel) => {
    setEditing(t);
    setDrawerOpen(true);
  };

  const handleSaved = (tunnel: Tunnel, created: boolean) => {
    recentRef.current.set(tunnel.id, Date.now());
    patchTunnels((list) => (created ? [...list, tunnel] : list.map((t) => (t.id === tunnel.id ? tunnel : t))));
  };

  const toggleEnabled = async (t: Tunnel, next: boolean) => {
    setBusyId(t.id);
    recentRef.current.set(t.id, Date.now());
    patchTunnels((list) => list.map((x) => (x.id === t.id ? { ...x, enabled: next } : x)));
    try {
      const updated = await api.updateTunnel(t.id, toInput(t, { enabled: next }));
      recentRef.current.set(t.id, Date.now());
      patchTunnels((list) => list.map((x) => (x.id === t.id ? updated : x)));
      toast.success(`隧道 ${t.name} 已${next ? '启用' : '停用'}`);
    } catch (e) {
      recentRef.current.delete(t.id);
      patchTunnels((list) => list.map((x) => (x.id === t.id ? { ...x, enabled: t.enabled } : x)));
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
      recentRef.current.delete(pendingDelete.id);
      patchTunnels((list) => list.filter((t) => t.id !== pendingDelete.id));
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
      width: 62,
      render: (t) => (
        <Switch
          checked={t.enabled}
          disabled={busyId === t.id}
          label={`切换 ${t.name} 启用状态`}
          onChange={(next) => void toggleEnabled(t, next)}
        />
      ),
    },
    {
      key: 'name',
      title: '名称',
      render: (t) => <span style={{ color: 'var(--text)', fontWeight: 550 }}>{t.name}</span>,
    },
    {
      key: 'mode',
      title: '模式',
      width: 82,
      render: (t) => (
        <span
          className={`badge-mode ${t.mode}`}
          title={t.mode === 'port' && t.proto === 'udp' ? `${MODE_HINT[t.mode]} · UDP 中继` : MODE_HINT[t.mode]}
        >
          {t.mode === 'port' && t.proto === 'udp' ? 'port·udp' : t.mode}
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
              端口 {t.proto === 'udp' ? 'UDP ' : ''}
              {pub} → {t.local}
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
      width: 88,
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
      title: '状态',
      width: 188,
      render: (t) => {
        const err = t.stats?.error?.trim();
        const portErr = t.mode === 'port' ? (portErrors[t.name] ?? '').trim() : '';
        const online = !!t.stats?.online && t.enabled;
        const hasErr = !!(err || portErr);
        const dotState = hasErr ? 'err' : online ? 'on' : t.enabled ? 'warn' : 'off';
        const label = portErr
          ? online
            ? '在线 · 端口异常'
            : '端口绑定失败'
          : err
            ? err.split(':')[0].trim()
            : online
              ? '在线'
              : t.enabled
                ? '离线'
                : '停用';
        return (
          <div className="cell-stack tunnel-status-cell">
            <span className="inline" style={{ fontSize: 12.5 }} title={portErr || err || undefined}>
              <StatusDot state={dotState} />
              <span style={hasErr ? { color: '#fca5a5' } : undefined}>{label}</span>
            </span>
            {portErr && (
              <span className="pill pill--err tunnel-port-err" title={portErr}>
                {portErr}
              </span>
            )}
          </div>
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
          <span className="cell-sub c5-line mono">
            复用 {formatNumber(t.stats?.reuse_hits ?? 0)}/{formatNumber(t.stats?.reuse_misses ?? 0)} · splice{' '}
            {formatNumber(t.stats?.splice_conns ?? 0)} · copy {formatNumber(t.stats?.copy_conns ?? 0)}
          </span>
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

  const onlineCount = tunnels.filter((t) => t.stats?.online && t.enabled).length;

  return (
    <>
      <PageHeader
        title="隧道"
        desc={`共 ${tunnels.length} 条 · 启用 ${tunnels.filter((t) => t.enabled).length} 条 · 在线 ${onlineCount} 条，状态每 4.5 秒自动刷新`}
        actions={
          <>
            <RefreshButton onClick={() => void reload()} loading={loading} />
            <button type="button" className="btn btn-primary btn-sm" onClick={openCreate}>
              <Plus size={15} />
              新建隧道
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
          rows={tunnels}
          rowKey={(t) => t.id}
          loading={loading}
          hideEmpty={!!error}
          emptyText="暂无隧道 — 点击右上角「新建隧道」把公网流量转发到内网服务"
        />
      </Card>

      <TunnelDrawer
        open={drawerOpen}
        editing={editing}
        clients={clients}
        tunnels={tunnels}
        onClose={() => setDrawerOpen(false)}
        onSaved={handleSaved}
      />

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
