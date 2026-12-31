import { useState } from 'react';
import { Check, Copy } from 'lucide-react';
import { useToast } from './Toast';

interface CodeBlockProps {
  title: string;
  code: string;
  /** 复制成功后的提示语 */
  copiedText?: string;
}

/** 等宽代码块 + 一键复制（token、client.toml、启动命令共用） */
export function CodeBlock({ title, code, copiedText = '已复制到剪贴板' }: CodeBlockProps) {
  const toast = useToast();
  const [copied, setCopied] = useState(false);

  const copy = async () => {
    try {
      await navigator.clipboard.writeText(code);
      setCopied(true);
      toast.success(copiedText);
      window.setTimeout(() => setCopied(false), 1800);
    } catch {
      toast.error('复制失败，请手动选择文本复制');
    }
  };

  return (
    <div className="code-block">
      <div className="code-block-head">
        <span className="code-block-title">{title}</span>
        <button type="button" className="btn btn-sm btn-ghost" onClick={() => void copy()}>
          {copied ? <Check size={13} /> : <Copy size={13} />}
          {copied ? '已复制' : '复制'}
        </button>
      </div>
      <pre className="code-block-body">{code}</pre>
    </div>
  );
}
