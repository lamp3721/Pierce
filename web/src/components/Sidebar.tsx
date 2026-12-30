import { NavLink } from 'react-router-dom';
import { LayoutDashboard, MonitorSmartphone, ShieldCheck, Waypoints, Waves } from 'lucide-react';

export const NAV_ITEMS = [
  { to: '/', label: '概览', icon: LayoutDashboard, end: true },
  { to: '/clients', label: '客户端', icon: MonitorSmartphone, end: false },
  { to: '/tunnels', label: '隧道', icon: Waypoints, end: false },
  { to: '/certs', label: '证书', icon: ShieldCheck, end: false },
];

interface SidebarProps {
  open: boolean;
  onNavigate: () => void;
}

export function Sidebar({ open, onNavigate }: SidebarProps) {
  return (
    <aside className={`sidebar${open ? ' open' : ''}`}>
      <div className="brand">
        <span className="brand-logo">
          <Waves size={19} strokeWidth={2.2} />
        </span>
        <span className="brand-text">
          <span className="brand-name">Pierce</span>
          <span className="brand-sub">Console</span>
        </span>
      </div>

      <nav className="nav">
        <div className="nav-section">管理</div>
        {NAV_ITEMS.map((item) => (
          <NavLink
            key={item.to}
            to={item.to}
            end={item.end}
            onClick={onNavigate}
            className={({ isActive }) => `nav-item${isActive ? ' active' : ''}`}
          >
            <item.icon size={16} strokeWidth={1.9} />
            {item.label}
          </NavLink>
        ))}
      </nav>

      <div className="sidebar-foot">
        <div className="foot-row">
          <span>控制面</span>
          <span className="mono">pierced</span>
        </div>
        <div className="foot-row">
          <span>版本</span>
          <span className="mono">v1</span>
        </div>
      </div>
    </aside>
  );
}
