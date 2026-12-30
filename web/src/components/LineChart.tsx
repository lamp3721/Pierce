import { useEffect, useId, useMemo, useRef, useState } from 'react';
import type { PointerEvent as ReactPointerEvent } from 'react';
import type { SeriesPoint } from '../lib/types';
import { formatBps, formatClock } from '../lib/format';

export interface LineChartSeries {
  key: 'rx_bps' | 'tx_bps';
  label: string;
  color: string;
}

interface LineChartProps {
  data: SeriesPoint[];
  series: LineChartSeries[];
  height?: number;
  legend?: boolean;
  emptyText?: string;
}

const PAD = { top: 16, right: 16, bottom: 26, left: 66 };

function niceMax(value: number): number {
  if (!Number.isFinite(value) || value <= 0) return 1024;
  const exp = Math.floor(Math.log10(value));
  const base = Math.pow(10, exp);
  const n = value / base;
  const step = n <= 1 ? 1 : n <= 2 ? 2 : n <= 5 ? 5 : 10;
  return step * base;
}

/** 手写 SVG 折线图：双序列、网格、坐标轴、悬停十字线与数值提示 */
export function LineChart({ data, series, height = 240, legend = true, emptyText = '暂无数据' }: LineChartProps) {
  const wrapRef = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(720);
  const [hover, setHover] = useState<number | null>(null);
  const gradientId = useId().replace(/[^a-zA-Z0-9]/g, '');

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
    const innerW = Math.max(10, width - PAD.left - PAD.right);
    const innerH = Math.max(10, height - PAD.top - PAD.bottom);
    const maxValue = data.reduce((acc, p) => {
      for (const s of series) acc = Math.max(acc, p[s.key] ?? 0);
      return acc;
    }, 0);
    const yMax = niceMax(maxValue * 1.08);
    const n = data.length;
    const x = (i: number) => (n <= 1 ? PAD.left : PAD.left + (i / (n - 1)) * innerW);
    const y = (v: number) => PAD.top + innerH - (Math.max(0, v) / yMax) * innerH;

    const paths = series.map((s) => {
      const pts = data.map((p, i) => `${i === 0 ? 'M' : 'L'}${x(i).toFixed(1)},${y(p[s.key] ?? 0).toFixed(1)}`);
      const line = pts.join(' ');
      const area =
        n > 0
          ? `${line} L${x(n - 1).toFixed(1)},${(PAD.top + innerH).toFixed(1)} L${x(0).toFixed(1)},${(PAD.top + innerH).toFixed(1)} Z`
          : '';
      return { ...s, line, area };
    });

    const yTicks = Array.from({ length: 5 }, (_, i) => (yMax / 4) * i);
    const xTickIdx = n <= 1 ? [0] : [0, Math.round((n - 1) * 0.25), Math.round((n - 1) * 0.5), Math.round((n - 1) * 0.75), n - 1];

    return { innerW, innerH, x, y, paths, yTicks, xTickIdx, n };
  }, [data, series, width, height]);

  if (!data.length) {
    return (
      <div className="chart-empty" style={{ height }}>
        {emptyText}
      </div>
    );
  }

  const onMove = (e: ReactPointerEvent<SVGSVGElement>) => {
    const rect = e.currentTarget.getBoundingClientRect();
    const px = e.clientX - rect.left;
    const { innerW, n } = geom;
    const ratio = Math.min(1, Math.max(0, (px - PAD.left) / innerW));
    setHover(n <= 1 ? 0 : Math.round(ratio * (n - 1)));
  };

  const hoverPoint = hover != null ? data[hover] : null;
  const hoverX = hover != null ? geom.x(hover) : 0;
  const tipLeft = Math.min(Math.max(hoverX, 96), Math.max(96, width - 96));

  return (
    <div className="chart" ref={wrapRef}>
      {legend && (
        <div className="chart-legend" style={{ marginBottom: 10 }}>
          {series.map((s) => (
            <span className="legend-item" key={s.key}>
              <span className="legend-swatch" style={{ background: s.color }} />
              {s.label}
            </span>
          ))}
        </div>
      )}
      <svg
        width={width}
        height={height}
        viewBox={`0 0 ${width} ${height}`}
        role="img"
        aria-label="实时速率趋势"
        onPointerMove={onMove}
        onPointerLeave={() => setHover(null)}
      >
        <defs>
          {series.map((s) => (
            <linearGradient key={s.key} id={`${gradientId}-${s.key}`} x1="0" y1="0" x2="0" y2="1">
              <stop offset="0%" stopColor={s.color} stopOpacity="0.28" />
              <stop offset="100%" stopColor={s.color} stopOpacity="0" />
            </linearGradient>
          ))}
        </defs>

        {/* 水平网格 + Y 轴刻度 */}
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
              x={PAD.left - 10}
              y={geom.y(v) + 4}
              textAnchor="end"
              fontSize={10.5}
              fill="#6b7b8e"
              fontFamily="ui-monospace, SFMono-Regular, Menlo, monospace"
            >
              {formatBps(v)}
            </text>
          </g>
        ))}

        {/* 面积 + 折线 */}
        {geom.paths.map((p) => (
          <g key={p.key}>
            <path d={p.area} fill={`url(#${gradientId}-${p.key})`} />
            <path d={p.line} fill="none" stroke={p.color} strokeWidth={1.8} strokeLinejoin="round" strokeLinecap="round" />
          </g>
        ))}

        {/* X 轴时间刻度 */}
        {geom.xTickIdx.map((i) => (
          <text
            key={i}
            x={geom.x(i)}
            y={height - 8}
            textAnchor={i === 0 ? 'start' : i === geom.n - 1 ? 'end' : 'middle'}
            fontSize={10.5}
            fill="#6b7b8e"
            fontFamily="ui-monospace, SFMono-Regular, Menlo, monospace"
          >
            {formatClock(data[i]?.t ?? 0)}
          </text>
        ))}

        {/* 悬停十字线 */}
        {hoverPoint && (
          <g pointerEvents="none">
            <line x1={hoverX} x2={hoverX} y1={PAD.top} y2={PAD.top + geom.innerH} stroke="#3b4d63" strokeWidth={1} strokeDasharray="4 4" />
            {series.map((s) => (
              <circle key={s.key} cx={hoverX} cy={geom.y(hoverPoint[s.key] ?? 0)} r={3.5} fill="#0d141d" stroke={s.color} strokeWidth={2} />
            ))}
          </g>
        )}
      </svg>

      {hoverPoint && (
        <div className="chart-tip" style={{ left: tipLeft, top: legend ? 30 : 4 }}>
          <div className="chart-tip-time">{formatClock(hoverPoint.t)}</div>
          {series.map((s) => (
            <div className="chart-tip-row" key={s.key}>
              <span className="legend-swatch" style={{ background: s.color }} />
              <span style={{ color: 'var(--text-dim)' }}>{s.label}</span>
              <span style={{ marginLeft: 'auto' }}>{formatBps(hoverPoint[s.key] ?? 0)}</span>
            </div>
          ))}
          <div className="chart-tip-row">
            <span style={{ color: 'var(--text-dim)' }}>请求</span>
            <span style={{ marginLeft: 'auto' }}>{hoverPoint.reqs}</span>
          </div>
        </div>
      )}
    </div>
  );
}
