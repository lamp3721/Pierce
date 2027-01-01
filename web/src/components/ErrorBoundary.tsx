import { Component, type ErrorInfo, type ReactNode } from 'react';

interface ErrorBoundaryProps {
  children: ReactNode;
}

interface ErrorBoundaryState {
  error: Error | null;
}

function summarize(error: Error | null): string {
  if (!error) return '未知错误';
  return String(error.message || error).slice(0, 200);
}

/** 渲染期异常兜底：不依赖应用 CSS，显示同风格内联面板，避免整树卸载成白屏 */
export class ErrorBoundary extends Component<ErrorBoundaryProps, ErrorBoundaryState> {
  state: ErrorBoundaryState = { error: null };

  static getDerivedStateFromError(error: Error): ErrorBoundaryState {
    return { error };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    console.error('界面渲染出错：', error, info.componentStack);
  }

  private retry = () => {
    this.setState({ error: null });
  };

  render() {
    const { error } = this.state;
    if (!error) return this.props.children;

    return (
      <div className="pierce-fallback" role="alert">
        <div className="pierce-fallback-card">
          <h1 className="pierce-fallback-title">界面出错了</h1>
          <p className="pierce-fallback-reason">渲染时发生异常</p>
          <pre className="pierce-fallback-detail">{summarize(error)}</pre>
          <p className="pierce-fallback-desc">通常是页面刚更新或遇到临时异常，刷新页面即可恢复。</p>
          <div className="pierce-fallback-actions">
            <button type="button" className="pierce-fallback-btn" onClick={() => window.location.reload()}>
              刷新页面
            </button>
            <button type="button" className="pierce-fallback-btn pierce-fallback-btn--secondary" onClick={this.retry}>
              重试
            </button>
          </div>
        </div>
      </div>
    );
  }
}
