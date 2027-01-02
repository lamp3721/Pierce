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
import type { PortTunnel, Settings, SiteTunnel, Tunnel, TunnelInput } from '../lib/types';
import { listenPorts, portTokens } from '../lib/entryPorts';
import { formatBytes, formatNumber } from '../lib/format';
import { useLoader } from '../lib/useLoader';
import { useEvents } from '../lib/events';

const KIND_HINT = {
  site: '站点：同一域名管 80 / 443 两个入口，一条记录就够',
  port: '端口映射：独占一个端口，原样转发',
};

function toInput(t: Tunnel): TunnelInput {
  if (t.kind === 'site') {
    return {
      kind: 'site',
      name: t.name,
      client_id: t.client_id,
      domains: [...t.domains],
      ...(t.http ? { http: { ...t.http, paths: t.http.paths?.map((p) => ({ ...p })) } } : {}),
      ...(t.https ? { https: { ...t.https } } : {}),
      enabled: t.enabled,
    };
  }
  return {
    kind: 'port',
    name: t.name,
    client_id: t.client_id,
    bind_port: t.bind_port,
    bind_addr: t.bind_addr ?? '',
    proto: t.proto,
    upstream: t.upstream,
    enabled: t.enabled,
  };
}

function portLine(t: PortTunnel) {
  const pub = t.bind_addr ? `${t.bind_addr}:${t.bind_port}` : `:${t.bind_port}`;
  return `${pub}/${t.proto} → ${t.upstream}`;
}

function siteLines(t: SiteTunnel, httpGroupPorts: number[], httpsGroupPorts: number[]) {
  const lines: { key: string; text: string; title?: string }[] = [];
  if (t.http) {
    const paths = t.http.paths ?? [];
    const ports = portTokens(t.http.ports, httpGroupPorts, '全部明文入口');
    lines.push({
      key: 'http',
      text: `${ports}${t.http.backend === 'tls' ? '（TLS 出站）' : ''} → ${t.http.upstream}${
        paths.length ? ` · ${paths.length} 条路径` : ''
      }`,
      title: paths.length ? paths.map((p) => `${p.prefix} → ${p.upstream}`).join('\n') : undefined,
    });
  }
  if (t.https) {
    const ports = portTokens(t.https.ports, httpsGroupPorts, '全部 TLS 入口');
    lines.push({
      key: 'https',
      text: `${ports} ${t.https.backend === 'tls' ? '透传' : '终止'} → ${t.https.upstream}`,
    });
  }
  return lines;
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
    const [t, c, st] = await Promise.all([
      api.tunnels(),
      api.clients(),
      api.settings().catch(() => null),
    ]);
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
    return { tunnels: merged, clients: c.clients, settings: st?.settings ?? null };
  }, []);
  const { data, loading, error, reload, setData } = useLoader(loadAll, '加载隧道失败', POLL_MS);
  const tunnels = data?.tunnels ?? [];
  const clients = data?.clients ?? [];
  const settings: Settings | null = data?.settings ?? null;
  const httpGroupPorts = listenPorts(settings?.public_http_listen);
  const httpsGroupPorts = listenPorts(settings?.public_https_listen);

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
      const updated = await api.updateTunnel(t.id, toInput({ ...t, enabled: next } as Tunnel));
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
        <Switch checked={t.enabled} disabled={busyId === t.id} label={`切换 ${t.name} 启用状态`} onChange={(next) => void toggleEnabled(t, next)} />
      ),
    },
    {
      key: 'name',
      title: '名称',
      render: (t) => <span style={{ color: 'var(--text)', fontWeight: 550 }}>{t.name}</span>,
    },
    {
      key: 'kind',
      title: '形态',
      width: 76,
      render: (t) => (
        <span className={`badge-mode ${t.kind}`} title={KIND_HINT[t.kind]}>
          {t.kind}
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
        const lines = siteLines(t, httpGroupPorts, httpsGroupPorts);
        return (
          <div className="cell-stack site-entry-cell">
            <div className="chips-inline">
              {t.domains.map((d) => (
                <span className="chip" key={d}>
                  {d}
                </span>
              ))}
            </div>
            {lines.map((line) => (
              <span className="cell-sub mono site-side-line" key={line.key} title={line.title}>
                {line.text}
              </span>
            ))}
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
          (t.kind === 'port' ? portErrors[t.name] : portErrors[t.name] || portErrors[`${t.name}#https`])?.trim() ?? '';
        const online = !!t.stats?.online && t.enabled;
        const hasErr = !!(err || portErr);
        const dotState = hasErr ? 'err' : online ? 'on' : t.enabled ? 'warn' : 'off';
        const label = portErr
          ? online
            ? '在线 · 入口异常'
            : '入口绑定失败'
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
          </span>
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
        desc={`一条站点管明文 / TLS 两个入口，一条端口映射管一个独占端口 · 共 ${tunnels.length} 条 · 启用 ${tunnels.filter((t) => t.enabled).length} 条 · 在线 ${onlineCount} 条，状态每 4.5 秒自动刷新`}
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
        settings={settings}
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
              : '对应域名的 80 / 443 入口将立即停止转发。'}
          </>
        }
        busy={deleting}
        onConfirm={() => void confirmDelete()}
        onCancel={() => setPendingDelete(null)}
      />
    </>
  );
}
