import { Link } from 'react-router-dom';
import { ArrowRight, Check, Waypoints } from 'lucide-react';
import { Card } from './Card';
import { CodeBlock } from './CodeBlock';

interface OnboardingProps {
  clientsTotal: number;
  clientsOnline: number;
  tunnelsTotal: number;
  tunnelListen: string;
}

function guessServer(tunnelListen: string): string {
  const [host, port] = tunnelListen.split(':');
  const h = !host || host === '0.0.0.0' || host === '::' ? window.location.hostname : host;
  return `${h}:${port || '7000'}`;
}

/** 首次使用引导：建客户端 → 建隧道 → 启动客户端 */
export function Onboarding({ clientsTotal, clientsOnline, tunnelsTotal, tunnelListen }: OnboardingProps) {
  const steps = [
    {
      done: clientsTotal > 0,
      title: '建客户端',
      desc: '在「客户端」页新建，一次性拿到 token 和可直接复制的 client.toml',
      action: { to: '/clients', label: '去建客户端' },
    },
    {
      done: tunnelsTotal > 0,
      title: '建隧道',
      desc: '在「隧道」页选模式（默认 https），把域名或端口指向内网服务',
      action: { to: '/tunnels', label: '去建隧道' },
    },
    {
      done: clientsOnline > 0,
      title: '启动客户端',
      desc: '把 client.toml 放到内网机器上，执行：',
      code: 'pierce-core client --config client.toml',
    },
  ];

  return (
    <Card
      title="三步开始使用"
      subtitle="全部配置都在控制台完成，内网机器只需要一份 client.toml"
      actions={
        <span className="pill pill--accent">
          <Waypoints size={13} />
          首次配置引导
        </span>
      }
    >
      <div className="onboard-grid">
        {steps.map((step, i) => (
          <div key={step.title} className={`onboard-step${step.done ? ' done' : ''}`}>
            <div className="onboard-head">
              <span className="onboard-num">{step.done ? <Check size={14} /> : i + 1}</span>
              <span className="onboard-title">{step.title}</span>
              {step.done && <span className="pill pill--ok" style={{ marginLeft: 'auto' }}>已完成</span>}
            </div>
            <div className="onboard-desc">{step.desc}</div>
            {step.code && (
              <CodeBlock
                title={`server = ${guessServer(tunnelListen)}`}
                code={step.code}
                copiedText="启动命令已复制"
              />
            )}
            {step.action && (
              <Link to={step.action.to} className={`btn btn-sm${step.done ? ' btn-ghost' : ' btn-primary'}`}>
                {step.done ? '去查看' : step.action.label}
                <ArrowRight size={13} />
              </Link>
            )}
          </div>
        ))}
      </div>
    </Card>
  );
}
