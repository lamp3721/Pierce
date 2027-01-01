import type { ReactNode } from 'react';
import { Inbox } from 'lucide-react';

export interface Column<T> {
  key: string;
  title: ReactNode;
  render?: (row: T, index: number) => ReactNode;
  align?: 'left' | 'right' | 'center';
  width?: string | number;
  className?: string;
}

interface TableProps<T> {
  columns: Column<T>[];
  rows: T[];
  rowKey: (row: T, index: number) => string;
  loading?: boolean;
  emptyText?: ReactNode;
  skeletonRows?: number;
  /** 有错误提示时不再显示空状态，避免 error 与 empty 同时出现 */
  hideEmpty?: boolean;
}

export function Table<T>({ columns, rows, rowKey, loading, emptyText = '暂无数据', skeletonRows = 3, hideEmpty }: TableProps<T>) {
  const alignClass = (align?: 'left' | 'right' | 'center') =>
    align === 'right' ? 'align-right' : align === 'center' ? 'align-center' : undefined;

  return (
    <div className="table-wrap">
      <table className="data-table">
        <thead>
          <tr>
            {columns.map((col) => (
              <th key={col.key} className={alignClass(col.align)} style={col.width ? { width: col.width } : undefined}>
                {col.title}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {loading &&
            Array.from({ length: skeletonRows }).map((_, i) => (
              <tr key={`sk-${i}`}>
                {columns.map((col) => (
                  <td key={col.key}>
                    <div className="skeleton" style={{ width: col.align === 'right' ? '60%' : '80%', marginLeft: col.align === 'right' ? 'auto' : undefined }} />
                  </td>
                ))}
              </tr>
            ))}
          {!loading &&
            rows.map((row, i) => (
              <tr key={rowKey(row, i)}>
                {columns.map((col) => (
                  <td key={col.key} className={`${alignClass(col.align) ?? ''} ${col.className ?? ''}`.trim() || undefined}>
                    {col.render ? col.render(row, i) : String((row as Record<string, unknown>)[col.key] ?? '')}
                  </td>
                ))}
              </tr>
            ))}
        </tbody>
      </table>
      {!loading && !hideEmpty && rows.length === 0 && (
        <div className="table-empty">
          <Inbox size={26} strokeWidth={1.5} />
          <span>{emptyText}</span>
        </div>
      )}
    </div>
  );
}
