import { createContext, useContext, useEffect, useState } from 'react';
import type { ReactNode } from 'react';
import { api, subscribeEvents } from './api';
import type { SseStatus } from './api';
import type { Overview, VersionInfo } from './types';

interface EventsState {
  overview: Overview | null;
  status: SseStatus;
  lastUpdate: number | null;
  /** 版本 / 自动更新状态；页面挂载时先 GET，之后由 SSE 的 version 事件与定时轮询刷新 */
  version: VersionInfo | null;
}

const EventsContext = createContext<EventsState>({
  overview: null,
  status: 'connecting',
  lastUpdate: null,
  version: null,
});

/** 全局唯一的一条 /api/events 订阅：概览页与顶栏状态灯共用 */
export function EventsProvider({ children }: { children: ReactNode }) {
  const [overview, setOverview] = useState<Overview | null>(null);
  const [status, setStatus] = useState<SseStatus>('connecting');
  const [lastUpdate, setLastUpdate] = useState<number | null>(null);
  const [version, setVersion] = useState<VersionInfo | null>(null);

  useEffect(() => {
    let alive = true;

    api
      .overview()
      .then((o) => {
        if (!alive) return;
        setOverview((prev) => prev ?? o);
        setLastUpdate(Date.now());
      })
      .catch(() => {
        /* 错误由 SSE 状态与页面提示呈现 */
      });

    const loadVersion = () => {
      api
        .version()
        .then((res) => {
          if (alive) setVersion(res.version);
        })
        .catch(() => {
          /* 版本接口不可用时保持上次值，不打扰页面 */
        });
    };
    loadVersion();
    // 后端若只在 SSE 推 version，这里也做兜底轮询（30s）
    const versionTimer = window.setInterval(loadVersion, 30_000);

    const stop = subscribeEvents(
      (o) => {
        if (!alive) return;
        setOverview(o);
        setLastUpdate(Date.now());
      },
      (s) => {
        if (alive) setStatus(s);
      },
      (v) => {
        if (alive) setVersion(v);
      },
    );

    return () => {
      alive = false;
      window.clearInterval(versionTimer);
      stop();
    };
  }, []);

  return (
    <EventsContext.Provider value={{ overview, status, lastUpdate, version }}>{children}</EventsContext.Provider>
  );
}

export function useEvents(): EventsState {
  return useContext(EventsContext);
}
