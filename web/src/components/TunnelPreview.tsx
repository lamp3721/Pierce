import type { ReactNode } from 'react';
import { Eye, Lock, Unlock } from 'lucide-react';
import type { TunnelMode } from '../lib/types';

interface TunnelPreviewProps {
  mode: TunnelMode;
  domains: string[];
  pathPrefix: string;
  local: string;
  bindPort: string;
  bindAddr: string;
  clientName?: string;
  clientOnline?: boolean;
  /** 卡片头部那一行说明（由 buildPreview 生成） */
  summary: string;
}

const ACCENT: Record<TunnelMode, string> = {
  port: 'var(--warn)',
  tcp: 'var(--tx)',
  https: 'var(--accent)',
  http: 'var(--accent-2)',
};

const BADGE: Record<TunnelMode, string> = {
  port: 'port 端口直达',
  tcp: 'tcp 透传（只看域名）',
  https: 'https 解开转发（默认）',
  http: 'http 读懂再转发',
};

const DURATION: Record<TunnelMode, string> = {
  port: '1.0s',
  tcp: '1.4s',
  https: '1.4s',
  http: '1.4s',
};

const EDGE: Record<'tcp' | 'https' | 'http', { label: string; note: string }> = {
  tcp: { label: '只看域名，不解密', note: '加密内容原样转给内网' },
  https: { label: '解开 HTTPS', note: '之后明文给内网' },
  http: { label: '解开并读懂 HTTP', note: '按路径转发 · 告诉内网真实 IP' },
};

/** 密封 = 虚线 + 锁；明文 = 实心点；请求 chip = GET + 路径 */
type PacketKind = 'sealed' | 'plain' | 'chip';

function Packet({
  dir,
  kind,
  label,
  delay,
}: {
  dir: 'fwd' | 'back';
  kind: PacketKind;
  label: string;
  delay: string;
}) {
  return (
    <span
      className={`tp-packet tp-packet--${dir} tp-packet--${kind}`}
      style={{ ['--tp-delay' as string]: `calc(var(--tp-dur) * ${delay})` }}
    >
      {kind === 'sealed' && <Lock size={5} strokeWidth={3} />}
      {kind === 'chip' && <span className="tp-packet-chip">{label}</span>}
    </span>
  );
}

function Track({ children }: { children: ReactNode }) {
  return <span className="tp-track">{children}</span>;
}

