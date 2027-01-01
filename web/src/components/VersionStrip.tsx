import { ArrowRight, RefreshCw, Rocket } from 'lucide-react';
import type { VersionInfo, VersionState } from '../lib/types';
import { formatDate } from '../lib/format';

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

/** 概览页顶部的一行版本状态条（纯展示，更新由 Server 端自动完成） */
export function VersionStrip({ version }: VersionStripProps) {
  if (!version) return null;

  const busy = version.state === 'checking' || version.state === 'updating';
  const error = version.last_error.trim();
  // failed 且拿不到最新版本 = 清单拉取失败（不是更新失败），文案要与「更新失败」区分开
  const checkFailed = version.state === 'failed' && !version.latest_version;
  const meta = checkFailed
    ? { text: '检查失败', tone: 'pill--err' as const, note: '无法获取版本清单，稍后自动重试' }
    : (STATE_META[version.state] ?? STATE_META.idle);
  const hasUpdate = !!version.latest_version && version.latest_version !== version.current_version;
  const unknown = !hasUpdate && !!error;

  const title = [
    `状态：${meta.text}`,
    `最近检查：${version.last_checked_at ? formatDate(version.last_checked_at) : '—'}`,
    `最近更新：${version.last_updated_at ? formatDate(version.last_updated_at) : '—'}`,
    version.check_url ? `清单：${version.check_url}` : '',
    error ? `错误：${error}` : '',
  ]
    .filter(Boolean)
    .join('\n');

  return (
    <div className={`ver-strip${hasUpdate ? ' is-new' : ''}`} title={title}>
      <span className="ver-icon" aria-hidden>
        {busy ? <RefreshCw size={13} className="ver-spin" /> : <Rocket size={13} />}
      </span>

      <span className="ver-main">
        <span className="ver-label">当前版本</span>
        <b className="ver-num mono">{version.current_version || '—'}</b>
        {hasUpdate ? (
          <>
            <ArrowRight size={12} className="ver-arrow" />
            <span className="ver-label">最新</span>
            <b className="ver-num mono is-latest">{version.latest_version}</b>
          </>
        ) : unknown ? (
          <span className="ver-hint">版本未知</span>
        ) : (
          <span className="ver-hint">已是最新</span>
        )}
      </span>

      <span className="ver-note">{busy ? meta.note : hasUpdate ? '检测到新版本，Server 端将自动更新' : meta.note}</span>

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
