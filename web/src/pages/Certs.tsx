import { useRef, useState } from 'react';
import { FileUp, Plus, ShieldCheck, Trash2 } from 'lucide-react';
import { Card } from '../components/Card';
import { PageHeader } from '../components/PageHeader';
import { Table } from '../components/Table';
import type { Column } from '../components/Table';
import { ConfirmDialog, Modal } from '../components/Modal';
import { ErrorBanner, RefreshButton } from '../components/State';
import { useToast } from '../components/Toast';
import { api } from '../lib/api';
import { ApiError } from '../lib/errors';
import type { Cert } from '../lib/types';
import { daysUntil, formatDate } from '../lib/format';
import { useLoader } from '../lib/useLoader';

const CERT_PLACEHOLDER = `-----BEGIN CERTIFICATE-----
MIID...（粘贴完整 PEM 证书链）
-----END CERTIFICATE-----`;

const KEY_PLACEHOLDER = `-----BEGIN PRIVATE KEY-----
MIIE...（粘贴 PEM 私钥）
-----END PRIVATE KEY-----`;

function expiryBadge(cert: Cert) {
  const days = daysUntil(cert.not_after);
  if (days == null) return <span className="pill">未提供</span>;
  if (days < 0) return <span className="pill pill--err">已过期</span>;
  if (days < 15) return <span className="pill pill--warn">剩余 {days} 天</span>;
  return <span className="pill pill--ok">剩余 {days} 天</span>;
}

