import { useEffect, useRef } from 'react';
import type { ReactNode } from 'react';
import { createPortal } from 'react-dom';
import { X } from 'lucide-react';
import { useOverlay } from '../lib/useOverlay';

interface DrawerProps {
  open: boolean;
  title: ReactNode;
  subtitle?: ReactNode;
  onClose: () => void;
  children: ReactNode;
  footer?: ReactNode;
  width?: number;
}

/** 右侧抽屉：用于隧道这类字段较多的表单 */
export function Drawer({ open, title, subtitle, onClose, children, footer, width = 600 }: DrawerProps) {
  const panelRef = useRef<HTMLElement>(null);
  useOverlay(open, onClose);

  useEffect(() => {
    if (!open) return;
    panelRef.current?.querySelector<HTMLElement>('input, select, textarea, button')?.focus();
  }, [open]);

  if (!open) return null;

  return createPortal(
    <div
      className="drawer-backdrop"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <aside className="drawer" style={{ ['--drawer-w' as string]: `${width}px` }} role="dialog" aria-modal="true" ref={panelRef}>
        <header className="drawer-head">
          <div style={{ minWidth: 0 }}>
            <div className="modal-title">{title}</div>
            {subtitle && <div className="modal-sub">{subtitle}</div>}
          </div>
          <button type="button" className="btn btn-icon" style={{ marginLeft: 'auto' }} onClick={onClose} aria-label="关闭">
            <X size={16} />
          </button>
        </header>
        <div className="drawer-body">{children}</div>
        {footer && <div className="drawer-foot">{footer}</div>}
      </aside>
    </div>,
    document.body,
  );
}
