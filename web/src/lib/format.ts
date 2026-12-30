const pad = (n: number) => String(n).padStart(2, '0');

export function formatBytes(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return '0 B';
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  let v = n;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v >= 100 || i === 0 ? v.toFixed(0) : v.toFixed(1)} ${units[i]}`;
}

export function formatBps(n: number): string {
  return `${formatBytes(n)}/s`;
}

export function formatDuration(sec: number): string {
  if (!Number.isFinite(sec) || sec < 0) return '-';
  const d = Math.floor(sec / 86400);
  const h = Math.floor((sec % 86400) / 3600);
  const m = Math.floor((sec % 3600) / 60);
  const s = Math.floor(sec % 60);
  if (d > 0) return `${d}天 ${h}时 ${m}分`;
  if (h > 0) return `${h}时 ${m}分`;
  if (m > 0) return `${m}分 ${s}秒`;
  return `${s}秒`;
}

/** 秒或毫秒时间戳 → 本地日期时间 (YYYY-MM-DD HH:mm) */
export function formatDate(ts: number | null | undefined, withSeconds = false): string {
  if (ts == null || ts <= 0) return '-';
  const ms = ts < 1e12 ? ts * 1000 : ts;
  const d = new Date(ms);
  const base = `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
  return withSeconds ? `${base}:${pad(d.getSeconds())}` : base;
}

export function formatClock(ts: number): string {
  const ms = ts < 1e12 ? ts * 1000 : ts;
  const d = new Date(ms);
  return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

export function formatNumber(n: number): string {
  return new Intl.NumberFormat('zh-CN').format(Math.round(n || 0));
}

/** 相对当前时间的剩余天数（负数表示已过期） */
export function daysUntil(ts: number | null | undefined): number | null {
  if (ts == null || ts <= 0) return null;
  const ms = ts < 1e12 ? ts * 1000 : ts;
  return Math.floor((ms - Date.now()) / 86400000);
}