export function Certs() {
  const toast = useToast();
  const { data, loading, error, reload, setData } = useLoader(api.certs, '加载证书失败');
  const certs = data?.certs ?? [];

  const [open, setOpen] = useState(false);
  const [domain, setDomain] = useState('');
  const [certPem, setCertPem] = useState('');
  const [keyPem, setKeyPem] = useState('');
  const [saving, setSaving] = useState(false);
  const [formError, setFormError] = useState('');
  const [pendingDelete, setPendingDelete] = useState<Cert | null>(null);
  const [deleting, setDeleting] = useState(false);

  const certFileRef = useRef<HTMLInputElement>(null);
  const keyFileRef = useRef<HTMLInputElement>(null);

  const openUpload = () => {
    setDomain('');
    setCertPem('');
    setKeyPem('');
    setFormError('');
    setOpen(true);
  };

  const pickFile = async (file: File | undefined, target: 'cert' | 'key') => {
    if (!file) return;
    try {
      const text = await file.text();
      if (target === 'cert') setCertPem(text);
      else setKeyPem(text);
    } catch {
      toast.error('读取文件失败');
    }
  };

  const submit = async () => {
    const d = domain.trim().toLowerCase();
    if (!d) return setFormError('请输入证书对应的域名');
    if (!certPem.includes('-----BEGIN CERTIFICATE-----')) return setFormError('请粘贴有效的证书 PEM（-----BEGIN CERTIFICATE-----）');
    if (!keyPem.includes('-----BEGIN')) return setFormError('请粘贴有效的私钥 PEM（-----BEGIN ... PRIVATE KEY-----）');

    setSaving(true);
    setFormError('');
    try {
      const created = await api.createCert(d, certPem.trim(), keyPem.trim());
      setData((prev) => (prev ? { certs: [...prev.certs, created] } : prev));
      toast.success(`证书 ${created.domain} 已上传`);
      setOpen(false);
    } catch (e) {
      setFormError(e instanceof ApiError ? e.message : '上传失败');
    } finally {
      setSaving(false);
    }
  };

  const confirmDelete = async () => {
    if (!pendingDelete) return;
    setDeleting(true);
    try {
      await api.deleteCert(pendingDelete.id);
      setData((prev) => (prev ? { certs: prev.certs.filter((c) => c.id !== pendingDelete.id) } : prev));
      toast.success(`已删除证书 ${pendingDelete.domain}`);
      setPendingDelete(null);
    } catch (e) {
      toast.error(e instanceof ApiError ? e.message : '删除失败');
    } finally {
      setDeleting(false);
    }
  };

  const columns: Column<Cert>[] = [
    {
      key: 'domain',
      title: '域名',
      render: (c) => (
        <span className="inline">
          <ShieldCheck size={15} style={{ color: 'var(--accent)' }} />
          <span className="mono" style={{ color: 'var(--text)', fontSize: 13 }}>
            {c.domain}
          </span>
        </span>
      ),
    },
    {
      key: 'not_after',
      title: '有效期',
      render: (c) => (
        <div className="cell-stack">
          <span className="mono">{formatDate(c.not_after)}</span>
          <span className="cell-sub">{expiryBadge(c)}</span>
        </div>
      ),
    },
    {
      key: 'created_at',
      title: '上传时间',
      render: (c) => <span className="mono">{formatDate(c.created_at)}</span>,
    },
    {
      key: 'id',
      title: 'ID',
      render: (c) => <span className="mono" style={{ color: 'var(--text-faint)' }}>{c.id}</span>,
    },
    {
      key: 'actions',
      title: '',
      align: 'right',
      width: 64,
      render: (c) => (
        <div className="row-actions">
          <button type="button" className="btn btn-icon danger" title="删除证书" onClick={() => setPendingDelete(c)}>
            <Trash2 size={15} />
          </button>
        </div>
      ),
    },
  ];

  const expiring = certs.filter((c) => {
    const d = daysUntil(c.not_after);
    return d != null && d < 15;
  }).length;

  return (
    <>
      <PageHeader
        title="TLS 证书"
        desc={`共 ${certs.length} 张 · ${expiring} 张 15 天内到期或已过期；https / http 模式由 Server 端托管证书，tcp 透传与 port 直达不需要`}
        actions={
          <>
            <RefreshButton onClick={() => void reload()} loading={loading} />
            <button type="button" className="btn btn-primary btn-sm" onClick={openUpload}>
              <Plus size={15} />
              上传证书
            </button>
          </>
        }
      />
      <Card flush>
        {error && (
          <div className="banner-embed">
            <ErrorBanner message={error} onRetry={() => void reload()} retrying={loading} />
          </div>
        )}
        <Table
          columns={columns}
          rows={certs}
          rowKey={(c) => c.id}
          loading={loading}
          hideEmpty={!!error}
          emptyText="暂无证书 — https / http 模式的域名需要证书，点击右上角「上传证书」粘贴 PEM"
        />
      </Card>

      <Modal
        open={open}
        title="上传证书"
        subtitle="粘贴 PEM 文本，或从本地选择 .pem / .crt / .key 文件"
        onClose={() => setOpen(false)}
        width={640}
        footer={
          <>
            <button type="button" className="btn btn-ghost" onClick={() => setOpen(false)} disabled={saving}>
              取消
            </button>
            <button type="button" className="btn btn-primary" onClick={() => void submit()} disabled={saving}>
              {saving && <span className="spinner" />}
              上传
            </button>
          </>
        }
      >
        <div className="form-stack">
          <div className="field">
            <label htmlFor="cert-domain">域名</label>
            <input
              id="cert-domain"
              className="input mono"
              value={domain}
              onChange={(e) => setDomain(e.target.value)}
              placeholder="app.example.com"
            />
            <span className="hint">与隧道 domains 一致；支持 *.example.com 通配证书。</span>
          </div>

          <div className="field">
            <div className="inline" style={{ justifyContent: 'space-between' }}>
              <span className="field-label">证书 PEM（含证书链）</span>
              <button type="button" className="btn btn-ghost btn-sm" onClick={() => certFileRef.current?.click()}>
                <FileUp size={13} />
                选择文件
              </button>
            </div>
            <textarea
              className="textarea"
              value={certPem}
              onChange={(e) => setCertPem(e.target.value)}
              placeholder={CERT_PLACEHOLDER}
              spellCheck={false}
            />
            <input
              ref={certFileRef}
              type="file"
              accept=".pem,.crt,.cer,.txt"
              style={{ display: 'none' }}
              onChange={(e) => {
                void pickFile(e.target.files?.[0], 'cert');
                e.target.value = '';
              }}
            />
          </div>

          <div className="field">
            <div className="inline" style={{ justifyContent: 'space-between' }}>
              <span className="field-label">私钥 PEM</span>
              <button type="button" className="btn btn-ghost btn-sm" onClick={() => keyFileRef.current?.click()}>
                <FileUp size={13} />
                选择文件
              </button>
            </div>
            <textarea
              className="textarea"
              value={keyPem}
              onChange={(e) => setKeyPem(e.target.value)}
              placeholder={KEY_PLACEHOLDER}
              spellCheck={false}
            />
            <input
              ref={keyFileRef}
              type="file"
              accept=".pem,.key,.txt"
              style={{ display: 'none' }}
              onChange={(e) => {
                void pickFile(e.target.files?.[0], 'key');
                e.target.value = '';
              }}
            />
          </div>

          {formError && <div className="error-text">{formError}</div>}
        </div>
      </Modal>

      <ConfirmDialog
        open={!!pendingDelete}
        title="删除证书"
        message={
          <>
            确认删除 <b className="mono">{pendingDelete?.domain}</b> 的证书？使用该域名的 http 隧道将无法再终止 TLS。
          </>
        }
        busy={deleting}
        onConfirm={() => void confirmDelete()}
        onCancel={() => setPendingDelete(null)}
      />
    </>
  );
}
