/** 版本号归一化：去两端空白与 v 前缀，分段数字去前导零，非数字段忽略大小写 */
export function normVersion(raw: string | null | undefined): string {
  const s = (raw ?? '').trim().replace(/^v/i, '').trim();
  if (!s) return '';
  return s
    .split('.')
    .map((seg) => {
      const t = seg.trim();
      return /^\d+$/.test(t) ? String(Number(t)) : t.toLowerCase();
    })
    .join('.');
}

/** 按 . 分段比较版本：返回 -1 / 0 / 1；缺失段按 0 处理 */
export function compareVersions(a: string, b: string): number {
  const na = normVersion(a);
  const nb = normVersion(b);
  if (!na || !nb) return 0;
  const pa = na.split('.');
  const pb = nb.split('.');
  const len = Math.max(pa.length, pb.length);
  for (let i = 0; i < len; i += 1) {
    const xa = pa[i] ?? '0';
    const xb = pb[i] ?? '0';
    const xNum = /^\d+$/.test(xa);
    const yNum = /^\d+$/.test(xb);
    if (xNum && yNum) {
      const diff = Number(xa) - Number(xb);
      if (diff !== 0) return diff > 0 ? 1 : -1;
    } else if (xa !== xb) {
      return xa > xb ? 1 : -1;
    }
  }
  return 0;
}

/** 客户端版本不旧于清单版本（相等或本地更新都视为无需更新）；任一侧缺失则视为「不是最新」 */
export function isVersionUpToDate(current: string | null | undefined, latest: string | null | undefined): boolean {
  const c = normVersion(current);
  const l = normVersion(latest);
  if (!c || !l) return false;
  return compareVersions(c, l) >= 0;
}
