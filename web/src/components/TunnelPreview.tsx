import type { ReactNode } from 'react';
import { Eye, Lock, Unlock } from 'lucide-react';
import type { TunnelMode, TunnelProto } from '../lib/types';

interface TunnelPreviewProps {
  mode: TunnelMode;
  /** 仅 mode=port 时有意义：tcp / udp */
  proto?: TunnelProto;
  domains: string[];
  pathPrefix: string;
  local: string;
  bindPort: string;
  bindAddr: string;
  clientName?: string;
  clientOnline?: boolean;
  /** 卡片头部说明（由 buildPreview 生成，允许多行不截断） */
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

/** 一圈 = 4 个阶段，放慢到能看清每一步 */
const DURATION: Record<TunnelMode, string> = {
  port: '2.4s',
  tcp: '2.8s',
  https: '2.8s',
  http: '2.8s',
};

const EDGE: Record<'tcp' | 'https' | 'http', { label: string; note: string }> = {
  tcp: { label: '只看域名，不解密', note: '加密内容原样转给内网' },
  https: { label: '解开 HTTPS', note: '之后明文给内网' },
  http: { label: '解开并读懂 HTTP', note: '按路径转发 · 告诉内网真实 IP' },
};

/** 4 条原理步骤（编号 1-4，大白话，允许换行） */
const STEPS: Record<TunnelMode, string[]> = {
  tcp: [
    '浏览器用 HTTPS 访问域名，Server 端只读 TLS 握手里的 SNI 域名',
    '不解密、不碰证书，加密字节原样转给客户端',
    '客户端交给内网服务，由内网服务自己完成 TLS 握手',
    '证书和私钥全在内网，Server 端看不到内容',
  ],
  https: [
    '浏览器 HTTPS 连 Server 端，Server 端用控制台上传的托管证书完成握手',
    'Server 端解开 TLS，得到明文 HTTP 请求（不解析内容，只搬字节）',
    '明文 HTTP 经隧道发到客户端（隧道段默认明文，可开 tls=true 加密），再转给内网服务',
    '内网服务收到普通 HTTP 请求；响应原路返回并在 Server 端重新加密，内网不用配证书',
  ],
  http: [
    '浏览器 HTTPS 连 Server 端，托管证书解开 TLS',
    'Server 端解析 HTTP：读路径与请求头，补 X-Forwarded-For 等真实 IP 信息，支持 HTTP/2',
    '以 HTTP/1.1 经隧道发到客户端（连接池复用）再转内网',
    '响应流式回传；适合按路径分流、要 h2、要真实 IP 的场景',
  ],
  port: [
    '访问 bind_addr:bind_port 这个公网独占端口',
    'Server 端不看内容、不解密、不查域名，直接搬字节到隧道',
    '客户端原样转给内网目标',
    '适合 SSH / 数据库 / RDP / 裸 80·443 等任意 TCP 协议',
  ],
};

/** 与动画同周期的 4 段阶段字幕，各占 1/4 圈 */
const CAPTIONS: Record<TunnelMode, string[]> = {
  port: ['① 公网端口接入', '② 不看内容直接搬字节', '③ 内网收到原样字节', '④ 双向返回'],
  tcp: ['① 只看 SNI 域名', '② 加密内容原样转发', '③ 内网服务自己握手', '④ 响应原路返回'],
  https: ['① 浏览器发来 HTTPS 请求', '② Server 端解开 TLS', '③ 明文 HTTP 经隧道到内网', '④ 响应返回并重新加密'],
  http: ['① 浏览器发来 HTTPS 请求', '② 解开并读懂 HTTP · 补真实 IP', '③ 按路径转发到内网', '④ 响应流式回传'],
};

/** 两段轨道各自的加密状态标注 */
const SEG: Record<'tcp' | 'https' | 'http', { pre: string; post: string }> = {
  tcp: { pre: '浏览器 ↔ Server 端 · TLS 加密', post: 'Server 端 ↔ 内网 · 加密直通' },
  https: { pre: '浏览器 ↔ Server 端 · TLS 加密', post: 'Server 端 ↔ 内网 · 明文 HTTP（可开 tls=true）' },
  http: { pre: '浏览器 ↔ Server 端 · TLS 加密', post: 'Server 端 ↔ 内网 · 已读懂的 HTTP 请求' },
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

/** 4 条字幕叠在同一格里，各自错开 1/4 圈轮流显示 */
function StageCaptions({ captions }: { captions: string[] }) {
  return (
    <div className="tp-caps">
      {captions.map((text, i) => (
        <span
          key={text}
          className="tp-cap"
          style={{
            ['--tp-cap-delay' as string]: `calc(var(--tp-dur) * ${i === 0 ? '0' : `-${(4 - i) * 0.25}`})`,
          }}
        >
          {text}
        </span>
      ))}
    </div>
  );
}

/** 隧道链路迷你预览（纯展示，不发请求） */
export function TunnelPreview({
  mode,
  proto = 'tcp',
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
  const missing = isPort ? !bindPort.trim() || !local.trim() : domains.length === 0 || !local.trim();

  const domain = domains[0] ?? '<域名>';
  const inValue = isPort
    ? `${bindAddr.trim()}:${bindPort.trim() || '<端口>'}`
    : `${mode === 'tcp' ? 'tls://' : 'https://'}${domain}`;
  const outName = clientName || '<客户端>';
  const outLocal = local.trim() || '<本地目标>';
  const requestLabel = `GET ${pathPrefix.trim() || '/'}`;

  // 公网侧（浏览器 ↔ Server 端）对 tcp/https/http 都是 TLS 密文；
  // 隧道侧只有 tcp 仍然加密，https 已开箱为明文，http 是读懂的请求
  const preFwd: PacketKind = 'sealed';
  const preBack: PacketKind = 'sealed';
  const postFwd: PacketKind = mode === 'tcp' ? 'sealed' : mode === 'https' ? 'plain' : 'chip';
  const postBack: PacketKind = mode === 'tcp' ? 'sealed' : 'plain';

  // 一圈 = 4 个 1/4 阶段：① 公网→Server ② Server 处理 ③ Server→内网 ④ 响应返回
  // 包单程只跑 1/4 圈（见 .tp-packet），延迟落到对应阶段的起点
  const LANE_DELAY = { preFwd: '0', preBack: '0.75', postFwd: '0.5', postBack: '0.75' } as const;

  return (
    <div
      className={`tp-card${isPort ? ' is-port' : ''}${missing ? ' is-degraded' : ''}${
        clientOnline ? '' : ' is-offline'
      }`}
      style={{
        ['--tp-accent' as string]: ACCENT[mode],
        ['--tp-dur' as string]: missing ? '3.4s' : DURATION[mode],
      }}
    >
      <div className="tp-head">
        <span className="tp-badge">{isPort && proto === 'udp' ? 'port · UDP 中继' : BADGE[mode]}</span>
        <span className="tp-summary">{summary}</span>
      </div>

      <StageCaptions captions={CAPTIONS[mode]} />

      <div className="tp-flow">
        <div className="tp-node tp-node--in">
          <span className="tp-node-label">Server 端入口</span>
          <span className="tp-node-main">
            <span className="tp-node-value tp-pulse" key={inValue}>
              {inValue}
            </span>
            {!isPort && domains.length > 1 && <span className="tp-more">+{domains.length - 1}</span>}
          </span>
        </div>

        {isPort ? (
          <div className="tp-lane tp-lane--pipe">
            <span className="tp-seg">公网 ↔ 内网 · 原样 {proto === 'udp' ? 'UDP 报文' : 'TCP 字节'}</span>
            <div className="tp-pipe">
              <span className="tp-pipe-lanes">
                <span className="tp-pipe-lane tp-pipe-lane--fwd" />
                <span className="tp-pipe-lane tp-pipe-lane--back" />
              </span>
              <span className="tp-pipe-tag">不看内容，原样转发</span>
            </div>
          </div>
        ) : (
          <>
            <span className="tp-lane">
              <span className="tp-seg">{SEG[mode].pre}</span>
              <Track>
                <Packet dir="fwd" kind={preFwd} label={requestLabel} delay={LANE_DELAY.preFwd} />
                <Packet dir="back" kind={preBack} label={requestLabel} delay={LANE_DELAY.preBack} />
              </Track>
            </span>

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
                <span className="tp-node-sub tp-sni">SNI · {domain}</span>
              ) : (
                <span className="tp-node-sub">{EDGE[mode].note}</span>
              )}
              {mode === 'tcp' ? <span className="tp-scan" aria-hidden /> : <span className="tp-ring" aria-hidden />}
              {mode === 'http' && <span className="tp-xff">XFF</span>}
            </div>

            <span className="tp-lane">
              <span className="tp-seg">{SEG[mode].post}</span>
              <Track>
                {!missing && (
                  <>
                    <Packet dir="fwd" kind={postFwd} label={requestLabel} delay={LANE_DELAY.postFwd} />
                    <Packet dir="back" kind={postBack} label={requestLabel} delay={LANE_DELAY.postBack} />
                  </>
                )}
              </Track>
            </span>
          </>
        )}

        <div className="tp-node tp-node--out">
          <span className="tp-node-label">内网服务</span>
          <span className="tp-node-main">
            <span className={`tp-node-dot${clientOnline ? ' is-on' : ''}`} />
            <span className="tp-node-value">
              {outName} · {outLocal}
            </span>
          </span>
        </div>
      </div>

      <ol className="tp-steps">
        {STEPS[mode].map((text, i) => (
          <li className="tp-step" key={text}>
            <span className="tp-step-num">{i + 1}</span>
            <span className="tp-step-text">{text}</span>
          </li>
        ))}
      </ol>

      <div className="tp-legend">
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
