import type { DomainPath, TunnelKind, TunnelProto } from '../lib/types';

interface TunnelPreviewProps {
  kind: TunnelKind;
  domains: string[];
  upstream: string;
  tlsUpstream: string;
  paths: DomainPath[];
  bindPort: string;
  bindAddr: string;
  proto: TunnelProto;
  portUpstream: string;
  clientName?: string;
  clientOnline?: boolean;
}

/** 链路预览：域名路由展示明文与 TLS 直通去向，端口直连展示独占端口 */
export function TunnelPreview({
  kind,
  domains,
  upstream,
  tlsUpstream,
  paths,
  bindPort,
  bindAddr,
  proto,
  portUpstream,
  clientName,
  clientOnline = true,
}: TunnelPreviewProps) {
  const isDomain = kind === 'domain';
  const domainList = domains.length ? domains : ['<域名>'];
  const upTarget = upstream.trim() || '未填写';
  const tlsTarget = tlsUpstream.trim();
  const cleanPaths = paths.filter((p) => p.prefix.trim() || p.upstream.trim());
  const portTarget = portUpstream.trim() || '<内网目标>';
  const pubPort = bindAddr.trim() ? `${bindAddr.trim()}:${bindPort.trim() || '<端口>'}` : `:${bindPort.trim() || '<端口>'}`;

  return (
    <div className={`tv-card${clientOnline ? '' : ' is-offline'}`}>
      <div className="tv-head">
        <span className="tv-kind">{isDomain ? '域名路由' : '端口直连'}</span>
        <span className="tv-hint">{clientName ? `客户端 ${clientName}${clientOnline ? '' : ' · 离线'}` : '客户端接入后生效'}</span>
      </div>

      {isDomain ? (
        <>
          <div className="tv-domains">
            {domainList.map((d) => (
              <span className="tv-domain" key={d}>
                {d}
              </span>
            ))}
          </div>
          <div className="tv-rows">
            <div className={`tv-row${upstream.trim() ? '' : ' is-off'}`}>
              <span className="tv-port">明文 HTTP</span>
              <span className="tv-tag">按 Host</span>
              <span className="tv-arrow" aria-hidden>
                →
              </span>
              <span className="tv-target">{upTarget}</span>
            </div>
            {cleanPaths.map((p, i) => (
              <div className="tv-row tv-row--path" key={`${p.prefix}-${i}`}>
                <span className="tv-port">路径</span>
                <span className="tv-tag">{p.prefix.trim() || '<路径>'}</span>
                <span className="tv-arrow" aria-hidden>
                  →
                </span>
                <span className="tv-target">{p.upstream.trim() || '<内网目标>'}</span>
              </div>
            ))}
            <div className={`tv-row${tlsTarget ? '' : ' is-off'}`}>
              <span className="tv-port">TLS</span>
              <span className={`tv-tag${tlsTarget ? ' is-tls' : ''}`}>{tlsTarget ? '直通' : '未配置'}</span>
              <span className="tv-arrow" aria-hidden>
                →
              </span>
              <span className="tv-target">{tlsTarget || '收到 TLS 会断开'}</span>
            </div>
          </div>
          {tlsTarget && <div className="tv-hint">TLS 直通，不解密：证书在内网服务上</div>}
        </>
      ) : (
        <div className="tv-rows">
          <div className="tv-row">
            <span className="tv-port">{pubPort}</span>
            <span className="tv-tag">{proto.toUpperCase()}</span>
            <span className="tv-arrow" aria-hidden>
              →
            </span>
            <span className="tv-target">{portTarget}</span>
          </div>
        </div>
      )}
    </div>
  );
}
