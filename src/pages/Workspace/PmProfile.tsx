// SPDX-License-Identifier: Apache-2.0
import { useLayoutEffect, useRef, useState } from 'react';
import { Check } from 'lucide-react';

export type Profile = { name: string; avatar: number; address: string };
export const initialProfile = { name: '小贝', avatar: 0, address: '' };
const avatars = ['扇贝', '海螺', '珍珠', '海星'];
const key = 'codefactory.pm.display.v1';
export function readProfile(): Profile | null {
  try {
    const p = JSON.parse(localStorage.getItem(key) ?? 'null');
    if (typeof p?.name === 'string' && p.name.trim() && p.name.length <= 12 &&
        typeof p.address === 'string' && p.address.length <= 12 && Number.isInteger(p.avatar) && avatars[p.avatar]) return p;
  } catch { /* Display storage never determines whether a Router exists. */ }
  return null;
}
export function saveProfile(profile: Profile) {
  localStorage.setItem(key, JSON.stringify(profile));
}

export function Avatar({ index, placement = 'entry' }: { index: number; placement?: 'entry' | 'picker' | 'chat' | 'selectedEntry' }) {
  const shellSize = placement === 'selectedEntry' ? 22 : 21;
  if ((placement === 'chat' || placement === 'selectedEntry') && !index) return <svg viewBox="0 0 24 24" width={shellSize} height={shellSize} fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true"><path d="M4 15C0 9 5 3 12 3s12 6 8 12l-6 6h-4z M5 6l6 14M12 3v17M19 6l-6 14M3 11l7 9M21 11l-7 9M9 21h6"/></svg>;
  const edge = placement === 'picker' ? 34 : 22;
  return <svg width={edge} height={edge} viewBox="0 0 48 48" aria-hidden="true" className="shrink-0">
    {[
      <g key="shell"><path d="M8 34C4 29 1 24 3 20Q3 16 7 15Q7 10 12 10Q14 5 19 7Q24 2 29 7Q34 5 36 10Q41 10 41 15Q46 16 45 22Q45 28 38 35L31 39L30 42Q24 44 18 42L17 39Z" fill="#3888ef"/><path d="M24 33V11M20 34L13 14M16 34L7 20M28 34L35 14M32 34L41 20M17 39Q24 34 31 39" stroke="white" fill="none" strokeWidth="2"/></g>,
      <g key="jade"><path d="M24 3Q37 5 43 15Q49 34 33 42Q13 50 5 33Q-4 14 17 7Z" fill="#20b69a"/><path d="M7 34C-2 13 31 2 37 22C43 43 15 46 13 28C12 16 29 15 28 25Q27 30 23 27" stroke="white" strokeWidth="2.7" fill="none"/></g>,
      <g key="pearl"><path d="M4 27Q0 20 7 17Q7 10 14 10Q18 4 24 7Q31 4 34 10Q41 10 41 17Q48 21 44 27L24 38Z" fill="#bfabf1"/><circle cx="24" cy="23" r="11" fill="#faf5ff"/><path d="M2 25Q24 34 46 25Q43 42 24 42Q5 42 2 25" fill="#8665dc"/></g>,
      <g key="star"><path d="M21 6Q24 0 27 6L32 17L43 18Q49 19 43 25L35 32L37 42Q37 47 31 44L24 39L15 44Q9 47 11 39L13 31L4 24Q0 19 6 18L17 17Z" fill="#fb8562"/><circle cx="24" cy="24" r="4" fill="white"/></g>
    ][index]}
  </svg>;
}

export function ProfileDialog({ first, value, busy, error, cancel, submit }: {
  first: boolean; value: Profile; busy: boolean; error: string;
  cancel: () => void; submit: (profile: Profile | null) => void;
}) {
  const [draft, setDraft] = useState(value);
  const ref = useRef<HTMLDialogElement>(null);
  useLayoutEffect(() => {
    const dialog = ref.current!;
    if (dialog.showModal) dialog.showModal(); else dialog.open = true;
    dialog.querySelector('input')?.focus();
    return () => dialog.close?.();
  }, []);
  const field = 'mt-2 h-[42px] w-full rounded-lg border border-border bg-transparent px-3 text-reading';
  return <dialog ref={ref} aria-labelledby="pm-title" onCancel={e => { e.preventDefault(); cancel(); }}
    onKeyDown={e => { if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); cancel(); } }}
    className="m-auto max-h-[92vh] w-[404px] max-w-[94vw] overflow-y-auto rounded-[18px] border border-border bg-[color:var(--panel,Canvas)] p-6 text-[color:var(--ink)] shadow-lg backdrop:bg-black/20 sm:p-8">
    <form onSubmit={e => {
      e.preventDefault();
      if (draft.name.trim()) submit({...draft, name:draft.name.trim(), address:draft.address.trim()});
    }}>
      <h2 id="pm-title" className="text-heading font-semibold">{first ? '认识你的项目数字人' : '设置项目数字人'}</h2>
      <p className="mt-2 text-body text-[color:var(--ink2)]">我可以帮你分派任务，跟进每个项目的进度。</p>
      <fieldset disabled={busy} className="mt-6 min-w-0 space-y-5 text-body">
        <div>头像<div className="mt-2 flex flex-wrap gap-3.5">{avatars.map((label, avatar) =>
          <button key={label} type="button" aria-label={'选用'+label} aria-pressed={avatar === draft.avatar}
            onClick={() => setDraft({...draft, avatar})}
            className="relative grid h-[54px] w-[54px] place-items-center rounded-2xl border border-border bg-[color:var(--hover)] aria-pressed:border-blue-500 aria-pressed:ring-1 aria-pressed:ring-blue-500">
            <Avatar index={avatar} placement="picker"/>{avatar === draft.avatar && <Check size={16} className="absolute -bottom-1 -right-1 rounded-full bg-blue-600 p-0.5 text-white"/>}
          </button>)}</div></div>
        <label className="relative block">数字人的名字<input aria-label="数字人的名字" autoComplete="off" required maxLength={12} className={field+' pr-16'} value={draft.name} onChange={e=>setDraft({...draft,name:e.target.value})}/>
          <span className="absolute bottom-3 right-3 text-label text-[color:var(--ink2)]">{[...draft.name].length} / 12</span></label>
        <label className="block">怎么称呼你 <small>选填</small><input aria-label="怎么称呼你" autoComplete="off" maxLength={12} placeholder="例如 小明" className={field} value={draft.address} onChange={e=>setDraft({...draft,address:e.target.value})}/></label>
        {error && <p role="alert">{error}</p>}
        <button disabled={!draft.name.trim() || draft.name.length > 12} className="h-[42px] w-full rounded-lg bg-blue-600 font-medium text-white disabled:opacity-50">{first?'保存并开始对话':'保存'}</button>
        <button type="button" className="w-full text-[color:var(--ink2)]" onClick={()=>first?submit(null):cancel()}>{first?'稍后设置':'取消'}</button>
      </fieldset>
    </form>
  </dialog>;
}
