import { useState } from 'react';
import { ArrowRight, RefreshCw, Rocket, Upload } from 'lucide-react';
import type { VersionInfo, VersionState } from '../lib/types';
import { formatDate } from '../lib/format';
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

interface VersionStripProps {
  version: VersionInfo | null;
}

/** 概览页顶部版本条：当前版本 + 本地可用包 + 「上传更新包」入口（更新只来自控制台上传） */
export function VersionStrip({ version }: VersionStripProps) {
  const [uploadOpen, setUploadOpen] = useState(false);
  const [uploadMounted, setUploadMounted] = useState(false);

  if (!version) return null;

  const meta = STATE_META[version.state] ?? STATE_META.idle;
  const busy = version.state === 'installing';
  const error = (version.last_error ?? '').trim();

  const localRaw = (version.latest_version ?? '').trim();
  const localVersion = localRaw && !/^v/i.test(localRaw) ? `v${localRaw}` : localRaw;
  const hasLocal = !!localVersion;
  const isNew = hasLocal && localVersion !== version.current_version;

  const clientRaw = (version.latest_client_version ?? '').trim();
  const clientVersion = clientRaw && !/^v/i.test(clientRaw) ? `v${clientRaw}` : clientRaw;

  const title = [
    `状态：${meta.text}`,
    `当前版本：${version.current_version || '—'}`,
    localVersion ? `本地可用包：${localVersion}` : '',
    clientVersion ? `客户端最新：${clientVersion}` : '',
    `最近更新：${version.last_updated_at ? formatDate(version.last_updated_at) : '—'}`,
    error ? `错误：${error}` : '',
  ]
    .filter(Boolean)
    .join('\n');

  return (
    <div className={`ver-strip${isNew ? ' is-new' : ''}`} title={title}>
      <span className="ver-icon" aria-hidden>
        {busy ? <RefreshCw size={13} className="ver-spin" /> : <Rocket size={13} />}
      </span>

      <span className="ver-main">
        <span className="ver-label">当前版本</span>
        <b className="ver-num mono">{version.current_version || '—'}</b>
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

      <span className="ver-note">{meta.note}</span>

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
