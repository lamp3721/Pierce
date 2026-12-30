import { createContext, useContext, useEffect, useState } from 'react';
import type { ReactNode } from 'react';
import { api, subscribeEvents } from './api';
import type { SseStatus } from './api';
import type { Overview } from './types';

interface EventsState {
  overview: Overview | null;
  status: SseStatus;
  lastUpdate: number | null;
}

const EventsContext = createContext<EventsState>({ overview: null, status: 'connecting', lastUpdate: null });

/** 全局唯一的一条 /api/events 订阅：概览页与顶栏状态灯共用 */
export function EventsProvider({ children }: { children: ReactNode }) {
  const [overview, setOverview] = useState<Overview | null>(null);
  const [status, setStatus] = useState<SseStatus>('connecting');
  const [lastUpdate, setLastUpdate] = useState<number | null>(null);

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

    const stop = subscribeEvents(
      (o) => {
        if (!alive) return;
        setOverview(o);
        setLastUpdate(Date.now());
      },
      (s) => {
        if (alive) setStatus(s);
      },
    );

    return () => {
      alive = false;
      stop();
    };
  }, []);

  return <EventsContext.Provider value={{ overview, status, lastUpdate }}>{children}</EventsContext.Provider>;
}

export function useEvents(): EventsState {
  return useContext(EventsContext);
}
