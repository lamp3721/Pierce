import type { ReactNode } from 'react';

interface PageHeaderProps {
  title: string;
  desc?: ReactNode;
  actions?: ReactNode;
}

/** 每页唯一的页头：h1 + 一句说明 + 右侧操作区 */
export function PageHeader({ title, desc, actions }: PageHeaderProps) {
  return (
    <header className="page-head">
      <div className="page-head-text">
        <h1>{title}</h1>
        {desc && <p>{desc}</p>}
      </div>
      {actions && <div className="page-actions">{actions}</div>}
    </header>
  );
}
