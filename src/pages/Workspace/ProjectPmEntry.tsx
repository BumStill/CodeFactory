// SPDX-License-Identifier: Apache-2.0
import { PmIcon } from "./PmIcon";
import { useLayoutEffect, useRef, useState } from "react";
import { Settings } from 'lucide-react';
import { Avatar, initialProfile, ProfileDialog, readProfile, saveProfile, type Profile } from './PmProfile';
import { invoke } from "../../lib/tauri";
import { useChatStore } from "../../stores/chat";

type LocalPm = { sessionId: string; runtimeAvailable: boolean };

function comparableProjectPath(path: string): string {
  let normalized = path.trim().replace(/\\/g, "/");
  if (normalized.toLowerCase().startsWith("//?/unc/")) normalized = `//${normalized.slice(8)}`;
  else if (normalized.toLowerCase().startsWith("//?/")) normalized = normalized.slice(4);
  return /^[a-z]:\//i.test(normalized) || normalized.startsWith("//")
    ? normalized.toLowerCase()
    : normalized;
}

// A project can seed the first open, never identify the Router or target work.
function initialContext(sessionId: string) {
  const { draftSession: draft, activeSession: active, sessions } = useChatStore.getState();
  if (draft) {
    if (draft.id !== sessionId || draft.anonymous !== false || !draft.cwd?.trim() || !draft.modelId?.trim()) return null;
    return { project: draft.cwd, model: draft.modelId, permissionMode: draft.permissionMode === "safe" ? "safe" : "standard" };
  }
  if (!active || active.id !== sessionId || (active.kind ?? "project") !== "project" ||
      !active.cwd?.trim() || !active.model_id?.trim()) return null;
  const listed = sessions.find((item) => item.id === sessionId);
  if (listed && ((listed.kind ?? "project") !== "project" ||
      comparableProjectPath(listed.cwd) !== comparableProjectPath(active.cwd))) return null;
  return { project: active.cwd, model: active.model_id, permissionMode: active.permission_mode === "safe" ? "safe" : "standard" };
}

export function ProjectPmEntry({ sessionId, onOpen }: {
  sessionId: string;
  onOpen: (id: string) => void | Promise<void>;
}) {
  const [profile, setProfile] = useState(readProfile);
  const [mode, setMode] = useState<'first' | 'edit' | null>(null);
  const [busy, setBusy] = useState(false);
  const gear = useRef<HTMLButtonElement>(null);
  const entry = useRef<HTMLButtonElement>(null);
  const { activeSession, draftSession, sessions } = useChatStore.getState();
  const selected = !draftSession && activeSession?.id === sessionId && activeSession.kind === 'project_pm';
  const legacy = activeSession?.kind === 'project_pm' ? activeSession : sessions.find(s => s.kind === 'project_pm');
  const name = profile?.name || legacy?.title?.trim() || '项目数字人';
  const [error, setError] = useState("");
  const created = useRef<LocalPm | null>(null);
  const pending = useRef<symbol | null>(null);
  useLayoutEffect(() => {
    setError("");
    setMode(null);
    setBusy(false);
    return () => { pending.current = null; };
  }, [sessionId]);

  const open = async (choice?: Profile | null, edit = false) => {
    if (pending.current) return;
    const request = Symbol();
    pending.current = request;
    setError("");
    const context = initialContext(sessionId);
    const selection = useChatStore.getState()._selectionRequestId;
    let reason = context ? "无法读取本机数字人，请检查项目目录和模型。" : "首次使用需要有效的项目和模型。";
    setBusy(true);
    const current = () => pending.current === request && selection === useChatStore.getState()._selectionRequestId;
    try {
      let pm: LocalPm;
      if (choice !== undefined && created.current) {
        pm = created.current;
      } else if (choice !== undefined && context) {
        pm = await invoke<LocalPm>('pm_ensure', {...context, concurrencyLimit: 2});
      } else {
        try {
          pm = (await invoke<{ pm: LocalPm }>('pm_status'))?.pm;
        } catch (err) {
          if (!current()) return;
          if (!context || legacy || profile || (err instanceof Error ? err.message : err) !== 'Router has not been initialized') throw err;
          setMode('first');
          return;
        }
      }
      if (pending.current !== request || selection !== useChatStore.getState()._selectionRequestId) return;
      if (pm?.runtimeAvailable !== true || typeof pm.sessionId !== "string" || !pm.sessionId.trim()) {
        setError("本机数字人服务尚未就绪。");
        return;
      }
      if (edit) { setMode('edit'); return; }
      if (choice) {
        created.current = pm;
        reason = '无法保存资料，请重试。';
        saveProfile(choice);
        setProfile(choice);
      }
      created.current = null;
      setMode(null);
      reason = "无法读取本机数字人会话。";
      await onOpen(pm.sessionId);
    } catch {
      if (current()) setError(reason);
    } finally {
      if (pending.current === request) { pending.current = null; setBusy(false); }
    }
  };

  return (
    <div className="shrink-0 p-3">
      <div className={`group flex h-10 items-center rounded-[10px] border ${selected
        ? 'border-[#dae7ff] bg-[#e2edff] text-[#194caa] [[data-theme=dark]_&]:border-[#355282] [[data-theme=dark]_&]:bg-[#203653] [[data-theme=dark]_&]:text-[#adceff]'
        : 'border-[color:var(--line)] bg-[color:var(--panel)] text-[color:var(--ink)] hover:bg-[color:var(--hover)]'}`}>
      <button ref={entry} aria-current={selected ? 'true' : undefined} type="button" onClick={() => void open()}
        onKeyDown={(event) => {
          if (event.key === "Escape" && error) {
            event.stopPropagation();
            setError("");
          }
        }}
        className="flex h-full min-w-0 flex-1 items-center gap-[9px] px-[10px] text-reading font-[550]">
        <Avatar index={profile?.avatar ?? 0} placement={selected?"chat":"entry"}/><span className="truncate">{name}</span>
      </button>
      <button type="button" ref={gear} aria-label="编辑数字人" title="编辑数字人" disabled={busy}
        className="rounded-lg p-2 opacity-0 group-hover:opacity-100 group-focus-within:opacity-100 focus:opacity-100"
        onClick={() => {
          setError('');
          if (!legacy && !profile && !created.current) { void open(undefined, true); return; }
          setMode('edit');
        }}>{selected ? <PmIcon name="more"/> : <Settings size={16}/>}</button>
      </div>
      {mode && <ProfileDialog first={mode === 'first'} busy={busy} error={error}
        value={profile ?? (legacy ? {...initialProfile,name} : initialProfile)}
        cancel={() => {
          if (pending.current) return;
          setMode(null); setError(''); (mode === 'edit' ? gear : entry).current?.focus();
        }}
        submit={value => {
          if (mode === 'first') { void open(value); return; }
          if (!value) return;
          try {
            saveProfile(value); setProfile(value); setMode(null); setError(''); gear.current?.focus();
          } catch { setError('无法保存资料，请重试。'); }
        }}/>}
      {!mode && error && <p role="alert" className="px-2 text-label text-[color:var(--ink2)]">{error}</p>}
    </div>
  );
}
