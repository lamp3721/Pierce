import { useCallback, useEffect, useRef, useState } from 'react';
import type { Dispatch, SetStateAction } from 'react';
import { ApiError } from './errors';

export interface Loader<T> {
  data: T | null;
  loading: boolean;
  error: string;
  /** silent=true 时不显示骨架屏（用于轮询/后台刷新） */
  reload: (silent?: boolean) => Promise<void>;
  setData: Dispatch<SetStateAction<T | null>>;
}

/**
 * 页面级数据加载：统一的 loading / error 文案，可选轮询。
 * fetcher 每次渲染可以是新函数（内部用 ref 保存，不会重复触发）。
 */
export function useLoader<T>(fetcher: () => Promise<T>, errorText: string, pollMs?: number): Loader<T> {
  const [data, setData] = useState<T | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const fetcherRef = useRef(fetcher);
  fetcherRef.current = fetcher;

  const reload = useCallback(
    async (silent = false) => {
      if (!silent) setLoading(true);
      try {
        const res = await fetcherRef.current();
        setData(res);
        setError('');
      } catch (e) {
        // 保留已有数据，仅提示错误（轮询失败时页面不清空）
        setError(e instanceof ApiError ? e.message : errorText);
      } finally {
        if (!silent) setLoading(false);
      }
    },
    [errorText],
  );

  useEffect(() => {
    void reload();
    if (!pollMs) return;
    const timer = window.setInterval(() => void reload(true), pollMs);
    return () => window.clearInterval(timer);
  }, [reload, pollMs]);

  return { data, loading, error, reload, setData };
}
