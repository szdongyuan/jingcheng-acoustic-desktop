import { useEffect, useState, type FormEvent } from 'react';
import { errorMessage, invoke } from './backend';

export type UserDialogKind = 'add' | 'delete' | 'password';
type ManageableRole = '工程师' | '操作员';
type ListedUser = { username: string; role: ManageableRole };

export default function UserDialog({ kind, username, onClose }: { kind: UserDialogKind; username: string; onClose: () => void }) {
  const [role, setRole] = useState<ManageableRole>('工程师');
  const [name, setName] = useState('');
  const [oldPassword, setOldPassword] = useState('');
  const [password, setPassword] = useState('');
  const [confirmPassword, setConfirmPassword] = useState('');
  const [users, setUsers] = useState<ListedUser[]>([]);
  const [loading, setLoading] = useState(kind === 'delete');
  const [busy, setBusy] = useState(false);
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [error, setError] = useState('');
  const [success, setSuccess] = useState('');

  useEffect(() => {
    if (kind !== 'delete') return;
    let active = true;
    invoke<ListedUser[]>('users.list').then(value => { if (active) setUsers(value); })
      .catch(err => { if (active) setError(errorMessage(err)); })
      .finally(() => { if (active) setLoading(false); });
    return () => { active = false; };
  }, [kind]);

  const matching = users.filter(user => user.role === role);
  const selected = matching.some(user => user.username === name) ? name : matching[0]?.username ?? '';
  const title = kind === 'add' ? '添加用户' : kind === 'delete' ? '删除用户' : '修改密码';

  async function submit(event: FormEvent) {
    event.preventDefault(); setError('');
    if (kind === 'delete' && !confirmDelete) { setConfirmDelete(true); return; }
    if (kind !== 'delete' && password.trim() !== confirmPassword.trim()) { setError('两次输入的密码不一致。'); return; }
    setBusy(true);
    try {
      if (kind === 'add') {
        await invoke('users.add', { username: name.trim(), role, password });
        setSuccess('添加用户成功。');
      } else if (kind === 'delete') {
        await invoke('users.delete', { username: selected, role });
        setSuccess('删除用户成功。');
      } else {
        await invoke('auth.change_password', { old_password: oldPassword, new_password: password });
        setSuccess('密码修改成功。');
      }
      setPassword(''); setConfirmPassword(''); setOldPassword('');
    } catch (err) { setError(errorMessage(err)); setConfirmDelete(false); }
    finally { setBusy(false); }
  }

  return <div className="modal-backdrop" role="presentation"><section className="user-modal" role="dialog" aria-modal="true" aria-labelledby="user-modal-title">
    <header className="modal-heading"><h2 id="user-modal-title">{title}</h2><button type="button" aria-label="关闭" disabled={busy} onClick={onClose}>×</button></header>
    {success ? <div className="modal-success"><p>{success}</p><button className="primary" onClick={onClose}>确定</button></div> : <form className="user-form" onSubmit={submit}>
      {error && <div className="error-banner" role="alert"><span>!</span><div>{error}</div></div>}
      {kind !== 'password' && <label>权限<select value={role} disabled={busy || confirmDelete} onChange={e => { setRole(e.target.value as ManageableRole); setName(''); }}><option>工程师</option><option>操作员</option></select></label>}
      {kind === 'add' && <label>账号<input required disabled={busy} value={name} onChange={e => setName(e.target.value)} placeholder="请输入账号" autoComplete="off" /></label>}
      {kind === 'delete' && <label>账号<select value={selected} disabled={loading || busy || confirmDelete} onChange={e => setName(e.target.value)}>{matching.length === 0 && <option value="">{loading ? '正在读取用户…' : '暂无用户'}</option>}{matching.map(user => <option key={user.username} value={user.username}>{user.username}</option>)}</select></label>}
      {kind === 'password' && <><label>账号<input value={username} readOnly /></label><label>旧密码<input required disabled={busy} type="password" value={oldPassword} onChange={e => setOldPassword(e.target.value)} autoComplete="current-password" /></label></>}
      {kind !== 'delete' && <><label>{kind === 'password' ? '新密码' : '密码'}<input required disabled={busy} type="password" value={password} onChange={e => setPassword(e.target.value)} autoComplete="new-password" /></label><label>确认密码<input required disabled={busy} type="password" value={confirmPassword} onChange={e => setConfirmPassword(e.target.value)} autoComplete="new-password" /></label></>}
      {confirmDelete && <p className="confirm-copy">确定删除{role}「{selected}」吗？此操作无法撤销。</p>}
      <div className="modal-actions"><button className="secondary" type="button" disabled={busy} onClick={confirmDelete ? () => setConfirmDelete(false) : onClose}>{confirmDelete ? '返回' : '取消'}</button><button className="primary" type="submit" disabled={busy || (kind === 'delete' && (loading || !selected))}>{busy ? '处理中…' : confirmDelete ? '确认删除' : kind === 'delete' ? '删除' : '保存'}</button></div>
    </form>}
  </section></div>;
}
