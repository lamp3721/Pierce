import { useEffect, useRef } from 'react';
import type { ReactNode } from 'react';
import { createPortal } from 'react-dom';
import { AlertTriangle, X } from 'lucide-react';
import { useOverlay } from '../lib/useOverlay';

interface ModalProps {
  open: boolean;
  title: ReactNode;
  subtitle?: ReactNode;
  onClose: () => void;
  children: ReactNode;
  footer?: ReactNode;
  width?: number;
  closeOnBackdrop?: boolean;
  panelClassName?: string;
  backdropClassName?: string;
  /** 关闭后仍保留内容实例（隐藏），用于让内部状态在重新打开时延续 */
  keepMounted?: boolean;
}

export function Modal({
  open,
  title,
  subtitle,
  onClose,
  children,
  footer,
  width = 520,
  closeOnBackdrop = true,
  panelClassName,
  backdropClassName,
  keepMounted = false,
}: ModalProps) {
  const panelRef = useRef<HTMLDivElement>(null);
  useOverlay(open, onClose);

  useEffect(() => {
    if (!open) return;
    const prevFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const panel = panelRef.current;
    if (panel) {
      // 优先聚焦首个表单控件，没有输入项时才落到按钮（避免焦点跑到右上角关闭按钮）
      const first = panel.querySelector<HTMLElement>('input, textarea, select') ?? panel.querySelector<HTMLElement>('button');
      first?.focus();
    }
    return () => {
      // 关闭后把焦点还给触发元素
      if (prevFocus && document.contains(prevFocus)) prevFocus.focus();
    };
  }, [open]);

  if (!open && !keepMounted) return null;

  return createPortal(
    <div
      className={`modal-backdrop${backdropClassName ? ` ${backdropClassName}` : ''}`}
      style={!open ? { display: 'none' } : undefined}
      aria-hidden={!open}
      onMouseDown={(e) => {
        if (closeOnBackdrop && e.target === e.currentTarget) onClose();
      }}
    >
      <div
        className={`modal${panelClassName ? ` ${panelClassName}` : ''}`}
        style={{ ['--modal-w' as string]: `${width}px` }}
        role="dialog"
        aria-modal="true"
        ref={panelRef}
      >
        <div className="modal-head">
          <div style={{ minWidth: 0 }}>
            <div className="modal-title">{title}</div>
            {subtitle && <div className="modal-sub">{subtitle}</div>}
          </div>
          <button type="button" className="btn-icon btn" style={{ marginLeft: 'auto' }} onClick={onClose} aria-label="关闭">
            <X size={16} />
          </button>
        </div>
        <div className="modal-body">{children}</div>
        {footer && <div className="modal-foot">{footer}</div>}
      </div>
    </div>,
    document.body,
  );
}

interface ConfirmDialogProps {
  open: boolean;
  title: string;
  message: ReactNode;
  confirmText?: string;
  busy?: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}

export function ConfirmDialog({ open, title, message, confirmText = '确认删除', busy, onConfirm, onCancel }: ConfirmDialogProps) {
  return (
    <Modal
      open={open}
      title={
        <span className="inline">
          <AlertTriangle size={16} style={{ color: 'var(--warn)' }} />
          {title}
        </span>
      }
      onClose={onCancel}
      width={420}
      footer={
        <>
          <button type="button" className="btn btn-ghost" onClick={onCancel} disabled={busy}>
            取消
          </button>
          <button type="button" className="btn btn-danger" onClick={onConfirm} disabled={busy}>
            {busy && <span className="spinner" />}
            {confirmText}
          </button>
        </>
      }
    >
      <div style={{ color: 'var(--text-dim)', fontSize: 13 }}>{message}</div>
    </Modal>
  );
}