/** 隧道链路迷你预览（纯展示，不发请求） */
export function TunnelPreview({
  mode,
  domains,
  pathPrefix,
  local,
  bindPort,
  bindAddr,
  clientName,
  clientOnline = true,
  summary,
}: TunnelPreviewProps) {
  const isPort = mode === 'port';
  const missing = isPort
    ? !bindPort.trim() || !local.trim()
    : domains.length === 0 || !local.trim();

  const domain = domains[0] ?? '<域名>';
  const inValue = isPort
    ? `${bindAddr.trim()}:${bindPort.trim() || '<端口>'}`
    : `${mode === 'tcp' ? 'tls://' : 'https://'}${domain}`;
  const outName = clientName || '<客户端>';
  const outLocal = local.trim() || '<本地目标>';
  const requestLabel = `GET ${pathPrefix.trim() || '/'}`;

  // 公网侧（浏览器 ↔ Server 端）对 tcp/https/http 都是 TLS 密文 =
  // 密封；内网侧只有 tcp 仍然密封，https 已开箱为明文，http 是解析后的请求
  const preFwd: PacketKind = 'sealed';
  const preBack: PacketKind = 'sealed';
  const postFwd: PacketKind = mode === 'tcp' ? 'sealed' : mode === 'https' ? 'plain' : 'chip';
  const postBack: PacketKind = mode === 'tcp' ? 'sealed' : 'plain';

  // 请求包间隔 = 半个周期，Server 端处理效果也用半个周期，两者相位对齐
  // 负延迟：进抽屉时包已经在路上、Server 端动作立刻触发，之后每圈仍与包到达对齐
  const packets = (track: string, count: number, dir: 'fwd' | 'back', kind: PacketKind) =>
    Array.from({ length: count }, (_, i) => (
      <Packet
        key={`${track}-${dir}-${i}`}
        dir={dir}
        kind={kind}
        label={requestLabel}
        delay={dir === 'fwd' ? `${(-0.98 + i * 0.5).toFixed(2)}` : `${(-0.73 + i * 0.5).toFixed(2)}`}
      />
    ));

  const reqCount = missing ? 1 : 2;
  const resCount = missing ? 0 : 1;

  return (
    <div
      className={`tp-card${missing ? ' is-degraded' : ''}${clientOnline ? '' : ' is-offline'}`}
      style={{
        ['--tp-accent' as string]: ACCENT[mode],
        ['--tp-dur' as string]: missing ? '2.6s' : DURATION[mode],
      }}
    >
      <div className="tp-head">
        <span className="tp-badge">{BADGE[mode]}</span>
        <span className="tp-summary" title={summary}>
          {summary}
        </span>
      </div>

      <div className="tp-flow">
        <div className="tp-node tp-node--in">
          <span className="tp-node-label">Server 端入口</span>
          <span className="tp-node-main">
            <span className="tp-node-value tp-pulse" key={inValue} title={inValue}>
              {inValue}
            </span>
            {!isPort && domains.length > 1 && <span className="tp-more">+{domains.length - 1}</span>}
          </span>
        </div>

        {isPort ? (
          <div className="tp-pipe">
            <span className="tp-pipe-lanes">
              <span className="tp-pipe-lane tp-pipe-lane--fwd" />
              <span className="tp-pipe-lane tp-pipe-lane--back" />
            </span>
            <span className="tp-pipe-tag">不看内容，原样转发</span>
          </div>
        ) : (
          <>
            <Track>
              {packets('pre', reqCount, 'fwd', preFwd)}
              {packets('pre', resCount, 'back', preBack)}
            </Track>

            <div className={`tp-node tp-node--edge ${mode === 'tcp' ? 'tp-edge--scan' : 'tp-edge--unlock'}`}>
              <span className="tp-node-label">Server 端处理</span>
              <span className="tp-edge-main">
                {mode === 'tcp' ? (
                  <Eye size={12} />
                ) : (
                  <span className="tp-locks">
                    <Lock size={12} className="tp-lock-closed" />
                    <Unlock size={12} className="tp-lock-open" />
                  </span>
                )}
                <span>{EDGE[mode].label}</span>
              </span>
              {mode === 'tcp' ? (
                <span className="tp-node-sub tp-sni" title={`SNI · ${domain}`}>
                  SNI · {domain}
                </span>
              ) : (
                <span className="tp-node-sub">{EDGE[mode].note}</span>
              )}
              {mode === 'tcp' ? (
                <span className="tp-scan" aria-hidden />
              ) : (
                <span className="tp-ring" aria-hidden />
              )}
              {mode === 'http' && <span className="tp-xff">XFF</span>}
            </div>

            <Track>
              {packets('post', missing ? 0 : reqCount, 'fwd', postFwd)}
              {packets('post', resCount, 'back', postBack)}
            </Track>
          </>
        )}

        <div className="tp-node tp-node--out">
          <span className="tp-node-label">内网服务</span>
          <span className="tp-node-main">
            <span className={`tp-node-dot${clientOnline ? ' is-on' : ''}`} />
            <span className="tp-node-value" title={`${outName} · ${outLocal}`}>
              {outName} · {outLocal}
            </span>
          </span>
        </div>
      </div>

      <div className="tp-legend" aria-hidden>
        <span className="tp-legend-item">
          <span className="tp-legend-seal">
            <Lock size={5} strokeWidth={3} />
          </span>
          加密内容
        </span>
        <span className="tp-legend-item">
          <span className="tp-legend-dot" />
          明文
        </span>
        <span className="tp-legend-item">
          <span className="tp-legend-chip">GET /api</span>
          已读懂的请求
        </span>
      </div>
    </div>
  );
}
