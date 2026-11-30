// SPDX-License-Identifier: Apache-2.0
import { useEffect, useId, useRef, useState } from "react";
import { invoke } from "../../lib/tauri";
import { useChatStore } from "../../stores/chat";

function comparableProjectPath(path: string): string {
  let normalized = path.trim().replace(/\\/g, "/");
  if (normalized.toLowerCase().startsWith("//?/unc/")) normalized = `//${normalized.slice(8)}`;
  else if (normalized.toLowerCase().startsWith("//?/")) normalized = normalized.slice(4);
  return /^[a-z]:\//i.test(normalized) || normalized.startsWith("//")
    ? normalized.toLowerCase()
    : normalized;
}

export type ProjectPmRuntimeCapabilities = {
  canChat: boolean;
  canScheduleWork: boolean;
};

type PmWorkItem = { id: string; title: string; status: string; workerSessionId?: string | null; pullRequest?: string | null };
type PmDecision = { id: string; summary: string; status: string };
type PmSnapshot = { pm: { runtimeAvailable: boolean }; items: PmWorkItem[]; decisions: PmDecision[] };

/** Workspace owns this navigation surface; a cwd is a display scope, not a PM
 * identity, grant, executable conversation or central project mapping. */
export function ProjectPmEntry({
  sessionId,
  runtimeCapabilities,
}: {
  sessionId: string;
  runtimeCapabilities?: ProjectPmRuntimeCapabilities;
}) {
  const runtimeAvailable = runtimeCapabilities === undefined
    ? true
    : runtimeCapabilities.canChat === true && runtimeCapabilities.canScheduleWork === true;
  const runtimeModel = useChatStore((state) => {
    const session = state.sessions.find((item) => item.id === sessionId) ?? (state.activeSession?.id === sessionId ? state.activeSession : null);
    return session?.model_id ?? state.activeModel;
  });
  const runtimePermissionMode = useChatStore((state) => {
    const session = state.sessions.find((item) => item.id === sessionId) ?? (state.activeSession?.id === sessionId ? state.activeSession : null);
    return session?.permission_mode ?? "standard";
  });
  const cwd = useChatStore((state) => {
    const draft = state.draftSession;
    if (draft?.id === sessionId) {
      return !draft.anonymous && draft.cwd?.trim() ? draft.cwd : null;
    }
    const listed = state.sessions.find((session) => session.id === sessionId);
    const active = state.activeSession?.id === sessionId ? state.activeSession : null;
    const matches = [listed, active].filter((session) => session != null);
    if (!matches.length || matches.some((session) =>
      // Missing kind is the existing legacy project-session representation.
      (session.kind !== undefined && session.kind !== "project") || !session.cwd.trim())) {
      return null;
    }
    const current = matches[0];
    // Conflicting snapshots must not expose either project's context.
    return matches.every((session) => comparableProjectPath(session.cwd) === comparableProjectPath(current.cwd))
      ? current.cwd
      : null;
  });
  return runtimeAvailable && cwd ? <ScopedEntry key={cwd} cwd={cwd} probeRuntime={runtimeCapabilities === undefined} model={runtimeModel} permissionMode={runtimePermissionMode} /> : null;
}

function ScopedEntry({ cwd, probeRuntime, model, permissionMode }: { cwd: string; probeRuntime: boolean; model: string; permissionMode: string }) {
  const [open, setOpen] = useState(false);
  const [snapshot, setSnapshot] = useState<PmSnapshot | null>(null);
  const [message, setMessage] = useState("");
  const [runtimeReady, setRuntimeReady] = useState(!probeRuntime);
  const [error, setError] = useState<string | null>(null);
  const button = useRef<HTMLButtonElement>(null);
  const heading = useRef<HTMLHeadingElement>(null);
  const regionId = useId();
  useEffect(() => {
    if (!probeRuntime || typeof window === "undefined" || !("__TAURI_INTERNALS__" in window)) return;
    let current = true;
    void Promise.resolve(invoke<{ runtimeAvailable: boolean }>("pm_ensure", { project: cwd, model, permissionMode, concurrencyLimit: 2 })).then((value) => {
      if (!value) return null;
      if (current) setRuntimeReady(value.runtimeAvailable);
      return invoke<PmSnapshot>("pm_status", { project: cwd });
    }).then((value) => { if (current && value) setSnapshot(value); })
      .catch(() => { if (current) setRuntimeReady(false); });
    return () => { current = false; };
  }, [cwd, model, permissionMode, probeRuntime]);
  useEffect(() => { if (open) heading.current?.focus(); }, [open]);
  if (!runtimeReady) return null;
  const refresh = async () => { const value = await invoke<PmSnapshot>("pm_status", { project: cwd }); setSnapshot(value); };
  const send = async () => {
    if (!message.trim()) return;
    setError(null);
    try { await invoke("pm_send", { project: cwd, requestId: crypto.randomUUID(), message }); setMessage(""); await refresh(); }
    catch (reason) { setError(reason instanceof Error ? reason.message : String(reason)); }
  };
  return (
    <div className="shrink-0 border-b border-border/80 p-2">
      <button ref={button} type="button" aria-label="打开当前项目 PM Bot"
        aria-expanded={open} aria-controls={regionId}
        onClick={() => setOpen(!open)}
        className="w-full rounded-lg px-3 py-2 text-left text-note font-medium text-gray-200 hover:bg-surface-3">
        项目管理 Bot
      </button>
      {open && (
        <section id={regionId} role="region" aria-label="当前项目 PM Bot"
          onKeyDown={(event) => {
            if (event.key === "Escape") {
              event.preventDefault(); event.stopPropagation();
              setOpen(false); button.current?.focus();
            }
          }}
          className="max-h-[40vh] space-y-2 overflow-y-auto rounded-lg bg-surface-2 p-3 text-note text-gray-300">
          <h2 ref={heading} tabIndex={-1} className="font-medium outline-none">当前项目 PM Bot</h2>
          <p className="break-all text-gray-500">{cwd}</p>
          <form onSubmit={(event) => { event.preventDefault(); void send(); }} className="space-y-2">
            <label htmlFor={`${regionId}-message`} className="block font-medium">与项目 PM 对话</label>
            <textarea id={`${regionId}-message`} value={message} onChange={(event) => setMessage(event.target.value)}
              className="min-h-20 w-full rounded border border-border bg-surface-1 p-2" placeholder="描述要安排的工作" />
            <button type="submit" className="rounded bg-accent px-3 py-2 text-white">发送</button>
          </form>
          <div><h3 className="font-medium">工作项</h3><ul className="space-y-1">
            {(snapshot?.items ?? []).map((item) => <li key={item.id} className="rounded bg-surface-1 p-2">
              <span>{item.title}</span><span className="ml-2 text-gray-500">{item.status}</span>
              {item.workerSessionId && <span className="ml-2">工作会话 {item.workerSessionId}</span>}
              {item.pullRequest && <span className="ml-2">交付 {item.pullRequest}</span>}
            </li>)}
            {snapshot && snapshot.items.length === 0 && <li className="text-gray-500">暂无工作项</li>}
          </ul></div>
          <div><h3 className="font-medium">待决事项</h3><ul>
            {(snapshot?.decisions ?? []).filter((decision) => decision.status === "pending").map((decision) => <li key={decision.id}>{decision.summary}</li>)}
            {snapshot && !snapshot.decisions.some((decision) => decision.status === "pending") && <li className="text-gray-500">暂无待决事项</li>}
          </ul></div>
          {error && <p role="alert">{error}</p>}
        </section>
      )}
    </div>
  );
}
