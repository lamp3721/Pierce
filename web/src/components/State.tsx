import { AlertTriangle, RefreshCw } from 'lucide-react';

/** 统一的加载态：圆点 spinner + 文案 */
export function LoadingState({ text = '加载中…' }: { text?: string }) {
  return (
    <div className="loading-block">
      <span className="spinner" />
      <span>{text}</span>
    </div>
  );
}

/** 页面工具栏统一的「刷新」按钮 */
export function RefreshButton({ onClick, loading }: { onClick: () => void; loading?: boolean }) {
  return (
    <button type="button" className="btn btn-ghost btn-sm" onClick={onClick} disabled={loading}>
      <RefreshCw size={14} />
      刷新
    </button>
  );
}

/** 统一的错误提示条，可选重试按钮 */
export function ErrorBanner({
  message,
  onRetry,
  retrying,
}: {
  message: string;
  onRetry?: () => void;
  retrying?: boolean;
}) {
  if (!message) return null;
  return (
    <div className="banner banner--error" role="alert">
      <AlertTriangle size={15} style={{ flex: '0 0 auto' }} />
      <span style={{ minWidth: 0 }}>{message}</span>
      {onRetry && (
        <button type="button" className="btn btn-sm btn-ghost" style={{ marginLeft: 'auto' }} onClick={onRetry} disabled={retrying}>
          <RefreshCw size={13} />
          重试
        </button>
      )}
    </div>
  );
}
