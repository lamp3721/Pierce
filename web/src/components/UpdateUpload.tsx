import { useEffect, useRef, useState } from 'react';
import { AlertTriangle, CheckCircle2, FileArchive, Upload } from 'lucide-react';
import { api } from '../lib/api';
import { ApiError } from '../lib/errors';
import { formatBytes } from '../lib/format';
import type { UpdateStage, UpdateUpload, UpdateUploadKind, VersionInfo, VersionState } from '../lib/types';
import { describeSkipReason, skipClientLabel } from '../lib/clientDeploy';
import { useEvents } from '../lib/events';

const MAX_BYTES = 256 * 1024 * 1024;
const ACCEPT = '.zip,.tar.gz,.tgz,.tar';

type Phase = 'idle' | 'uploading' | 'tracking';

type UploadError = { message: string; status: number; code: string };

type Outcome =
  | { kind: 'updated'; version?: string }
  | { kind: 'rolled_back'; reason: string }
  | { kind: 'failed'; reason: string };

interface Track {
  kind: UpdateUploadKind;
  state: VersionState;
  stage: UpdateStage;
  reconnecting: boolean;
}

const STAGE_TEXT: Record<Exclude<UpdateStage, ''>, string> = {
  validating: '正在校验安装包',
  installing: '正在安装',
  restarting: '正在重启，等待新版本就绪',
  pushing: '正在向客户端下发',
};

const STEPS_SERVER = ['上传', '校验', '安装', '重启', '就绪'];
const STEPS_CLIENT = ['上传', '校验', '下发'];

function stepsFor(kind: UpdateUploadKind) {
  return kind === 'server' ? STEPS_SERVER : STEPS_CLIENT;
}

function stepIndex(kind: UpdateUploadKind, stage: UpdateStage) {
  if (stage === 'validating') return 1;
  if (stage === 'pushing') return 2;
  if (kind === 'client') return 1;
  if (stage === 'installing') return 2;
  if (stage === 'restarting') return 3;
  return 1;
}

/** 接口 message 是英文排障原文；主文案按错误码映射中文，英文降为次要行 */
function describeUploadError(err: UploadError): { title: string; detail?: string } {
  const raw = err.message.trim();
  const lower = raw.toLowerCase();
  const withDetail = (title: string) => ({ title, detail: raw && raw !== title ? raw : undefined });

  if (err.status === 413) return withDetail('更新包超过 256 MiB');
  if (err.code === 'update_in_progress' || err.status === 409) {
    return withDetail('已有更新在上传或安装，请稍后再试');
  }
  switch (err.code) {
    case 'wrong_package_kind':
      if (lower.includes('client package cannot update the server')) {
        return withDetail('这是客户端包，不能用于更新服务端');
      }
      if (lower.includes('server package cannot update a client')) {
        return withDetail('这是服务端包，不能用于更新客户端');
      }
      return withDetail('安装包种类与更新目标不匹配');
    case 'wrong_target':
      return withDetail('安装包的目标平台与当前平台不一致');
    case 'version_not_newer':
      return withDetail('这个包不比当前版本新');
    case 'bad_package':
      return withDetail('安装包不完整或格式不对');
    default:
      if (err.status === 400) return withDetail('包校验未通过');
      return { title: raw || '上传失败，请稍后再试' };
  }
}

