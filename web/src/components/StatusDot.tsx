interface StatusDotProps {
  state: 'on' | 'off' | 'warn' | 'err';
  title?: string;
}

export function StatusDot({ state, title }: StatusDotProps) {
  return <span className={`dot dot--${state}`} title={title} aria-hidden={!title} />;
}
