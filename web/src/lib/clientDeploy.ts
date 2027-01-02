import type { ClientUpdateSkipped } from './types';

/** 客户端显示名：优先用后端带的名字，缺省回退到 id */
export function skipClientLabel(s: ClientUpdateSkipped): string {
  return (s.name || s.id || '').trim() || '客户端';
}

/** 把机器可读的跳过原因翻译成明确中文说明 */
export function describeSkipReason(s: ClientUpdateSkipped): string {
  const detail = (s.detail || '').trim();
  switch (s.reason) {
    case 'offline':
      return '离线';
    case 'container':
      return '容器部署：请更新镜像并重建容器';
    case 'target_mismatch':
      return detail ? `平台不匹配（${detail}）` : '平台不匹配';
    default:
      return detail || s.reason || '未知原因';
  }
}

/** 一行「客户端名：原因」，用于列表/结果里逐条说明 */
export function skipSummaryLine(s: ClientUpdateSkipped): string {
  return `${skipClientLabel(s)}：${describeSkipReason(s)}`;
}

/** 客户端部署形态 badge 文案：容器 · 平台 / 裸机 / 仅平台；字段缺失返回空串 */
export function clientDeployLabel(c: { deploy?: 'container' | 'bare'; target?: string }): string {
  if (c.deploy === 'container') return c.target ? `容器 · ${c.target}` : '容器';
  if (c.deploy === 'bare') return '裸机';
  return (c.target || '').trim();
}
