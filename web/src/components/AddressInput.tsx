import { useEffect, useId, useState } from 'react';

interface AddressInputProps {
  value: string;
  onChange: (v: string) => void;
  label?: string;
  hostPlaceholder?: string;
  portPlaceholder?: string;
  invalid?: boolean;
  allowUnix?: boolean;
  optional?: boolean;
  disabled?: boolean;
}

function splitAddress(value: string): { host: string; port: string } {
  const raw = value ?? '';
  const idx = raw.lastIndexOf(':');
  if (idx < 0) return { host: raw, port: '' };
  return { host: raw.slice(0, idx), port: raw.slice(idx + 1) };
}

/** 通用地址输入：主机 + 端口，支持 [::1]:80 与可选 unix 路径模式 */
export function AddressInput({
  value,
  onChange,
  label,
  hostPlaceholder = '0.0.0.0',
  portPlaceholder = '80',
  invalid,
  allowUnix,
  optional,
  disabled,
}: AddressInputProps) {
  const uid = useId();
  const isUnixValue = /^unix:/i.test(value ?? '');
  const [mode, setMode] = useState<'host' | 'unix'>(isUnixValue ? 'unix' : 'host');

  useEffect(() => {
    setMode(/^unix:/i.test(value ?? '') ? 'unix' : 'host');
  }, [value]);

  const { host, port } = splitAddress(value);
  const portNum = Number(port);
  const emptyBoth = !host.trim() && !port.trim();
  const skipEmpty = !!optional && emptyBoth;
  const hostError = mode === 'host' && !skipEmpty && !host.trim() ? '请填写主机' : '';
  const portError =
    mode === 'host' && port.trim() && (!/^\d+$/.test(port) || !Number.isInteger(portNum) || portNum < 1 || portNum > 65535)
      ? '端口必须是 1–65535'
      : '';
  const missingPort = mode === 'host' && !skipEmpty && host.trim() && !port.trim() ? '请填写端口' : '';
  const error = hostError || portError || missingPort;

  const setHost = (next: string) => onChange(`${next}:${port}`);
  const setPort = (next: string) => onChange(`${host}:${next.replace(/\D/g, '').slice(0, 5)}`);
  const setUnix = (next: string) => onChange(`unix:${next}`);

  return (
    <div className={`field address-input${invalid ? ' is-invalid' : ''}${disabled ? ' is-disabled' : ''}`}>
      {label && (
        <label htmlFor={mode === 'unix' ? `${uid}-unix` : `${uid}-host`} className="address-label">
          {label}
        </label>
      )}

      {allowUnix && (
        <div className="address-mode" role="group" aria-label="地址类型">
          <button
            type="button"
            aria-pressed={mode === 'host'}
            className={`addr-mode-btn${mode === 'host' ? ' active' : ''}`}
            disabled={disabled}
            onClick={() => {
              setMode('host');
              if (isUnixValue) onChange('');
            }}
          >
            地址:端口
          </button>
          <button
            type="button"
            aria-pressed={mode === 'unix'}
            className={`addr-mode-btn${mode === 'unix' ? ' active' : ''}`}
            disabled={disabled}
            onClick={() => {
              setMode('unix');
              if (!isUnixValue) onChange('unix:');
            }}
          >
            unix 路径
          </button>
        </div>
      )}

      {mode === 'unix' ? (
        <input
          id={`${uid}-unix`}
          className={`input mono${invalid ? ' invalid' : ''}`}
          value={value.replace(/^unix:/i, '')}
          onChange={(e) => setUnix(e.target.value)}
          placeholder="/run/app.sock"
          disabled={disabled}
        />
      ) : (
        <div className="address-row">
          <input
            id={`${uid}-host`}
            className={`input mono address-host${invalid ? ' invalid' : ''}`}
            value={host}
            onChange={(e) => setHost(e.target.value)}
            placeholder={hostPlaceholder}
            disabled={disabled}
            aria-label={label ? `${label}主机` : '主机'}
          />
          <span className="address-colon" aria-hidden>
            :
          </span>
          <input
            className={`input mono address-port${invalid ? ' invalid' : ''}`}
            value={port}
            onChange={(e) => setPort(e.target.value)}
            placeholder={portPlaceholder}
            inputMode="numeric"
            maxLength={5}
            disabled={disabled}
            aria-label={label ? `${label}端口` : '端口'}
          />
        </div>
      )}

      {error && <div className="field-error">{error}</div>}
    </div>
  );
}
