/** 从入口监听地址列表里提取去重、升序的端口号 */
export function listenPorts(addrs?: string[] | null): number[] {
  const out = new Set<number>();
  for (const a of addrs ?? []) {
    const m = /^([^\s:]+):(\d{1,5})$/.exec(String(a).trim());
    if (!m) continue;
    const n = Number(m[2]);
    if (Number.isInteger(n) && n >= 1 && n <= 65535) out.add(n);
  }
  return [...out].sort((a, b) => a - b);
}

/** 解析手填端口列表（逗号/空格分隔） */
export function parsePortsText(raw: string): { ports: number[]; error: string } {
  const parts = raw
    .split(/[,\s，、]+/)
    .map((x) => x.trim())
    .filter(Boolean);
  const ports: number[] = [];
  for (const part of parts) {
    const n = Number(part);
    if (!/^\d+$/.test(part) || !Number.isInteger(n) || n < 1 || n > 65535) {
      return { ports: [], error: '端口必须是 1–65535 的整数，多个用逗号分隔' };
    }
    if (!ports.includes(n)) ports.push(n);
  }
  return { ports: ports.sort((a, b) => a - b), error: '' };
}

/** 显示用端口文案：显式 ports 优先，其次设置里该组端口，最后回退「全部…入口」 */
export function portTokens(ports: number[] | undefined, groupPorts: number[], emptyLabel: string): string {
  const list = ports && ports.length ? [...ports].sort((a, b) => a - b) : groupPorts;
  return list.length ? list.map((p) => `:${p}`).join('、') : emptyLabel;
}
