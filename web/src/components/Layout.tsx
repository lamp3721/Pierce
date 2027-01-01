import { useEffect, useState } from 'react';
import { Link, NavLink, Outlet, useLocation } from 'react-router-dom';
import {
  FlaskConical,
  LayoutDashboard,
  LogOut,
  Menu,
  MonitorSmartphone,
  ScrollText,
  Settings,
  ShieldCheck,
  Waves,
  Waypoints,
} from 'lucide-react';
import { Sidebar } from './Sidebar';
import { StatusDot } from './StatusDot';
import { EventsProvider, useEvents } from '../lib/events';
import { api, getStoredUser, isMockActive } from '../lib/api';

const PAGE_META: Record<string, { title: string; crumb: string }> = {
  '/': { title: '概览', crumb: '实时监控' },
  '/clients': { title: '客户端', crumb: '接入管理' },
  '/tunnels': { title: '隧道', crumb: '路由配置' },
  '/certs': { title: '证书', crumb: 'TLS 证书' },
  '/logs': { title: '日志', crumb: '运行输出' },
  '/settings': { title: '设置', crumb: '系统配置' },
};

/** 手机端底部固定 tab：5 个主入口均分（设置走顶栏齿轮） */
const MOBILE_TABS = [
  { to: '/', label: '概览', icon: LayoutDashboard, end: true },
  { to: '/clients', label: '客户端', icon: MonitorSmartphone, end: false },
  { to: '/tunnels', label: '隧道', icon: Waypoints, end: false },
  { to: '/certs', label: '证书', icon: ShieldCheck, end: false },
  { to: '/logs', label: '日志', icon: ScrollText, end: false },
];

interface LayoutProps {
  onLogout: () => void;
}

export function Layout({ onLogout }: LayoutProps) {
  return (
    <EventsProvider>
      <LayoutInner onLogout={onLogout} />
    </EventsProvider>
  );
}

function LayoutInner({ onLogout }: LayoutProps) {
  const [navOpen, setNavOpen] = useState(false);
  const [mock, setMock] = useState(false);
  const { pathname } = useLocation();
  const { status } = useEvents();
  const user = getStoredUser();

  useEffect(() => {
    // 校验会话有效性；401 由统一处理跳转登录
    api.me().catch(() => {});
    isMockActive()
      .then(setMock)
      .catch(() => {});
  }, []);

  useEffect(() => {
    setNavOpen(false);
  }, [pathname]);

  const meta = PAGE_META[pathname] ?? { title: 'Pierce', crumb: '' };
  const live =
    status === 'connected'
      ? { state: 'on' as const, text: '实时连接' }
      : status === 'connecting'
        ? { state: 'warn' as const, text: '连接中…' }
        : { state: 'err' as const, text: '重连中…' };

  return (
    <div className="app-shell">
      <Sidebar open={navOpen} onNavigate={() => setNavOpen(false)} />
      {navOpen && <div className="sidebar-backdrop" onClick={() => setNavOpen(false)} />}

      <div className="main">
        <header className="topbar">
          <button type="button" className="icon-btn menu-btn" onClick={() => setNavOpen(true)} aria-label="打开导航">
            <Menu size={18} />
          </button>
          <span className="topbar-brand" aria-hidden>
            <span className="brand-logo brand-logo--sm">
              <Waves size={15} strokeWidth={2.2} />
            </span>
            <span>Pierce</span>
          </span>
          <div className="topbar-title">{meta.title}</div>
          <span className="topbar-crumb">/ {meta.crumb}</span>
          <div className="topbar-right topbar-right--desktop">
            <span className="live-pill" title="SSE /api/events 实时推送">
              <StatusDot state={live.state} />
              {live.text}
            </span>
            <span className="pill pill--accent">{user?.username ?? 'admin'}</span>
            <button type="button" className="btn btn-ghost btn-sm" onClick={onLogout}>
              <LogOut size={14} />
              退出
            </button>
          </div>
          <div className="topbar-right topbar-right--mobile">
            <Link to="/settings" className="icon-btn" aria-label="设置">
              <Settings size={17} />
            </Link>
            <button type="button" className="icon-btn" onClick={onLogout} aria-label="退出登录">
              <LogOut size={17} />
            </button>
          </div>
        </header>

        <main className="content">
          {mock && (
            <div className="banner">
              <FlaskConical size={15} />
              演示数据：未检测到控制面 API（/api/health），当前为 dev mock 预览模式。
            </div>
          )}
          <Outlet />
        </main>
      </div>

      <nav className="tabbar" aria-label="主导航">
        {MOBILE_TABS.map((item) => (
          <NavLink
            key={item.to}
            to={item.to}
            end={item.end}
            className={({ isActive }) => `tab-item${isActive ? ' active' : ''}`}
          >
            <item.icon size={19} strokeWidth={1.9} />
            <span>{item.label}</span>
          </NavLink>
        ))}
      </nav>
    </div>
  );
}
