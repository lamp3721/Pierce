import { useCallback, useEffect, useRef, useState } from 'react';
import { ArrowRight, RefreshCw, Rocket } from 'lucide-react';
import type { VersionInfo, VersionState } from '../lib/types';
import { formatDate } from '../lib/format';
import { api } from '../lib/api';
import { ApiError } from '../lib/errors';
import { useToast } from './Toast';

interface StateMeta {
  text: string;
  tone: '' | 'pill--ok' | 'pill--warn' | 'pill--err' | 'pill--accent';
  note: string;
}

const STATE_META: Record<VersionState, StateMeta> = {
  idle: { text: '已就绪', tone: '', note: '更新按发布清单自动进行' },
  checking: { text: '检查中', tone: 'pill--accent', note: '正在向清单查询最新版本' },
  updating: { text: '更新中', tone: 'pill--warn', note: 'Server 端正在拉取并替换，请勿重启' },
  updated: { text: '已更新', tone: 'pill--ok', note: '已升到最新版本' },
  failed: { text: '更新失败', tone: 'pill--err', note: '保留当前版本运行' },
  rolled_back: { text: '已回滚', tone: 'pill--err', note: '新版本启动失败，已回滚到旧版本' },
};

interface VersionStripProps {
  version: VersionInfo | null;
}

/** 概览页顶部的一行版本状态条：展示当前/最新版本与自动更新状态，并可手动触发一次检查 */
export function VersionStrip({ version }: VersionStripProps) {
  const toast = useToast();
  const [override, setOverride] = useState<VersionInfo | null>(null);
  const [checking, setChecking] = useState(false);
  const overrideTimer = useRef<number | undefined>(undefined);

  const clearOverride = useCallback(() => {
    if (overrideTimer.current) window.clearTimeout(overrideTimer.current);
    overrideTimer.current = undefined;
    setOverride(null);
  }, []);

  // SSE / 轮询推到新状态后交回服务端数据；乐观覆盖只用于点击后的短暂过渡
  useEffect(() => {
    clearOverride();
  }, [version, clearOverride]);

  useEffect(
    () => () => {
      if (overrideTimer.current) window.clearTimeout(overrideTimer.current);
    },
    [],
  );

  if (!version) return null;

  const info = override ?? version;
  // 服务端字段可能缺失（旧版本后端 / SSE 帧被裁剪），一律先兜底成字符串，
  // 否则 .trim() 会抛异常并让整棵树被 ErrorBoundary 换掉。
  const busy = info.state === 'checking' || info.state === 'updating';
  const error = (info.last_error ?? '').trim();
  // failed 且拿不到最新版本 = 清单拉取失败（不是更新失败），文案要与「更新失败」区分开
  const checkFailed = info.state === 'failed' && !info.latest_version;
  const meta = checkFailed
    ? { text: '检查失败', tone: 'pill--err' as const, note: '无法获取版本清单，稍后自动重试' }
    : (STATE_META[info.state] ?? STATE_META.idle);
  const hasUpdate = !!info.latest_version && info.latest_version !== info.current_version;
  const unknown = !hasUpdate && !!error;
  const clientVersion = (info.latest_client_version ?? '').trim();
  const clientLabel = clientVersion && !/^v/i.test(clientVersion) ? `v${clientVersion}` : clientVersion;

  const title = [
    `状态：${meta.text}`,
    `最近检查：${info.last_checked_at ? formatDate(info.last_checked_at) : '—'}`,
    `最近更新：${info.last_updated_at ? formatDate(info.last_updated_at) : '—'}`,
    info.check_url ? `清单：${info.check_url}` : '',
    clientLabel ? `客户端最新：${clientLabel}` : '',
    error ? `错误：${error}` : '',
  ]
    .filter(Boolean)
    .join('\n');

  const runCheck = async () => {
    if (checking || busy) return;
    setChecking(true);
    try {
      const res = await api.checkVersion();
      // 乐观覆盖：立刻按后端返回的状态显示，SSE 随后会再推一次
      setOverride(res.version);
      if (overrideTimer.current) window.clearTimeout(overrideTimer.current);
      overrideTimer.current = window.setTimeout(() => setOverride(null), 2000);
      toast.success(res.accepted ? '已开始检查更新' : '正在检查 / 更新中，无需重复触发');
    } catch (e) {
      if (e instanceof ApiError && e.code === 'update_disabled') {
        // 后端关闭了自动更新：直接展示后端说明，不当作崩溃
        toast.error(e.message);
      } else {
        toast.error(e instanceof ApiError ? e.message : '检查失败，请稍后再试');
      }
    } finally {
      setChecking(false);
    }
  };

  return (
    <div className={`ver-strip${hasUpdate ? ' is-new' : ''}`} title={title}>
      <span className="ver-icon" aria-hidden>
        {busy ? <RefreshCw size={13} className="ver-spin" /> : <Rocket size={13} />}
      </span>

      <span className="ver-main">
        <span className="ver-label">当前版本</span>
        <b className="ver-num mono">{info.current_version || '—'}</b>
        {hasUpdate ? (
          <>
            <ArrowRight size={12} className="ver-arrow" />
            <span className="ver-label">最新</span>
            <b className="ver-num mono is-latest">{info.latest_version}</b>
          </>
        ) : unknown ? (
          <span className="ver-hint">版本未知</span>
        ) : (
          <span className="ver-hint">已是最新</span>
        )}
      </span>

      {clientLabel && (
        <span className="ver-client" title={`当前可下发的最新客户端版本：${clientLabel}`}>
          客户端 <b>{clientLabel}</b>
        </span>
      )}

      <span className="ver-note">{busy ? meta.note : hasUpdate ? '检测到新版本，Server 端将自动更新' : meta.note}</span>

      <button
        type="button"
        className="btn btn-ghost btn-sm ver-check"
        onClick={() => void runCheck()}
        disabled={checking || busy}
        title="立即向版本清单检查一次"
      >
        <RefreshCw size={12} className={checking || busy ? 'ver-spin' : undefined} />
        立即检查
      </button>

      {error && !busy && (
        <span className="ver-error mono" title={error}>
          {error}
        </span>
      )}

      <span className={`pill ver-pill ${meta.tone}`.trim()}>
        {busy && <span className="spinner" style={{ width: 10, height: 10, borderWidth: 1.5 }} />}
        {meta.text}
      </span>
    </div>
  );
}
