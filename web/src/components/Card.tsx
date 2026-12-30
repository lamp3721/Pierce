import type { ReactNode } from 'react';

interface CardProps {
  title?: ReactNode;
  subtitle?: ReactNode;
  actions?: ReactNode;
  children: ReactNode;
  /** body 不加内边距（表格等） */
  flush?: boolean;
  footer?: ReactNode;
  className?: string;
}

export function Card({ title, subtitle, actions, children, flush, footer, className }: CardProps) {
  return (
    <section className={`card${className ? ` ${className}` : ''}`}>
      {(title || actions) && (
        <header className="card-head">
          <div>
            {title && <div className="card-title">{title}</div>}
            {subtitle && <div className="card-sub">{subtitle}</div>}
          </div>
          {actions && <div className="card-actions">{actions}</div>}
        </header>
      )}
      <div className={flush ? 'card-body flush' : 'card-body'}>{children}</div>
      {footer}
    </section>
  );
}

interface StatCardProps {
  label: string;
  icon?: ReactNode;
  value?: ReactNode;
  unit?: string;
  meta?: ReactNode;
  /** 自定义主体（例如上下行双值） */
  children?: ReactNode;
}

export function StatCard({ label, icon, value, unit, meta, children }: StatCardProps) {
  return (
    <div className="stat-card">
      <div className="stat-top">
        {icon && <span className="stat-icon">{icon}</span>}
        <span>{label}</span>
      </div>
      {children ?? (
        <div className="stat-value">
          {value}
          {unit && <span className="unit">{unit}</span>}
        </div>
      )}
      {meta && <div className="stat-meta">{meta}</div>}
    </div>
  );
}
