import { useEffect, useMemo, useRef, useState } from 'react';
import type { PointerEvent as ReactPointerEvent } from 'react';
import { Card } from './Card';
import { api } from '../lib/api';
import { ApiError } from '../lib/errors';
import { formatNumber } from '../lib/format';
import type { StatsHistoryBucket, StatsHistoryResponse, Tunnel } from '../lib/types';

type RangeHours = 24 | 168 | 720;

const RANGES: { value: RangeHours; label: string }[] = [
  { value: 24, label: '24h' },
  { value: 168, label: '7d' },
  { value: 720, label: '30d' },
];

function niceMax(value: number): number {
  if (!Number.isFinite(value) || value <= 0) return 1;
  const exp = Math.floor(Math.log10(value));
  const base = Math.pow(10, exp);
  const n = value / base;
  const step = n <= 1 ? 1 : n <= 2 ? 2 : n <= 5 ? 5 : 10;
  return step * base;
}

function formatMBTick(v: number): string {
  if (v >= 100) return v.toFixed(0);
  if (v >= 10) return v.toFixed(1);
  return v.toFixed(2);
}

function formatCompact(v: number): string {
  if (v >= 1_000_000) return `${(v / 1_000_000).toFixed(1)}M`;
  if (v >= 1000) return `${(v / 1000).toFixed(1)}k`;
  return String(Math.round(v));
}

function hourParts(hour: string) {
  const d = new Date(hour);
  return {
    hh: String(d.getUTCHours()).padStart(2, '0'),
    mm: String(d.getUTCMonth() + 1).padStart(2, '0'),
    dd: String(d.getUTCDate()).padStart(2, '0'),
  };
}

function hourLabel(hour: string, multiDay: boolean): string {
  const { hh, mm, dd } = hourParts(hour);
  return multiDay ? `${mm}-${dd}` : `${hh}:00`;
}

function hourFull(hour: string): string {
  const d = new Date(hour);
  if (Number.isNaN(d.getTime())) return hour;
  return `${d.toISOString().slice(0, 16).replace('T', ' ')} UTC`;
}

const PAD = { top: 14, right: 52, bottom: 26, left: 58 };

