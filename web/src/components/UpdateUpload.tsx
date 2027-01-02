import { useRef, useState } from 'react';
import { AlertTriangle, CheckCircle2, FileArchive, Upload } from 'lucide-react';
import { api } from '../lib/api';
import { ApiError } from '../lib/errors';
import { formatBytes } from '../lib/format';
import type { UpdateUpload, UpdateUploadKind } from '../lib/types';

const MAX_BYTES = 256 * 1024 * 1024;
const ACCEPT = '.zip,.tar.gz,.tgz,.tar';

type Phase = 'idle' | 'uploading' | 'validating' | 'done';

type UploadError = { message: string; status: number; code: string };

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

/** 设置页「从文件更新」：选择服务端/客户端目标并上传 zip / tar.gz 包 */
export function UpdateUploadPanel() {
  const [kind, setKind] = useState<UpdateUploadKind>('server');
  const [file, setFile] = useState<File | null>(null);
  const [phase, setPhase] = useState<Phase>('idle');
  const [dragging, setDragging] = useState(false);
  const [result, setResult] = useState<UpdateUpload | null>(null);
  const [error, setError] = useState<{ message: string; status: number; code: string } | null>(null);
  const fileRef = useRef<HTMLInputElement>(null);

  const resetResult = () => {
    setResult(null);
    setError(null);
    setPhase('idle');
  };

  const acceptFile = (next: File | null | undefined) => {
    if (!next) return;
    if (!/\.(zip|tar\.gz|tgz|tar)$/i.test(next.name)) {
      setFile(null);
      setResult(null);
      setPhase('idle');
      setError({ message: '只接受 .zip / .tar.gz / .tgz / .tar 包', status: 0, code: 'bad_extension' });
      return;
    }
    if (next.size > MAX_BYTES) {
      setFile(null);
      setResult(null);
      setPhase('idle');
      setError({ message: '更新包超过 256 MiB', status: 413, code: 'payload_too_large' });
      return;
    }
    setFile(next);
    resetResult();
  };

  const switchKind = (next: UpdateUploadKind) => {
    setKind(next);
    setResult(null);
    setError(null);
    setPhase('idle');
  };

  const upload = async () => {
    if (!file || phase === 'uploading' || phase === 'validating') return;
    setResult(null);
    setError(null);
    setPhase('uploading');
    const timer = window.setTimeout(() => {
      setPhase((p) => (p === 'uploading' ? 'validating' : p));
    }, 650);
    try {
      const res = await api.uploadUpdate(kind, file);
      setResult(res.upload);
      setPhase('done');
    } catch (e) {
      const err = e instanceof ApiError ? e : null;
      setError({
        message: err?.message || '上传失败，请稍后再试',
        status: err?.status ?? 0,
        code: err?.code ?? 'unknown',
      });
      setPhase('idle');
    } finally {
      window.clearTimeout(timer);
    }
  };

  const busy = phase === 'uploading' || phase === 'validating';
  const errorCopy = error ? describeUploadError(error) : null;
  const hasPush = result !== null && (result.pushed !== undefined || result.skipped !== undefined);

  return (
    <div className="upload-panel">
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
            className={`upload-drop${dragging ? ' is-dragging' : ''}`}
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
              {phase === 'uploading' ? '上传中…' : phase === 'validating' ? '校验中…' : '上传并校验'}
            </button>
            <span className="upload-hint">服务端只能用服务端包，客户端只能用客户端包；传错会当场拒绝。</span>
          </div>
        </div>

        <div className="upload-side" aria-live="polite">
          {busy && (
            <div className="upload-steps">
              <span className={`upload-step${phase === 'uploading' ? ' is-active' : ' is-done'}`}>1 上传</span>
              <span className={`upload-step${phase === 'validating' ? ' is-active' : ''}`}>2 校验</span>
              <span className="upload-step">3 已触发</span>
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

          {result && (
            <div className={`upload-result${result.triggered === false && result.warning ? ' is-warning' : ''}`}>
              <div className="upload-result-head">
                {result.triggered === false && result.warning ? <AlertTriangle size={15} /> : <CheckCircle2 size={15} />}
                {result.triggered === false && result.warning ? '包已保存，暂未触发更新' : '已触发更新'}
              </div>
              <dl className="upload-facts">
                <div>
                  <dt>种类</dt>
                  <dd>{result.kind === 'server' ? '服务端包' : '客户端包'}</dd>
                </div>
                <div>
                  <dt>版本</dt>
                  <dd className="mono">{result.version}</dd>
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
                <p className="upload-push">
                  已推给 {result.pushed ?? 0} 台在线客户端
                  {(result.skipped ?? 0) > 0 ? `，${result.skipped} 台离线（上线后可再点一次）` : ''}
                </p>
              )}
              {result.triggered === false && result.warning ? (
                <>
                  <p className="upload-warning">update_base_url 不可达，客户端暂时收不到更新指令，包已保存。</p>
                  <small className="upload-warning-raw">{result.warning}</small>
                  <p className="upload-result-note">
                    请到「更新」里把 update_base_url 改成客户端能访问的地址（例如 http://192.168.x.x:8080）后重新上传或下发；包本身没问题。
                  </p>
                </>
              ) : result.kind === 'server' ? (
                <p className="upload-result-note">已触发服务端更新，控制台会短暂断开后自动恢复</p>
              ) : !hasPush ? (
                <p className="upload-result-note">已向在线客户端下发更新指令</p>
              ) : null}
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
