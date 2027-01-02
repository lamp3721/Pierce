import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Pencil, Plus, Trash2 } from 'lucide-react';
import { Card } from '../components/Card';
import { PageHeader } from '../components/PageHeader';
import { Table } from '../components/Table';
import type { Column } from '../components/Table';
import { ConfirmDialog } from '../components/Modal';
import { ErrorBanner, RefreshButton } from '../components/State';
import { StatusDot } from '../components/StatusDot';
import { useToast } from '../components/Toast';
import { TunnelDrawer } from '../components/TunnelDrawer';
import { api } from '../lib/api';
import { ApiError } from '../lib/errors';
import type { DomainTunnel, PortTunnel, Tunnel } from '../lib/types';
import { formatBytes, formatNumber } from '../lib/format';
import { useLoader } from '../lib/useLoader';
import { useEvents } from '../lib/events';

const KIND_HINT = {
  domain: '域名路由：按域名把请求送到内网；TLS 按 SNI 直通、不解密',
  port: '端口直连：独占一个端口，原样转发',
};

function portLine(t: PortTunnel) {
  const pub = t.bind_addr ? `${t.bind_addr}:${t.bind_port}` : `:${t.bind_port}`;
  return `${pub}/${t.proto} → ${t.upstream}`;
}

function domainLine(t: DomainTunnel) {
  return `→ ${t.upstream}`;
}

const POLL_MS = 4500;
/** 刚保存/切换的行在这段时间内优先保留本地值，避免被旧轮询快照冲掉 */
const RECENT_MS = 15000;

export function Tunnels() {
  const toast = useToast();
  const { overview } = useEvents();
  const portErrors = overview?.server.apply?.port_errors ?? {};
  const relay = overview?.server.relay;
  const spliceHint = relay
    ? [
        relay.splice_enabled
          ? '当前已启用 splice 零拷贝'
          : `内核 pipe 只有 ${Math.max(1, Math.round(relay.pipe_capacity / 1024))} KiB（需要 ≥64 KiB 才会启用 splice；容器常拒绝调大 pipe）→ 当前走用户态 copy`,
        '端口映射 / TLS 直通在大 pipe 下走 splice；域名 L7 走用户态转发',
        ...(relay.splice_mode
          ? [`模式：${relay.splice_mode}${relay.splice_mode === 'force' ? '（已强制）' : ''}`]
          : []),
      ].join('\n')
    : '端口映射 / TLS 直通在大 pipe 下走 splice；域名 L7 走用户态转发';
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
      key: 'name',
      title: '名称',
      render: (t) => <span style={{ color: 'var(--text)', fontWeight: 550 }}>{t.name}</span>,
    },
    {
      key: 'kind',
      title: '类型',
      width: 76,
      render: (t) => (
        <span className={`badge-mode ${t.kind}`} title={KIND_HINT[t.kind]}>
          {t.kind === 'domain' ? '域名' : '端口'}
        </span>
      ),
    },
    {
      key: 'entry',
      title: '入口',
      render: (t) => {
        if (t.kind === 'port') {
          return (
            <span className="mono" style={{ color: 'var(--text-dim)' }}>
              {portLine(t)}
            </span>
          );
        }
        return (
          <div className="cell-stack site-entry-cell">
            <div className="chips-inline">
              {t.domains.map((d) => (
                <span className="chip" key={d}>
                  {d}
                </span>
              ))}
            </div>
            <span className="cell-sub mono site-side-line">{domainLine(t)}</span>
            {t.tls_upstream && (
              <span className="pill pill--ok tunnel-tls-badge" title={`TLS 直通 → ${t.tls_upstream}`}>
                TLS 直通
              </span>
            )}
          </div>
        );
      },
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
        const portErr =
          portErrors[t.name]?.trim() ?? '';
        const online = !!t.stats?.online;
        const hasErr = !!(err || portErr);
        const dotState = hasErr ? 'err' : online ? 'on' : 'warn';
        const starved = t.stats?.starved === true;
        const waitMsMax = t.stats?.wait_ms_max ?? 0;
        const waitTimeouts = t.stats?.wait_timeouts ?? 0;
        const starveTitle = `有请求等待超过 10 秒未拿到连接（最长 ${formatNumber(waitMsMax)} ms，超时 ${formatNumber(waitTimeouts)} 次）——连接池被其它隧道占满或客户端补连接失败`;
        const label = portErr
          ? online
            ? '在线 · 入口异常'
            : '入口绑定失败'
          : err
            ? err.split(':')[0].trim()
            : online
              ? '在线'
              : '离线';
        return (
          <div className="cell-stack tunnel-status-cell">
            <span className="inline tunnel-status-line" style={{ fontSize: 12.5 }} title={portErr || err || undefined}>
              <StatusDot state={dotState} />
              <span style={hasErr ? { color: '#fca5a5' } : undefined}>{label}</span>
              {starved && (
                <span className="pill pill--warn tunnel-starve" title={starveTitle}>
                  饥饿
                </span>
              )}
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
          <span className="cell-sub">
            {formatNumber(t.stats?.requests ?? 0)} 请求
            {(t.stats?.busy ?? 0) > 0 && (
              <span
                className="metric-busy"
                title="达到单隧道并发上限，请求已排队或返回 503"
              >
                {' '}
                · 上游繁忙 {formatNumber(t.stats?.busy ?? 0)}
              </span>
            )}
            {(t.stats?.waiters ?? 0) > 0 && t.stats?.starved !== true && (
              <span
                className="metric-waiters"
                title={`当前 ${formatNumber(t.stats?.waiters ?? 0)} 个请求在等连接`}
              >
                {' '}
                · 等待 {formatNumber(t.stats?.waiters ?? 0)}
              </span>
            )}
          </span>
          <span className="cell-sub c5-line mono splice-metric" title={spliceHint}>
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

  const onlineCount = tunnels.filter((t) => t.stats?.online).length;

  return (
    <>
      <PageHeader
        title="隧道"
        desc={`域名路由按域名把请求送到内网；端口直连独占一个端口原样转发 · 共 ${tunnels.length} 条 · 在线 ${onlineCount} 条，状态每 4.5 秒自动刷新`}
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
            {pendingDelete?.kind === 'port'
              ? `公网端口 ${pendingDelete.bind_port} 的独占监听将立即释放。`
              : '对应域名的明文路由与 TLS 直通将立即停止。'}
          </>
        }
        busy={deleting}
        onConfirm={() => void confirmDelete()}
        onCancel={() => setPendingDelete(null)}
      />
    </>
  );
}
