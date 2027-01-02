import { Link } from 'react-router-dom';
import { ArrowRight } from 'lucide-react';
import { Card } from '../components/Card';
import { PageHeader } from '../components/PageHeader';
import { LineChart } from '../components/LineChart';
import { Table } from '../components/Table';
import type { Column } from '../components/Table';
import { Onboarding } from '../components/Onboarding';
import { LoadingState } from '../components/State';
import { StatusDot } from '../components/StatusDot';
import { VersionStrip } from '../components/VersionStrip';
import { StatsHistoryCard } from '../components/StatsHistoryCard';
import { useEvents } from '../lib/events';
import type { Tunnel } from '../lib/types';
import { formatBps, formatBytes, formatClock, formatDate, formatDuration, formatNumber } from '../lib/format';

function tunnelMeta(t: Tunnel) {
  const error = t.stats?.error?.trim();
  if (error) return { state: 'err' as const, text: error.split(':')[0].trim(), title: error };
  if (t.stats?.online) return { state: 'on' as const, text: '在线', title: undefined };
  return { state: 'warn' as const, text: '离线', title: undefined };
}

const columns: Column<Tunnel>[] = [
  {
    key: 'name',
    title: '隧道',
    render: (t) => (
      <div className="cell-stack">
        <span style={{ color: 'var(--text)', fontWeight: 550 }}>{t.name}</span>
        <span className="cell-sub mono">
          {t.kind === 'port'
            ? `:${t.bind_port}/${t.proto} → ${t.upstream} · ${t.client_id}`
            : `${t.domains[0] ?? '—'}${t.domains.length > 1 ? ` +${t.domains.length - 1}` : ''} · ${t.client_id}`}
          {(t.stats?.busy ?? 0) > 0 && (
            <span className="metric-busy" title="达到单隧道并发上限，请求已排队或返回 503">
              {' '}
              · 繁忙 {formatNumber(t.stats?.busy ?? 0)}
            </span>
          )}
        </span>
      </div>
    ),
  },
  {
    key: 'kind',
    title: '类型',
    width: 76,
    render: (t) => <span className={`badge-mode ${t.kind}`}>{t.kind === 'domain' ? '域名' : '端口'}</span>,
  },
  {
    key: 'status',
    title: '状态',
    width: 108,
    render: (t) => {
      const m = tunnelMeta(t);
      return (
        <span className="inline" style={{ fontSize: 12.5 }} title={m.title}>
          <StatusDot state={m.state} />
          <span style={m.state === 'err' ? { color: '#fca5a5' } : undefined}>{m.text}</span>
        </span>
      );
    },
  },
  {
    key: 'rx',
    title: '接收',
    align: 'right',
    render: (t) => <span className="num">{formatBytes(t.stats?.rx_bytes ?? 0)}</span>,
  },
  {
    key: 'tx',
    title: '发送',
    align: 'right',
    render: (t) => <span className="num">{formatBytes(t.stats?.tx_bytes ?? 0)}</span>,
  },
  {
    key: 'requests',
    title: '请求',
    align: 'right',
    render: (t) => <span className="num">{formatNumber(t.stats?.requests ?? 0)}</span>,
  },
  {
    key: 'streams',
    title: '活跃流',
    align: 'right',
    render: (t) => <span className="num">{t.stats?.active_streams ?? 0}</span>,
  },
  {
    key: 'errors',
    title: '错误',
    align: 'right',
    render: (t) => (
      <span className="num" style={{ color: (t.stats?.errors ?? 0) > 0 ? 'var(--danger)' : undefined }}>
        {formatNumber(t.stats?.errors ?? 0)}
      </span>
    ),
  },
];

