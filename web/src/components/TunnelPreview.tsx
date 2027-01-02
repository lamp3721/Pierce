import type { SiteBackend, TunnelKind, TunnelProto } from '../lib/types';

interface TunnelPreviewProps {
  kind: TunnelKind;
  domains: string[];
  httpUpstream: string;
  httpPortLabel: string;
  httpBackend: SiteBackend;
  httpPaths: { prefix: string; upstream: string }[];
  httpsUpstream: string;
  httpsPortLabel: string;
  httpsBackend: SiteBackend;
  bindPort: string;
  bindAddr: string;
  proto: TunnelProto;
  upstream: string;
  clientName?: string;
  clientOnline?: boolean;
}

/** v3 链路预览：站点按 80 / 443 两侧展示，端口映射展示独占端口 */
export function TunnelPreview({
  kind,
  domains,
  httpUpstream,
  httpPortLabel,
  httpBackend,
  httpPaths,
  httpsUpstream,
  httpsPortLabel,
  httpsBackend,
  bindPort,
  bindAddr,
  proto,
  upstream,
  clientName,
  clientOnline = true,
}: TunnelPreviewProps) {
  const isSite = kind === 'site';
  const domainList = domains.length ? domains : ['<域名>'];
  const httpTarget = httpUpstream.trim() || '未开启';
  const httpsTarget = httpsUpstream.trim() || '未开启';
  const paths = httpPaths.filter((p) => p.prefix.trim() || p.upstream.trim());
  const portTarget = upstream.trim() || '<内网目标>';
  const pubPort = bindAddr.trim() ? `${bindAddr.trim()}:${bindPort.trim() || '<端口>'}` : `:${bindPort.trim() || '<端口>'}`;

  return (
    <div className={`tv-card${clientOnline ? '' : ' is-offline'}`}>
      <div className="tv-head">
        <span className="tv-kind">{isSite ? '站点（域名）' : '端口映射'}</span>
        <span className="tv-hint">{clientName ? `客户端 ${clientName}${clientOnline ? '' : ' · 离线'}` : '客户端接入后生效'}</span>
      </div>

      {isSite ? (
        <>
          <div className="tv-domains">
            {domainList.map((d) => (
              <span className="tv-domain" key={d}>
                {d}
              </span>
            ))}
          </div>
          <div className="tv-rows">
            <div className={`tv-row${httpUpstream.trim() ? '' : ' is-off'}`}>
              <span className="tv-port">{httpPortLabel}</span>
              <span className="tv-tag">{httpBackend === 'tls' ? '明文 → TLS' : '明文'}</span>
              <span className="tv-arrow" aria-hidden>
                →
              </span>
              <span className="tv-target">{httpTarget}</span>
            </div>
            {paths.map((p, i) => (
              <div className="tv-row tv-row--path" key={`${p.prefix}-${i}`}>
                <span className="tv-port">{httpPortLabel}</span>
                <span className="tv-tag">{p.prefix.trim() || '<路径>'}</span>
                <span className="tv-arrow" aria-hidden>
                  →
                </span>
                <span className="tv-target">{p.upstream.trim() || '<内网目标>'}</span>
              </div>
            ))}
            <div className={`tv-row${httpsUpstream.trim() ? '' : ' is-off'}`}>
              <span className="tv-port">{httpsPortLabel}</span>
              <span className={`tv-tag${httpsBackend === 'tls' ? ' is-tls' : ''}`}>{httpsBackend === 'tls' ? '透传' : '终止'}</span>
              <span className="tv-arrow" aria-hidden>
                →
              </span>
              <span className="tv-target">{httpsTarget}</span>
            </div>
          </div>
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