/** 历史统计折线图：rx/tx 小时增量（MB）为折线，请求数为背景柱 */
function HistoryChart({ buckets, height = 220 }: { buckets: StatsHistoryBucket[]; height?: number }) {
  const wrapRef = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(720);
  const [hover, setHover] = useState<number | null>(null);

  useEffect(() => {
    const el = wrapRef.current;
    if (!el) return;
    const ro = new ResizeObserver((entries) => {
      const w = entries[0]?.contentRect.width;
      if (w && Math.abs(w - width) > 0.5) setWidth(w);
    });
    ro.observe(el);
    setWidth(el.clientWidth || 720);
    return () => ro.disconnect();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const geom = useMemo(() => {
    const n = buckets.length;
    const rx = buckets.map((b) => b.rx / (1024 * 1024));
    const tx = buckets.map((b) => b.tx / (1024 * 1024));
    const reqs = buckets.map((b) => b.requests);
    const innerW = Math.max(10, width - PAD.left - PAD.right);
    const innerH = Math.max(10, height - PAD.top - PAD.bottom);
    const maxMB = Math.max(0, ...rx, ...tx);
    const yMax = niceMax(maxMB * 1.08);
    const reqMax = niceMax(Math.max(0, ...reqs) * 1.12);
    const x = (i: number) => (n <= 1 ? PAD.left : PAD.left + (i / (n - 1)) * innerW);
    const y = (v: number) => PAD.top + innerH - (Math.max(0, v) / yMax) * innerH;
    const yReq = (v: number) => PAD.top + innerH - (Math.max(0, v) / reqMax) * innerH;
    const line = (vals: number[]) =>
      vals.map((v, i) => `${i === 0 ? 'M' : 'L'}${x(i).toFixed(1)},${y(v).toFixed(1)}`).join(' ');
    const barW = Math.max(1, Math.min(8, (innerW / Math.max(1, n)) * 0.55));
    const idxs = Array.from(new Set([0, Math.round((n - 1) * 0.25), Math.round((n - 1) * 0.5), Math.round((n - 1) * 0.75), n - 1]));
    return {
      n,
      rx,
      tx,
      reqs,
      innerW,
      innerH,
      yMax,
      reqMax,
      x,
      y,
      yReq,
      rxLine: line(rx),
      txLine: line(tx),
      barW,
      idxs,
      yTicks: Array.from({ length: 5 }, (_, i) => (yMax / 4) * i),
      reqTicks: [0, reqMax / 2, reqMax],
    };
  }, [buckets, width, height]);

  const multiDay = buckets.length > 24;

  const onMove = (e: ReactPointerEvent<SVGSVGElement>) => {
    const rect = e.currentTarget.getBoundingClientRect();
    const px = e.clientX - rect.left;
    const ratio = Math.min(1, Math.max(0, (px - PAD.left) / geom.innerW));
    setHover(geom.n <= 1 ? 0 : Math.round(ratio * (geom.n - 1)));
  };

  const hoverBucket = hover != null ? buckets[hover] : null;
  const hoverX = hover != null ? geom.x(hover) : 0;
  const tipLeft = Math.min(Math.max(hoverX, 104), Math.max(104, width - 104));

  return (
    <div className="hist-chart-scroll">
      <div className="chart hist-chart" ref={wrapRef}>
        <div className="chart-legend" style={{ marginBottom: 10 }}>
          <span className="legend-item">
            <span className="legend-swatch" style={{ background: 'var(--rx)' }} />
            接收 rx (MB)
          </span>
          <span className="legend-item">
            <span className="legend-swatch" style={{ background: 'var(--tx)' }} />
            发送 tx (MB)
          </span>
          <span className="legend-item">
            <span className="legend-swatch" style={{ background: 'rgba(77,159,255,0.45)' }} />
            请求数（右轴柱）
          </span>
        </div>
        <svg
          width={width}
          height={height}
          viewBox={`0 0 ${width} ${height}`}
          role="img"
          aria-label="历史流量趋势"
          onPointerMove={onMove}
          onPointerLeave={() => setHover(null)}
        >
          {/* 请求数柱（右轴） */}
          {buckets.map((b, i) => {
            const top = geom.yReq(b.requests);
            const h = PAD.top + geom.innerH - top;
            if (h <= 0) return null;
            return (
              <rect
                key={b.hour}
                x={geom.x(i) - geom.barW / 2}
                y={top}
                width={geom.barW}
                height={h}
                fill={hover === i ? 'rgba(77,159,255,0.42)' : 'rgba(77,159,255,0.18)'}
              />
            );
          })}

          {/* 左轴网格与 MB 刻度 */}
          {geom.yTicks.map((v) => (
            <g key={v}>
              <line
                x1={PAD.left}
                x2={width - PAD.right}
                y1={geom.y(v)}
                y2={geom.y(v)}
                stroke="#1b2634"
                strokeWidth={1}
                strokeDasharray={v === 0 ? undefined : '3 5'}
              />
              <text
                x={PAD.left - 8}
                y={geom.y(v) + 4}
                textAnchor="end"
                fontSize={10.5}
                fill="#6b7b8e"
                fontFamily="ui-monospace, SFMono-Regular, Menlo, monospace"
              >
                {formatMBTick(v)}
              </text>
            </g>
          ))}

          {/* 右轴请求数刻度 */}
          {geom.reqTicks.map((v, i) => (
            <text
              key={`req-${i}`}
              x={width - PAD.right + 8}
              y={geom.yReq(v) + 4}
              textAnchor="start"
              fontSize={10.5}
              fill="#6b7b8e"
              fontFamily="ui-monospace, SFMono-Regular, Menlo, monospace"
            >
              {formatCompact(v)}
            </text>
          ))}

          {/* rx / tx 折线 */}
          <path d={geom.txLine} fill="none" stroke="var(--tx)" strokeWidth={1.8} strokeLinejoin="round" strokeLinecap="round" />
          <path d={geom.rxLine} fill="none" stroke="var(--rx)" strokeWidth={1.8} strokeLinejoin="round" strokeLinecap="round" />

          {/* X 轴小时刻度 */}
          {geom.idxs.map((i) => (
            <text
              key={i}
              x={geom.x(i)}
              y={height - 8}
              textAnchor={i === 0 ? 'start' : i === geom.n - 1 ? 'end' : 'middle'}
              fontSize={10.5}
              fill="#6b7b8e"
              fontFamily="ui-monospace, SFMono-Regular, Menlo, monospace"
            >
              {hourLabel(buckets[i]?.hour ?? '', multiDay)}
            </text>
          ))}

          {/* 悬停十字线 */}
          {hoverBucket && (
            <g pointerEvents="none">
              <line
                x1={hoverX}
                x2={hoverX}
                y1={PAD.top}
                y2={PAD.top + geom.innerH}
                stroke="#3b4d63"
                strokeWidth={1}
                strokeDasharray="4 4"
              />
              <circle cx={hoverX} cy={geom.y(geom.rx[hover ?? 0])} r={3.5} fill="#0d141d" stroke="var(--rx)" strokeWidth={2} />
              <circle cx={hoverX} cy={geom.y(geom.tx[hover ?? 0])} r={3.5} fill="#0d141d" stroke="var(--tx)" strokeWidth={2} />
            </g>
          )}
        </svg>

        {hoverBucket && (
          <div className="chart-tip" style={{ left: tipLeft, top: 30 }}>
            <div className="chart-tip-time">{hourFull(hoverBucket.hour)}</div>
            <div className="chart-tip-row">
              <span className="legend-swatch" style={{ background: 'var(--rx)' }} />
              <span style={{ color: 'var(--text-dim)' }}>接收</span>
              <span style={{ marginLeft: 'auto' }}>{(hoverBucket.rx / (1024 * 1024)).toFixed(2)} MB</span>
            </div>
            <div className="chart-tip-row">
              <span className="legend-swatch" style={{ background: 'var(--tx)' }} />
              <span style={{ color: 'var(--text-dim)' }}>发送</span>
              <span style={{ marginLeft: 'auto' }}>{(hoverBucket.tx / (1024 * 1024)).toFixed(2)} MB</span>
            </div>
            <div className="chart-tip-row">
              <span style={{ color: 'var(--text-dim)' }}>请求</span>
              <span style={{ marginLeft: 'auto' }}>{formatNumber(hoverBucket.requests)}</span>
            </div>
            <div className="chart-tip-row">
              <span style={{ color: 'var(--text-dim)' }}>错误</span>
              <span style={{ marginLeft: 'auto' }}>{formatNumber(hoverBucket.errors)}</span>
            </div>
          </div>
        )}
      </div>
    </div>
  );
}

/** 概览页「历史」卡片：按小时展示 rx/tx 增量与请求数，可按隧道筛选 */
export function StatsHistoryCard({ tunnels }: { tunnels: Tunnel[] }) {
  const [hours, setHours] = useState<RangeHours>(24);
  const [tunnel, setTunnel] = useState('');
  const [data, setData] = useState<StatsHistoryResponse | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');

  const names = tunnels.map((t) => t.name);
  const namesKey = names.join('\u0000');

  useEffect(() => {
    let alive = true;
    setLoading(true);
    setError('');
    api
      .statsHistory({ hours, tunnel: tunnel || undefined })
      .then((res) => {
        if (alive) setData(res);
      })
      .catch((e) => {
        if (alive) setError(e instanceof ApiError ? e.message : '加载历史统计失败');
      })
      .finally(() => {
        if (alive) setLoading(false);
      });
    return () => {
      alive = false;
    };
  }, [hours, tunnel]);

  // 隧道被删除后，筛选项回落为「全部隧道」
  useEffect(() => {
    if (!tunnel) return;
    if (!namesKey.split('\u0000').includes(tunnel)) setTunnel('');
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [namesKey, tunnel]);

  const buckets = data?.buckets ?? [];
  const allZero = buckets.length > 0 && buckets.every((b) => b.rx === 0 && b.tx === 0 && b.requests === 0);
  const isEmpty = buckets.length === 0 || allZero;

  return (
    <Card
      title="历史"
      subtitle="每小时增量 · 接收/发送（MB）与请求数 · 保留 30 天（UTC）"
      actions={
        <div className="hist-controls">
          <div className="seg hist-range" role="radiogroup" aria-label="历史时间范围">
            {RANGES.map((r) => (
              <button
                key={r.value}
                type="button"
                role="radio"
                aria-checked={hours === r.value}
                className={`seg-btn${hours === r.value ? ' active' : ''}`}
                onClick={() => setHours(r.value)}
              >
                {r.label}
              </button>
            ))}
          </div>
          <select
            className="input hist-tunnel"
            value={tunnel}
            onChange={(e) => setTunnel(e.target.value)}
            aria-label="按隧道筛选历史统计"
          >
            <option value="">全部隧道</option>
            {names.map((n) => (
              <option key={n} value={n}>
                {n}
              </option>
            ))}
          </select>
        </div>
      }
    >
      {loading && !data ? (
        <div className="chart-empty hist-empty">正在加载历史数据…</div>
      ) : error && !data ? (
        <div className="chart-empty hist-empty">{error}</div>
      ) : isEmpty ? (
        <div className="chart-empty hist-empty">暂无历史数据</div>
      ) : (
        <HistoryChart buckets={buckets} height={220} />
      )}
    </Card>
  );
}