/** 设置页「从文件更新」：选择服务端/客户端目标并上传 zip / tar.gz 包，随后跟踪更新阶段 */
export function UpdateUploadPanel() {
  const { overview, version } = useEvents();
  const inContainer = version?.container === true || overview?.server.container === true;
  const [kind, setKind] = useState<UpdateUploadKind>('server');
  const [file, setFile] = useState<File | null>(null);
  const [phase, setPhase] = useState<Phase>('idle');
  const [dragging, setDragging] = useState(false);
  const [result, setResult] = useState<UpdateUpload | null>(null);
  const [error, setError] = useState<UploadError | null>(null);
  const [track, setTrack] = useState<Track | null>(null);
  const [outcome, setOutcome] = useState<Outcome | null>(null);
  const fileRef = useRef<HTMLInputElement>(null);
  const pollRef = useRef<number | undefined>(undefined);
  const runRef = useRef(0);

  const stopPolling = () => {
    if (pollRef.current) {
      window.clearTimeout(pollRef.current);
      pollRef.current = undefined;
    }
  };

  useEffect(
    () => () => {
      runRef.current += 1;
      stopPolling();
    },
    [],
  );

  const resetResult = () => {
    runRef.current += 1;
    stopPolling();
    setResult(null);
    setError(null);
    setOutcome(null);
    setTrack(null);
    setPhase('idle');
  };

  const acceptFile = (next: File | null | undefined) => {
    if (!next) return;
    if (phase !== 'idle') return;
    if (!/\.(zip|tar\.gz|tgz|tar)$/i.test(next.name)) {
      setFile(null);
      setResult(null);
      setOutcome(null);
      setPhase('idle');
      setError({ message: '只接受 .zip / .tar.gz / .tgz / .tar 包', status: 0, code: 'bad_extension' });
      return;
    }
    if (next.size > MAX_BYTES) {
      setFile(null);
      setResult(null);
      setOutcome(null);
      setPhase('idle');
      setError({ message: '更新包超过 256 MiB', status: 413, code: 'payload_too_large' });
      return;
    }
    setFile(next);
  };

  const switchKind = (next: UpdateUploadKind) => {
    setKind(next);
    resetResult();
  };

  const finishTracking = (trackKind: UpdateUploadKind, v: VersionInfo) => {
    stopPolling();
    setTrack(null);
    setPhase('idle');
    if (v.state === 'rolled_back') {
      setOutcome({ kind: 'rolled_back', reason: (v.last_error || '').trim() || '新版本启动失败，已回滚到旧版本' });
    } else if (v.state === 'failed') {
      setOutcome({ kind: 'failed', reason: (v.last_error || '').trim() || '更新失败，保留当前版本运行' });
    } else {
      setOutcome({ kind: 'updated', version: v.current_version || undefined });
    }
    void trackKind;
  };

  const startTracking = (run: number, trackKind: UpdateUploadKind, state: VersionState, stage: UpdateStage) => {
    setPhase('tracking');
    setTrack({ kind: trackKind, state, stage, reconnecting: false });
    const tick = async () => {
      if (run !== runRef.current) return;
      try {
        const res = await api.version();
        if (run !== runRef.current) return;
        const v = res.version;
        if (v.state === 'installing' || v.stage !== '') {
          setTrack({ kind: trackKind, state: v.state, stage: v.stage, reconnecting: false });
          pollRef.current = window.setTimeout(tick, 1000);
          return;
        }
        finishTracking(trackKind, v);
      } catch (e) {
        if (run !== runRef.current) return;
        const err = e instanceof ApiError ? e : null;
        const transient = !err || err.status === 0 || err.status >= 500;
        if (transient) {
          // 服务端更新会重启控制台：轮询失败不报红，切到重启重连态继续重试
          setTrack((t) =>
            t
              ? { ...t, reconnecting: true, stage: t.kind === 'server' ? 'restarting' : t.stage }
              : t,
          );
          pollRef.current = window.setTimeout(tick, 1000);
          return;
        }
        stopPolling();
        setTrack(null);
        setPhase('idle');
        setError({ message: err.message, status: err.status, code: err.code });
      }
    };
    pollRef.current = window.setTimeout(tick, 1000);
  };

  const upload = async () => {
    if (!file || phase !== 'idle') return;
    stopPolling();
    const run = ++runRef.current;
    setResult(null);
    setError(null);
    setOutcome(null);
    setTrack(null);
    setPhase('uploading');
    try {
      const res = await api.uploadUpdate(kind, file);
      if (run !== runRef.current) return;
      const up = res.upload;
      setResult(up);
      if (up.triggered === false && up.warning) {
        setPhase('idle');
        return;
      }
      if (up.stage || up.state === 'installing') {
        startTracking(run, kind, up.state, up.stage);
        return;
      }
      setPhase('idle');
      if (up.state === 'rolled_back') setOutcome({ kind: 'rolled_back', reason: up.note || '新版本启动失败，已回滚到旧版本' });
      else if (up.state === 'failed') setOutcome({ kind: 'failed', reason: up.note || '更新失败，保留当前版本运行' });
      else setOutcome({ kind: 'updated', version: up.version });
    } catch (e) {
      if (run !== runRef.current) return;
      const err = e instanceof ApiError ? e : null;
      setError({
        message: err?.message || '上传失败，请稍后再试',
        status: err?.status ?? 0,
        code: err?.code ?? 'unknown',
      });
      setPhase('idle');
    }
  };

  const busy = phase === 'uploading' || phase === 'tracking';
  const errorCopy = error ? describeUploadError(error) : null;
  const skippedList = result?.skipped ?? [];
  const hasPush = result !== null && (result.pushed !== undefined || skippedList.length > 0);
  const isWarningResult = result !== null && result.triggered === false && !!result.warning;
  const noOnlineClient =
    result !== null && result.kind === 'client' && (result.pushed ?? 0) === 0 && skippedList.length > 0;
  const offlineSkipCount = skippedList.filter((s) => s.reason === 'offline').length;
  const allSkippedOffline = skippedList.length > 0 && offlineSkipCount === skippedList.length;
  const toneClass =
    outcome?.kind === 'failed'
      ? ' is-error'
      : outcome?.kind === 'rolled_back' || isWarningResult || noOnlineClient
        ? ' is-warning'
        : '';
  const resultVersion = outcome?.kind === 'updated' && outcome.version ? outcome.version : result?.version;

  const steps = stepsFor(track?.kind ?? kind);
  const activeStep = phase === 'tracking' && track ? stepIndex(track.kind, track.stage) : 0;
  const showProgress = phase === 'uploading' || phase === 'tracking';

  let headIcon = <CheckCircle2 size={15} />;
  let headText = '已触发更新';
  if (outcome?.kind === 'rolled_back') {
    headIcon = <AlertTriangle size={15} />;
    headText = '已回滚';
  } else if (outcome?.kind === 'failed') {
    headIcon = <AlertTriangle size={15} />;
    headText = '更新失败';
  } else if (isWarningResult) {
    headIcon = <AlertTriangle size={15} />;
    headText = '包已保存，暂未触发更新';
  } else if (noOnlineClient) {
    headIcon = <AlertTriangle size={15} />;
    headText = '包已保存';
  } else if (outcome?.kind === 'updated') {
    headText =
      result?.kind === 'client'
        ? '已下发更新'
        : `已更新${outcome.version ? `到 ${outcome.version}` : ''}`;
  }

  return (
    <div className="upload-panel">
      {inContainer && (
        <div className="upload-container-note" role="note">
          Server 端运行在容器里：自更新只影响当前容器，重建后会回到镜像版本；长期更新请拉新镜像并重建容器
        </div>
      )}
      <div className="upload-grid">
        <div className="upload-controls">
          <div className="seg upload-target" role="radiogroup" aria-label="更新目标">
            {(
              [
                { value: 'server', label: '本机服务端' },
                { value: 'client', label: '在线客户端' },
              ] as const
            ).map((opt) => (
              <button
                key={opt.value}
                type="button"
                role="radio"
                aria-checked={kind === opt.value}
                className={`seg-btn${kind === opt.value ? ' active' : ''}`}
                onClick={() => switchKind(opt.value)}
                disabled={busy}
              >
                {opt.label}
              </button>
            ))}
          </div>

          <div
            className={`upload-drop${dragging ? ' is-dragging' : ''}${busy ? ' is-disabled' : ''}`}
            role="button"
            tabIndex={0}
            onClick={() => fileRef.current?.click()}
            onKeyDown={(e) => {
              if (e.key === 'Enter' || e.key === ' ') {
                e.preventDefault();
                fileRef.current?.click();
              }
            }}
            onDragOver={(e) => {
              e.preventDefault();
              setDragging(true);
            }}
            onDragLeave={() => setDragging(false)}
            onDrop={(e) => {
              e.preventDefault();
              setDragging(false);
              acceptFile(e.dataTransfer.files?.[0]);
            }}
            aria-label="选择或拖入更新包"
          >
            {file ? <FileArchive size={20} className="upload-drop-icon" /> : <Upload size={20} className="upload-drop-icon" />}
            <span className="upload-drop-main">{file ? file.name : '点击选择，或把包拖到这里'}</span>
            <span className="upload-drop-sub">
              {file ? formatBytes(file.size) : '.zip / .tar.gz / .tgz / .tar，最大 256 MiB'}
            </span>
            <input
              ref={fileRef}
              type="file"
              accept={ACCEPT}
              className="sr-only"
              onChange={(e) => {
                acceptFile(e.target.files?.[0]);
                e.target.value = '';
              }}
            />
          </div>

          <div className="upload-actions">
            <button type="button" className="btn btn-primary btn-sm" onClick={() => void upload()} disabled={!file || busy}>
              {busy && <span className="spinner" />}
              {phase === 'uploading' ? '上传中…' : phase === 'tracking' ? '处理中…' : '上传并校验'}
            </button>
            <span className="upload-hint">服务端只能用服务端包，客户端只能用客户端包；传错会当场拒绝。</span>
          </div>
        </div>

        <div className="upload-side" aria-live="polite">
          {showProgress && (
            <div className="upload-progress">
              <div className="upload-steps">
                {steps.map((label, i) => (
                  <span
                    key={label}
                    className={`upload-step${i < activeStep ? ' is-done' : i === activeStep ? ' is-active' : ''}`}
                  >
                    {label}
                  </span>
                ))}
              </div>
              {phase === 'tracking' && track?.reconnecting ? (
                <div className="upload-restarting" role="status">
                  <span className="spinner" />
                  <b>
                    {track.kind === 'server'
                      ? 'Server 端正在重启，页面会短暂断开，自动重连中…'
                      : '控制台连接中断，正在重试…'}
                  </b>
                </div>
              ) : phase === 'tracking' && track?.stage ? (
                <p className="upload-stage-text">
                  <span className="spinner" />
                  {STAGE_TEXT[track.stage]}
                </p>
              ) : phase === 'uploading' ? (
                <p className="upload-stage-text">
                  <span className="spinner" />
                  正在上传安装包
                </p>
              ) : null}
            </div>
          )}

          {error && errorCopy && (
            <div className="upload-error" role="alert">
              <AlertTriangle size={15} className="upload-state-icon" />
              <div className="upload-error-body">
                <b className="upload-error-context">{errorCopy.title}</b>
                {errorCopy.detail && <small className="upload-error-detail">{errorCopy.detail}</small>}
              </div>
            </div>
          )}

          {result && !busy && (
            <div className={`upload-result${toneClass}`}>
              <div className="upload-result-head">
                {headIcon}
                {headText}
              </div>
              <dl className="upload-facts">
                <div>
                  <dt>种类</dt>
                  <dd>{result.kind === 'server' ? '服务端包' : '客户端包'}</dd>
                </div>
                <div>
                  <dt>版本</dt>
                  <dd className="mono">{resultVersion}</dd>
                </div>
                <div>
                  <dt>目标平台</dt>
                  <dd className="mono">{result.target}</dd>
                </div>
                <div>
                  <dt>大小</dt>
                  <dd className="mono">{formatBytes(result.size)}</dd>
                </div>
                <div className="upload-fact-wide">
                  <dt>SHA256</dt>
                  <dd className="mono">{result.sha256.slice(0, 12)}…</dd>
                </div>
              </dl>
              {result.kind === 'client' && hasPush && (
                <div className="upload-push">
                  <p>
                    {noOnlineClient
                      ? allSkippedOffline
                        ? `包已保存，${offlineSkipCount} 台离线，上线后再点一次下发`
                        : '包已保存，没有可下发的客户端'
                      : `已推给 ${result.pushed ?? 0} 台在线客户端`}
                  </p>
                  {skippedList.length > 0 && (
                    <ul className="upload-skip-list">
                      {skippedList.map((s) => (
                        <li key={s.id}>
                          {skipClientLabel(s)}：{describeSkipReason(s)}
                        </li>
                      ))}
                    </ul>
                  )}
                </div>
              )}
              {outcome?.kind === 'rolled_back' && (
                <p className="upload-result-reason">原因：{outcome.reason}</p>
              )}
              {outcome?.kind === 'failed' && (
                <p className="upload-result-reason">原因：{outcome.reason}</p>
              )}
              {isWarningResult && (
                <>
                  <p className="upload-warning">update_base_url 不可达，客户端暂时收不到更新指令，包已保存。</p>
                  <small className="upload-warning-raw">{result.warning}</small>
                  <p className="upload-result-note">
                    请到「更新」里把 update_base_url 改成客户端能访问的地址（例如 http://192.168.x.x:8080）后重新上传或下发；包本身没问题。
                  </p>
                </>
              )}
              {outcome?.kind === 'updated' && result.kind === 'server' && (
                <p className="upload-result-note">新版本已生效，控制台已恢复连接。</p>
              )}
              {outcome?.kind === 'updated' && result.kind === 'client' && !noOnlineClient && (
                <p className="upload-result-note">已向在线客户端下发更新指令。</p>
              )}
              {!outcome && !isWarningResult && result.kind === 'server' && (
                <p className="upload-result-note">已触发服务端更新，控制台会短暂断开后自动恢复</p>
              )}
              {!outcome && !isWarningResult && result.kind === 'client' && !hasPush && (
                <p className="upload-result-note">已向在线客户端下发更新指令</p>
              )}
            </div>
          )}

          {!busy && !result && !error && (
            <div className="upload-idle">
              {kind === 'server'
                ? '上传服务端包后会自动触发本机更新；更新期间控制台会短暂断开。'
                : '上传客户端包后会给所有在线客户端下发更新指令。'}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