export function Overview() {
  const { overview, status, lastUpdate, version } = useEvents();

  if (!overview) {
    return (
      <>
        <PageHeader title="概览" desc="实时监控 · 每 2 秒采样更新" />
        <Card>
          <LoadingState text={status === 'error' ? '无法连接控制面，正在自动重试…' : '正在加载概览数据…'} />
        </Card>
      </>
    );
  }

  const { server, totals, series, tunnels } = overview;
  const onlineTunnels = tunnels.filter((t) => t.stats?.online).length;
  const entries = server.entry ?? [];
  const tunnelEntries = entries.filter((e) => e.role === 'tunnel');
  const publicEntries = entries.filter((e) => e.role === 'public');
  const entryAddr = (tunnelEntries.find((e) => e.listening) ?? tunnelEntries[0])?.addr ?? '';

  // 数据面配置生效状态（server.apply 可选，旧后端没有时显示 —）
  const apply = server.apply;
  const applyPortErrs = Object.entries(apply?.port_errors ?? {});
  let applyDot: 'on' | 'warn' | 'err' = 'on';
  let applyText = '—';
  let applyTitle = '数据面配置生效状态';
  if (apply) {
    if (apply.error) {
      applyDot = 'err';
      applyText = `失败：${apply.error}`;
      applyTitle = `配置应用失败：${apply.error}`;
    } else if (apply.pending) {
      applyDot = 'warn';
      applyText = '有变更待应用';
      applyTitle = '有配置变更尚未应用到数据面';
    } else if (applyPortErrs.length > 0) {
      applyDot = 'warn';
      applyText = `已生效（${applyPortErrs.length} 个端口异常）`;
      applyTitle = '配置已生效，但有端口绑定失败';
    } else {
      applyDot = 'on';
      applyText = '已生效';
      applyTitle = '配置已应用到数据面';
    }
    if (applyPortErrs.length > 0) {
      applyTitle += `\n端口异常：${applyPortErrs.map(([name, msg]) => `${name}：${msg}`).join('；')}`;
    }
    if (apply.at) applyTitle += `\n最近应用：${formatDate(apply.at, true)}`;
  }

  const relay = server.relay;
  const totalWaiters = tunnels.reduce((acc, t) => acc + (t.stats?.waiters ?? 0), 0);
  const pipeKiB = Math.max(1, Math.round((relay.pipe_capacity ?? 0) / 1024));
  const spliceSentence = '端口映射 / TLS 直通在大 pipe 下走 splice；域名 L7 走用户态转发';
  const relayHint = relay.splice_enabled
    ? spliceSentence
    : `内核 pipe 只有 ${pipeKiB} KiB（需要 ≥64 KiB 才会启用 splice；容器常拒绝调大 pipe）→ 当前走用户态 copy\n${spliceSentence}`;
  const spliceMode = relay.splice_mode;

  const showOnboarding = server.clients_total === 0 || server.tunnels_total === 0;

  return (
    <>
      <PageHeader title="概览" desc="实时监控 · 在线客户端、隧道流量与数据面配置状态" />
      <VersionStrip version={version} />

      {showOnboarding && (
        <Onboarding
          clientsTotal={server.clients_total}
          clientsOnline={server.clients_online}
          tunnelsTotal={server.tunnels_total}
          entryAddr={entryAddr}
        />
      )}

      <div className="kpi-strip" role="group" aria-label="关键指标">
        <div className="kpi-seg">
          <span className="kpi-label">在线客户端</span>
          <span className="kpi-val">
            {server.clients_online}
            <small>/ {server.clients_total}</small>
          </span>
        </div>
        <div className="kpi-seg">
          <span className="kpi-label">启用隧道</span>
          <span className="kpi-val">
            {server.tunnels_enabled}
            <small>/ {server.tunnels_total}</small>
          </span>
          <span className="kpi-meta">在线 {onlineTunnels}</span>
        </div>
        <div className="kpi-seg">
          <span className="kpi-label">活跃流</span>
          <span className="kpi-val">{server.active_streams}</span>
          <span className="kpi-meta">请求 {formatNumber(totals.requests)}</span>
        </div>
        <div className="kpi-seg kpi-seg--rates">
          <span className="kpi-label">实时速率</span>
          <span className="kpi-val kpi-val--rate">
            <span className="dot-rx" />
            {formatBps(server.rx_bps)}
            <span className="dot-tx" />
            {formatBps(server.tx_bps)}
          </span>
        </div>
      </div>

      <Card
        title="近 120 秒速率趋势"
        subtitle="接收 = 公网收进，发送 = 回传公网 · 每 2 秒采样，最近 60 点"
        actions={
          <span className="pill">
            {lastUpdate ? `更新于 ${formatClock(lastUpdate)}` : '等待数据'}
          </span>
        }
      >
        <LineChart
          data={series}
          height={260}
          series={[
            { key: 'rx_bps', label: '接收 rx', color: 'var(--rx)' },
            { key: 'tx_bps', label: '发送 tx', color: 'var(--tx)' },
          ]}
        />
        <div className="kv-board" style={{ margin: '14px -18px -18px' }}>
          <span className="kv">
            累计接收 <b>{formatBytes(totals.rx_bytes)}</b>
          </span>
          <span className="kv">
            累计发送 <b>{formatBytes(totals.tx_bytes)}</b>
          </span>
          <span className="kv">
            累计请求 <b>{formatNumber(totals.requests)}</b>
          </span>
          <span className="kv">
            错误 <b style={{ color: totals.errors > 0 ? 'var(--danger)' : undefined }}>{formatNumber(totals.errors)}</b>
          </span>
          <span className="kv">
            运行时长 <b>{formatDuration(server.uptime_sec)}</b>
          </span>
          {(server.rejected ?? 0) > 0 && (
            <span className="kv" title="达到连接上限被拒">
              拒绝连接 <b className="is-warn">{formatNumber(server.rejected ?? 0)}</b>
            </span>
          )}
          <span className="kv kv-apply" title={applyTitle}>
            配置生效
            <StatusDot state={applyDot} />
            <b className={apply?.error ? 'is-err' : undefined}>{applyText}</b>
          </span>
          <span className="kv kv-entry-group" title="只给内网 pierce-client 连进来用">
            客户端接入
            {tunnelEntries.length === 0 ? (
              <b>—</b>
            ) : (
              tunnelEntries.map((e) => (
                <span
                  key={e.addr}
                  className={`entry-inline${e.error ? ' is-err' : ''}`}
                  title={e.error ? `${e.addr}：${e.error}` : `${e.addr} ${e.listening ? '监听中' : '未监听'}`}
                >
                  <StatusDot state={e.error ? 'err' : e.listening ? 'on' : 'warn'} />
                  <b>{e.addr}</b>
                </span>
              ))
            )}
          </span>
          <span className="kv kv-entry-group" title="只给浏览器和外部访问用">
            公网访问
            {publicEntries.length === 0 ? (
              <b>—</b>
            ) : (
              publicEntries.map((e) => (
                <span
                  key={e.addr}
                  className={`entry-inline${e.error ? ' is-err' : ''}`}
                  title={e.error ? `${e.addr}：${e.error}` : `${e.addr} ${e.listening ? '监听中' : '未监听'}`}
                >
                  <StatusDot state={e.error ? 'err' : e.listening ? 'on' : 'warn'} />
                  <b>{e.addr}</b>
                </span>
              ))
            )}
          </span>
          <span className="kv">
            转发路径{' '}
            <b style={{ color: relay.splice_enabled ? 'var(--ok)' : 'var(--text-dim)' }}>
              {relay.splice_enabled ? 'splice 零拷贝' : '用户态 copy'}
            </b>
            <span className="kv-sub">
              copy {formatNumber(relay.copy_conns)} · splice {formatNumber(relay.splice_conns)} · pipe {pipeKiB} KiB
              {spliceMode && (
                <span className={`relay-mode${spliceMode === 'force' ? ' is-forced' : ''}`}>
                  {' '}· {spliceMode}
                  {spliceMode === 'force' ? '（已强制）' : ''}
                </span>
              )}
              {totalWaiters > 0 && (
                <span className="relay-waiters" title={`${formatNumber(totalWaiters)} 个请求在等连接`}>
                  {' '}· 等待 {formatNumber(totalWaiters)}
                </span>
              )}
              <span className="relay-hint" title={relayHint} tabIndex={0} aria-label={relayHint}>
                ?
              </span>
            </span>
          </span>
        </div>
      </Card>

      <StatsHistoryCard tunnels={tunnels} />

      <Card
        title="隧道流量"
        subtitle="各隧道的实时累计流量与连接状态"
        flush
        actions={
          <Link to="/tunnels" className="btn btn-ghost btn-sm">
            管理隧道 <ArrowRight size={13} />
          </Link>
        }
      >
        <Table
          columns={columns}
          rows={tunnels}
          rowKey={(t) => t.id}
          emptyText={
            <span>
              暂无隧道 — <Link to="/tunnels">前往「隧道」页新建</Link>
            </span>
          }
        />
      </Card>
    </>
  );
}
