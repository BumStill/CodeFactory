// SPDX-License-Identifier: Apache-2.0
import { useLayoutEffect, useRef, useState } from "react";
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
  const [error, setError] = useState("");
  const pending = useRef<symbol | null>(null);
  useLayoutEffect(() => {
    setError("");
    return () => { pending.current = null; };
  }, [sessionId]);

  const open = async () => {
    if (pending.current) return;
    const request = Symbol();
    pending.current = request;
    setError("");
    const context = initialContext(sessionId);
    const selection = useChatStore.getState()._selectionRequestId;
    let reason = context ? "无法读取本机数字人，请检查项目目录和模型。" : "首次使用需要有效的项目和模型。";
    try {
      const pm = context
        ? await invoke<LocalPm>("pm_ensure", { ...context, concurrencyLimit: 2 })
        : (await invoke<{ pm: LocalPm }>("pm_status"))?.pm;
      if (pending.current !== request || selection !== useChatStore.getState()._selectionRequestId) return;
      if (pm?.runtimeAvailable !== true || typeof pm.sessionId !== "string" || !pm.sessionId.trim()) {
        setError("本机数字人服务尚未就绪。");
        return;
      }
      reason = "无法读取本机数字人会话。";
      await onOpen(pm.sessionId);
    } catch {
      if (pending.current === request) setError(reason);
    } finally {
      if (pending.current === request) pending.current = null;
    }
  };

  return (
    <div className="shrink-0 border-b border-border/80 px-2 py-1">
      <button type="button" onClick={() => void open()}
        onKeyDown={(event) => {
          if (event.key === "Escape" && error) {
            event.stopPropagation();
            setError("");
          }
        }}
        className="h-10 w-full truncate rounded-[var(--r-s)] px-2 text-left text-reading font-medium leading-[22px] text-[color:var(--ink)] hover:bg-[color:var(--hover)]">
        项目数字人
      </button>
      {error && <p role="alert" className="px-2 text-label text-[color:var(--ink2)]">{error}</p>}
    </div>
  );
}
