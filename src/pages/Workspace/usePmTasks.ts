// SPDX-License-Identifier: Apache-2.0
import { useCallback, useEffect, useRef, useState } from "react";
import { invoke, onTurnViewChanged, type MessagePage } from "../../lib/tauri";
import { dbMessagesToUI, useChatStore } from "../../stores/chat";

export type Frequency = "daily" | "weekdays" | "monday";
export interface ReportRecord {
  at: number;
  delivered: boolean;
  message_id: string;
  report: string;
}
export interface PmSchedule {
  frequency: Frequency;
  time: string;
  timezone: string;
  next_at: number | null;
  enabled: boolean;
  records: ReportRecord[];
  ack_message_id: string | null;
}
export interface PmTask {
  id: string;
  title: string;
  status: "running" | "attention" | "pending" | "paused" | "done";
  detail: string;
  project?: string | null;
  worker_session_id: string | null;
  schedule: PmSchedule | null;
}
type Action = "pause" | "resume" | "deliver_due" | "edit";
interface Snapshot {
  sessionId: string;
  tasks?: PmTask[];
  loadFailures?: number;
}

// Scheduled deliveries and locally handled requests do not stream model text.
// Read only committed messages referenced by the plan, leaving active turns,
// local queued messages and previously loaded history intact.
async function mergeReceipts(sessionId: string, plan: PmSchedule) {
  const store = useChatStore.getState();
  const before = store.runtime[sessionId];
  if (!before || before.streaming || before.loadingOlderHistory) return;
  const firstVisible = before.messages[0]?.createdAt ?? 0;
  const ids = new Set(plan.records.filter(r => r.delivered && r.message_id && r.at >= firstVisible).map(r => r.message_id));
  if (plan.ack_message_id) ids.add(plan.ack_message_id);
  for (const m of before.messages) ids.delete(m.id);
  if (!ids.size) return;
  const page = await invoke<MessagePage>("get_message_page", {
    sessionId, beforeRowid: null, userTurnLimit: 8,
  });
  const rows = page.messages.filter(m => m.session_id === sessionId && ids.has(m.id)
    && (m.id === plan.ack_message_id ? m.role === "assistant" : m.completion_state === "turn_notice"));
  if (!rows.length) return;
  useChatStore.setState(current => {
    const rt = current.runtime[sessionId];
    if (current.activeSession?.id !== sessionId || current.activeSession.kind !== "project_pm"
      || current.draftSession || current._selectionRequestId !== store._selectionRequestId
      || rt !== before) return current;
    const messages = [...rt.messages];
    const persistedMessages = [...rt.persistedMessages];
    for (const m of dbMessagesToUI(rows)) {
      if (m.id === plan.ack_message_id) {
        // The local turn settles without streaming into the optimistic bubble.
        // Replace only the placeholder belonging to the same persisted user.
        const index = page.messages.findIndex(row => row.id === m.id);
        const root = page.messages.slice(0, index).reverse().find(row => row.role === "user");
        const slot = root ? messages.findIndex(prev => prev.role === "assistant"
          && prev.rootTurnId === root.id && !prev.content && !prev.toolCalls?.length
          && !prev.runtimeError && prev.turnSettledAt != null) : -1;
        if (slot >= 0) {
          messages[slot] = { ...messages[slot], ...m };
          continue;
        }
      }
      const at = messages.findIndex(prev => prev.createdAt > m.createdAt);
      messages.splice(at < 0 ? messages.length : at, 0, m);
    }
    for (const row of rows) {
      if (persistedMessages.some(m => m.id === row.id)) continue;
      const at = persistedMessages.findIndex(prev => prev.created_at > row.created_at);
      persistedMessages.splice(at < 0 ? persistedMessages.length : at, 0, row);
    }
    return { runtime: { ...current.runtime, [sessionId]: {
      ...rt, messages, persistedMessages, revision: rt.revision + 1,
    } } };
  });
}

export function usePmTasks(sessionId: string | null, open: boolean, streaming: boolean) {
  const [snapshot, setSnapshot] = useState<Snapshot>();
  const [writing, setWriting] = useState(false);
  const sequence = useRef(0);
  const pending = useRef(false);
  const current = snapshot?.sessionId === sessionId ? snapshot : undefined;
  const schedule = current?.tasks?.find(t => t.schedule);
  const refresh = useCallback(async () => {
    if (!sessionId || pending.current) return;
    const request = ++sequence.current;
    try {
      const tasks = await invoke<PmTask[]>("pm_task_list", { sessionId });
      if (!Array.isArray(tasks)) throw new Error();
      if (sequence.current === request) setSnapshot({ sessionId, tasks });
    } catch {
      if (sequence.current === request) setSnapshot(previous => ({
        sessionId,
        loadFailures: (previous?.sessionId === sessionId ? previous.loadFailures ?? 0 : 0) + 1,
      }));
    }
  }, [sessionId]);

  useEffect(() => {
    if (!sessionId) return;
    let disposed = false;
    let stop: (() => void) | undefined;
    let timer: ReturnType<typeof setTimeout>;
    const update = () => {
      clearTimeout(timer);
      timer = setTimeout(() => { if (!disposed) void refresh(); }, 250);
    };
    void onTurnViewChanged(sessionId, update)
      .then(unlisten => { if (disposed) unlisten(); else stop = unlisten; })
      .catch(() => {})
      .then(() => { if (!disposed) void refresh(); });
    window.addEventListener("focus", update);
    return () => {
      disposed = true;
      sequence.current++;
      pending.current = false;
      setWriting(false);
      clearTimeout(timer);
      window.removeEventListener("focus", update);
      stop?.();
    };
  }, [sessionId, refresh]);

  useEffect(() => {
    if (!current?.loadFailures) return;
    // Recover the read only. Never repeat a write after an ambiguous response.
    const delay = Math.min(60000, 1000 * 2 ** (current.loadFailures - 1));
    const timer = window.setTimeout(() => { if (!document.hidden) void refresh(); }, delay);
    return () => window.clearTimeout(timer);
  }, [current, refresh]);

  useEffect(() => {
    if (!sessionId || !open) return;
    void refresh();
    // A worker may finish without emitting an event on its parent conversation.
    const timer = window.setInterval(() => {
      if (!document.hidden) void refresh();
    }, 15000);
    return () => window.clearInterval(timer);
  }, [sessionId, open, refresh]);

  useEffect(() => {
    if (sessionId && !streaming && schedule?.schedule) {
      void mergeReceipts(sessionId, schedule.schedule).catch(() => {
        // Do not synthesize a reply on IPC failure. Re-read on focus or next refresh.
      });
    }
  }, [sessionId, streaming, schedule]);

  const change = async (taskId: string, action: Action, frequency: Frequency | null = null, time: string | null = null) => {
    if (!sessionId || pending.current) return false;
    pending.current = true;
    setWriting(true);
    const request = ++sequence.current;
    try {
      const tasks = await invoke<PmTask[]>("pm_task_change", { sessionId, taskId, action, frequency, time });
      if (sequence.current !== request || !Array.isArray(tasks)) return false;
      setSnapshot({ sessionId, tasks });
      return true;
    } catch {
      if (sequence.current === request) setSnapshot(previous => ({ sessionId,
        tasks: previous?.sessionId === sessionId ? previous.tasks : undefined, loadFailures: 1,
      }));
      return false;
    } finally {
      if (sequence.current === request) {
        pending.current = false;
        setWriting(false);
      }
    }
  };
  return { tasks: current?.tasks, loadFailed: Boolean(current?.loadFailures), schedule, writing, change };
}
