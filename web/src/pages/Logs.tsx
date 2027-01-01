import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { RefreshCw, ScrollText, Trash2 } from 'lucide-react';
import { Card } from '../components/Card';
import { PageHeader } from '../components/PageHeader';
import { ErrorBanner } from '../components/State';
import { Switch } from '../components/Switch';
import { api } from '../lib/api';
import { ApiError } from '../lib/errors';
import type { LogLevel, LogLine } from '../lib/types';
import { formatClock } from '../lib/format';

type LevelFilter = 'all' | LogLevel;

const LEVELS: { value: LevelFilter; label: string }[] = [
  { value: 'all', label: '全部' },
  { value: 'debug', label: 'debug' },
  { value: 'info', label: 'info' },
  { value: 'warn', label: 'warn' },
  { value: 'error', label: 'error' },
];

const POLL_MS = 2000;

function sourceClass(source: string): string {
  if (source === 'rust.stdout') return 'out';
  if (source === 'rust.stderr') return 'err';
  return 'core';
}

export function Logs() {
  const [level, setLevel] = useState<LevelFilter>('all');
  const [autoScroll, setAutoScroll] = useState(true);
  const [lines, setLines] = useState<LogLine[]>([]);
  const [loading, setLoading] = useState(true);
  const [refreshing, setRefreshing] = useState(false);
  const [error, setError] = useState('');
  /** 清空显示：只隐藏此刻之前的行，不动服务端日志 */
  const [clearedAt, setClearedAt] = useState(0);
  const viewRef = useRef<HTMLDivElement>(null);
  const seqRef = useRef(0);

  const fetchLogs = useCallback(
    async (silent = false) => {
      const seq = ++seqRef.current;
      if (!silent) setRefreshing(true);
      try {
        const res = await api.logs({ limit: 300, level: level === 'all' ? undefined : level });
        if (seq !== seqRef.current) return;
        setLines(res.lines ?? []);
        setError('');
      } catch (e) {
        if (seq !== seqRef.current) return;
        setError(e instanceof ApiError ? e.message : '加载日志失败');
      } finally {
        if (seq === seqRef.current) {
          setLoading(false);
          if (!silent) setRefreshing(false);
        }
      }
    },
    [level],
  );

  // 首次进入 + 级别变化时重新拉取（清空旧级别内容，避免串台）
  useEffect(() => {
    setLines([]);
    setClearedAt(0);
    setLoading(true);
    void fetchLogs();
  }, [fetchLogs]);

  // 轮询
  useEffect(() => {
    const timer = window.setInterval(() => void fetchLogs(true), POLL_MS);
    return () => window.clearInterval(timer);
  }, [fetchLogs]);

  const visible = useMemo(() => lines.filter((l) => l.ts > clearedAt), [lines, clearedAt]);

  // 自动滚动：开启时新行到达滚到底部
  useEffect(() => {
    if (!autoScroll) return;
    const el = viewRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [visible, autoScroll]);

  const clearDisplay = () => {
    setClearedAt(Date.now() / 1000);
  };

  const hasSomething = visible.length > 0;

  return (
    <>
      <PageHeader
        title="日志"
        desc="控制面与数据面输出，按时间正序、最新在底部，每 2 秒自动拉取"
        actions={
          <>
            <div className="seg log-filter" role="radiogroup" aria-label="日志级别过滤">
              {LEVELS.map((l) => (
                <button
                  key={l.value}
                  type="button"
                  role="radio"
                  aria-checked={level === l.value}
                  className={`seg-btn${level === l.value ? ' active' : ''}`}
                  onClick={() => setLevel(l.value)}
                >
                  {l.label}
                </button>
              ))}
            </div>
            <span className="log-auto" title="新日志到达时自动滚到底部">
              <Switch checked={autoScroll} label="自动滚动" onChange={setAutoScroll} />
              <span>自动滚动</span>
            </span>
            <button type="button" className="btn btn-ghost btn-sm" onClick={() => void fetchLogs()} disabled={refreshing}>
              <RefreshCw size={14} className={refreshing ? 'ver-spin' : undefined} />
              刷新
            </button>
            <button
              type="button"
              className="btn btn-ghost btn-sm"
              onClick={clearDisplay}
              disabled={lines.length === 0}
              title="只清空当前显示，不影响服务端日志"
            >
              <Trash2 size={14} />
              清空显示
            </button>
          </>
        }
      />
      <Card flush>
        {error && (
          <div className="log-banner">
            <ErrorBanner message={error} onRetry={() => void fetchLogs()} retrying={refreshing} />
          </div>
        )}

        {loading ? (
          <div className="log-skeleton" role="status" aria-live="polite">
            <span className="sr-only">正在加载日志…</span>
            {Array.from({ length: 8 }).map((_, i) => (
              <div className="sk-row sk-row--log" key={i}>
                <span className="skeleton" style={{ width: 56 }} />
                <span className="skeleton" style={{ width: 42 }} />
                <span className="skeleton" style={{ width: 72 }} />
                <span className="skeleton" style={{ flex: 1 }} />
              </div>
            ))}
          </div>
        ) : hasSomething ? (
        <div className="log-view" ref={viewRef}>
          {visible.map((line, i) => (
            <div className={`log-row log-row--${line.level}`} key={`${line.ts}-${i}`}>
              <span className="log-time">{formatClock(line.ts)}</span>
              <span className={`log-level log-level--${line.level}`}>{line.level}</span>
              <span className={`log-source log-source--${sourceClass(line.source)}`} title={`来源：${line.source}`}>
                {line.source}
              </span>
              <span className="log-msg">{line.msg}</span>
            </div>
          ))}
        </div>
        ) : error ? null : (
          <div className="log-empty">
            <ScrollText size={26} strokeWidth={1.5} />
            <span>{clearedAt > 0 ? '已清空当前显示，新日志到达后会继续出现' : '暂无日志'}</span>
            {clearedAt === 0 && level !== 'all' && (
              <span className="log-empty-sub">当前只看 {level} 级别，切到「全部」可查看其它级别</span>
            )}
          </div>
        )}
      </Card>
    </>
  );
}
