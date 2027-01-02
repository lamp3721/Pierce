import { useEffect, useState } from 'react';
import { ArrowRight, RefreshCw, Rocket, Upload } from 'lucide-react';
import type { UpdateStage, VersionInfo, VersionState } from '../lib/types';
import { formatDate } from '../lib/format';
import { api } from '../lib/api';
import { Modal } from './Modal';
import { UpdateUploadPanel } from './UpdateUpload';

interface StateMeta {
  text: string;
  tone: '' | 'pill--ok' | 'pill--warn' | 'pill--err' | 'pill--accent';
  note: string;
}

const STATE_META: Record<VersionState, StateMeta> = {
  idle: { text: '已就绪', tone: '', note: '更新包从控制台上传，不再联网下载' },
  installing: { text: '安装中', tone: 'pill--warn', note: '正在校验并替换，请勿重启' },
  updated: { text: '已更新', tone: 'pill--ok', note: '已安装上传的更新包' },
  failed: { text: '更新失败', tone: 'pill--err', note: '保留当前版本运行，可重新上传' },
  rolled_back: { text: '已回滚', tone: 'pill--err', note: '新版本启动失败，已回滚到旧版本' },
};

const STAGE_META: Record<Exclude<UpdateStage, ''>, StateMeta> = {
  validating: { text: '正在校验安装包', tone: 'pill--warn', note: '正在校验上传的更新包' },
  installing: { text: '正在安装', tone: 'pill--warn', note: '正在替换程序文件，请勿重启' },
  restarting: { text: '正在重启，等待新版本就绪', tone: 'pill--warn', note: '控制台会短暂断开，自动重连' },
  pushing: { text: '正在向客户端下发', tone: 'pill--warn', note: '正在向在线客户端推送更新指令' },
};

interface VersionStripProps {
  version: VersionInfo | null;
}

/** 概览页顶部版本条：当前版本 + 本地可用包 + 「上传更新包」入口；更新进行中按阶段展示并轮询兜底 */
export function VersionStrip({ version }: VersionStripProps) {
  const [uploadOpen, setUploadOpen] = useState(false);
  const [uploadMounted, setUploadMounted] = useState(false);
  const [live, setLive] = useState<VersionInfo | null>(version);

  // SSE / 全局轮询推来新值时以它为准
  useEffect(() => {
    setLive(version);
  }, [version]);

  const active = !!live && (live.state === 'installing' || !!live.stage);

  // 更新进行中：约 1s 轮询 /api/version，直到进入终态
  useEffect(() => {
    if (!active) return;
    let alive = true;
    const tick = () => {
      api
        .version()
        .then((res) => {
          if (alive) setLive(res.version);
        })
        .catch(() => {
          if (!alive) return;
          // 服务端更新重启控制台时接口会短暂不可达：切到重启阶段继续等恢复
          setLive((prev) =>
            prev && prev.state === 'installing' && prev.stage !== 'pushing'
              ? { ...prev, stage: 'restarting' }
              : prev,
          );
        });
    };
    const timer = window.setInterval(tick, 1000);
    return () => {
      alive = false;
      window.clearInterval(timer);
    };
  }, [active]);

  if (!live) return null;

  const meta = live.stage ? STAGE_META[live.stage] : (STATE_META[live.state] ?? STATE_META.idle);
  const busy = live.state === 'installing' || !!live.stage;
  const error = (live.last_error ?? '').trim();

  const localRaw = (live.latest_version ?? '').trim();
  const localVersion = localRaw && !/^v/i.test(localRaw) ? `v${localRaw}` : localRaw;
  const hasLocal = !!localVersion;
  const isNew = hasLocal && localVersion !== live.current_version;

  const clientRaw = (live.latest_client_version ?? '').trim();
  const clientVersion = clientRaw && !/^v/i.test(clientRaw) ? `v${clientRaw}` : clientRaw;

  const title = [
    `状态：${meta.text}`,
    `当前版本：${live.current_version || '—'}`,
    localVersion ? `本地可用包：${localVersion}` : '',
    clientVersion ? `客户端最新：${clientVersion}` : '',
    `最近更新：${live.last_updated_at ? formatDate(live.last_updated_at) : '—'}`,
    error ? `错误：${error}` : '',
  ]
    .filter(Boolean)
    .join('\n');

  return (
    <div className={`ver-strip${isNew ? ' is-new' : ''}${busy ? ' is-busy' : ''}`} title={title}>
      <span className="ver-icon" aria-hidden>
        {busy ? <RefreshCw size={13} className="ver-spin" /> : <Rocket size={13} />}
      </span>

      <span className="ver-main">
        <span className="ver-label">当前版本</span>
        <b className="ver-num mono">{live.current_version || '—'}</b>
        {hasLocal ? (
          <>
            <ArrowRight size={12} className="ver-arrow" />
            <span className="ver-label">本地包</span>
            <b className={`ver-num mono${isNew ? ' is-latest' : ''}`}>{localVersion}</b>
          </>
        ) : (
          <span className="ver-hint">本地无更新包</span>
        )}
      </span>

      {clientVersion && (
        <span className="ver-client" title={`当前可下发的最新客户端版本：${clientVersion}`}>
          客户端 <b>{clientVersion}</b>
        </span>
      )}

      <span className={`ver-note${live.stage ? ' is-stage' : ''}`}>{meta.note}</span>

      <button
        type="button"
        className="btn btn-ghost btn-sm ver-upload"
        onClick={() => {
          setUploadMounted(true);
          setUploadOpen(true);
        }}
        title="从文件上传服务端或客户端更新包"
        aria-label="上传更新包"
      >
        <Upload size={12} />
        <span className="ver-btn-label">上传更新包</span>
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

      <Modal
        open={uploadOpen}
        onClose={() => setUploadOpen(false)}
        title="上传更新包"
        width={560}
        keepMounted={uploadMounted}
        panelClassName="modal-upload"
        backdropClassName="modal-backdrop-upload"
      >
        <UpdateUploadPanel />
      </Modal>
    </div>
  );
}
