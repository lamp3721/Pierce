import { useState } from 'react';
import type { FormEvent } from 'react';
import { KeyRound, LogIn, User, Waves } from 'lucide-react';
import { api } from '../lib/api';
import { ApiError } from '../lib/errors';

interface LoginProps {
  onSuccess: () => void;
}

export function Login({ onSuccess }: LoginProps) {
  const [username, setUsername] = useState('');
  const [password, setPassword] = useState('');
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState('');

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    if (!username.trim() || !password) {
      setError('请输入用户名和密码');
      return;
    }
    setLoading(true);
    setError('');
    try {
      await api.login(username.trim(), password);
      onSuccess();
    } catch (err) {
      setError(err instanceof ApiError ? err.message : '登录失败，请稍后重试');
    } finally {
      setLoading(false);
    }
  };

  return (
    <div className="login-page">
      <div className="login-card">
        <div className="login-head">
          <span className="brand-logo" style={{ width: 42, height: 42, borderRadius: 12 }}>
            <Waves size={23} strokeWidth={2.2} />
          </span>
          <div>
            <div className="login-title">Pierce 控制台</div>
            <div className="login-sub">单端口网关式内网穿透 · 运维登录</div>
          </div>
        </div>

        <form className="login-form" onSubmit={submit}>
          <div className="field">
            <label htmlFor="login-user">用户名</label>
            <div style={{ position: 'relative' }}>
              <User
                size={15}
                style={{ position: 'absolute', left: 11, top: '50%', transform: 'translateY(-50%)', color: 'var(--text-faint)' }}
              />
              <input
                id="login-user"
                className="input"
                style={{ paddingLeft: 34 }}
                value={username}
                onChange={(e) => setUsername(e.target.value)}
                placeholder="admin"
                autoComplete="username"
                autoFocus
              />
            </div>
          </div>

          <div className="field">
            <label htmlFor="login-pass">密码</label>
            <div style={{ position: 'relative' }}>
              <KeyRound
                size={15}
                style={{ position: 'absolute', left: 11, top: '50%', transform: 'translateY(-50%)', color: 'var(--text-faint)' }}
              />
              <input
                id="login-pass"
                className="input"
                style={{ paddingLeft: 34 }}
                type="password"
                value={password}
                onChange={(e) => setPassword(e.target.value)}
                placeholder="••••••••"
                autoComplete="current-password"
              />
            </div>
          </div>

          {error && (
            <div className="error-text" role="alert">
              {error}
            </div>
          )}

          <button type="submit" className="btn btn-primary" style={{ width: '100%', marginTop: 4, padding: '10px 14px' }} disabled={loading}>
            {loading ? <span className="spinner" /> : <LogIn size={16} />}
            {loading ? '登录中…' : '登录控制台'}
          </button>
        </form>

        <div className="login-foot">Pierce v1 · 会话令牌保存在本地浏览器</div>
      </div>
    </div>
  );
}
