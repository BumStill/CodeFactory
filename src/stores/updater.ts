// SPDX-License-Identifier: Apache-2.0
//
// Centralised updater state — used by both the floating UpdaterBanner and
// the always-visible header status pill (UpdateStatusPill). Putting this in
// a Zustand store means: only one /latest.json poll runs at a time no matter
// how many components observe it, and the "is there an update?" indicator
// stays in sync across the whole UI.

import { discardUpdateWorkspace, saveUpdateWorkspace } from "../lib/updateWorkspace";
import { create } from "zustand";
import { check, type Update } from "@tauri-apps/plugin-updater";
import { getVersion } from "@tauri-apps/api/app";
import { listen } from "@tauri-apps/api/event";
import { invoke } from "../lib/tauri";

const POLL_INTERVAL_MS = 30 * 60 * 1000; // 30 min — light on the GitHub CDN, fresh enough for users
const SAFE_RESTART_RETRY_MS = 5_000;
const UPDATE_STALL_MS = 60_000; // nothing to wait for, yet no download in sight
const UPDATE_AUTO_RETRY_MS = 10 * 60 * 1000; // a stall recovers on its own; the button only skips this wait

export interface UpdateSafetyStatus {
  safe_to_restart: boolean;
  restart_reserved: boolean;
  active_chat_turns: number;
  active_task_schedulers: number;
  active_delivery_leases: number;
  active_objective_leases: number;
  objective_blocker_owners: string[];
  pending_permissions: number;
  managed_browser_sessions: number;
  terminal_sessions: number;
  update_objective_id?: string | null;
  update_install_state?:
    | "observe_only" // legacy read-only projection; never grants install authority
    | "queued"
    | "install_permitted"
    | "definitely_not_applied"
    | "still_unknown"
    | "conflict"
    | "applied"
    | null;
  update_receipt_id?: string | null;
  target_version?: string | null;
  target_build?: string | null;
  forced?: boolean;
  locked?: boolean;
  force_token?: string | null;
  active_sessions?: { id: string; title: string }[];
}

export interface UpdateInstallObservation {
  id: string;
  objective_id: string | null;
  target_version: string;
  target_build: string;
  state:
    | "install_permitted"
    | "definitely_not_applied"
    | "still_unknown"
    | "conflict"
    | "applied";
  recovery_replay_count: number;
  observed_at: number;
}

interface UpdateInstallProgress {
  target_version: string;
  target_build: string;
  phase: "downloading" | "verifying" | "installing" | "failed";
  received: number;
  total: number | null;
}

export function countUpdateBlockers(status: UpdateSafetyStatus | null): number {
  if (!status) return 1;
  return status.active_chat_turns
    + status.active_task_schedulers
    + status.active_delivery_leases
    + (status.active_objective_leases ?? 0)
    + status.pending_permissions
    + status.managed_browser_sessions
    + status.terminal_sessions;
}

export function describeUpdateObjectiveBlockers(status: UpdateSafetyStatus | null): string | null {
  const count = status?.active_objective_leases ?? 0;
  if (count === 0) return null;
  const owners = [...new Set(status?.objective_blocker_owners ?? [])];
  const ownerText = owners.length > 0 ? owners.join("、") : "系统恢复控制面";
  return `${count} 个目标仍由 ${ownerText} 持有`;
}

/** One plain line per kind of work the update is waiting for. */
export function describeUpdateBlockers(status: UpdateSafetyStatus): string[] {
  const lines: Array<[number, string]> = [
    [status.active_chat_turns, "个对话正在回答"],
    [status.active_task_schedulers, "个定时任务正在运行"],
    [status.active_delivery_leases, "个交付正在进行"],
    [status.active_objective_leases ?? 0, "个后台任务正在运行"],
    [status.pending_permissions, "个操作在等你批准"],
    [status.managed_browser_sessions, "个自动浏览器窗口开着"],
    [status.terminal_sessions, "个终端正在运行命令"],
  ];
  return lines.filter(([count]) => count > 0).map(([count, text]) => `${count} ${text}`);
}

/** Queued behind real work: the only state where the user can choose. */
export function canChooseUpdateTiming(status: UpdateSafetyStatus | null): status is UpdateSafetyStatus {
  return !!status && !status.locked && (status.update_install_state === "queued" || status.update_install_state == null) && countUpdateBlockers(status) > 0;
}

/**
 * The update is not waiting for anything the user can see, yet it is not moving.
 * Whatever the cause, this is the state that must offer a way out.
 */
export function isUpdateStalled(
  phase: UpdaterPhase,
  waitingSince: number | null,
  forceRequested: boolean,
): boolean {
  if (phase.kind !== "waiting_for_safe_restart") return false;
  if (phase.blockers?.locked || unresolved(phase.blockers)) return false;
  if (phase.safetyCheckError) return true;
  if (!forceRequested && countUpdateBlockers(phase.blockers) > 0) return false;
  return waitingSince !== null && phase.checkedAt - waitingSince >= UPDATE_STALL_MS;
}

function targetBuildIdentity(update: Update): string | null {
  const raw = (update as Update & { rawJson?: Record<string, unknown> }).rawJson ?? {};
  const value = raw.build_git_sha;
  return typeof value === "string" && value.trim() ? value.trim() : null;
}

export type UpdaterPhase =
  | { kind: "idle" }                                                // first ever, no check yet
  | { kind: "checking" }
  | { kind: "up_to_date"; checkedAt: number }
  | { kind: "available"; update: Update; checkedAt: number }
  | { kind: "downloading"; update: Update; received: number; total: number | null }
  | {
      kind: "waiting_for_safe_restart";
      update: Update;
      blockers: UpdateSafetyStatus | null;
      safetyCheckError: string | null;
      checkedAt: number;
    }
  | { kind: "preparing"; update: Update }
  | { kind: "verifying"; update: Update }
  | { kind: "installing"; update: Update }
  | { kind: "ready" }
  | { kind: "error"; message: string; checkedAt: number };

export type UpdateMode = "notify" | "download" | "idle";
type Intent = "install" | "force" | "cache";
interface UpdaterStore {
  panelOpen: boolean;
  stopping: boolean;
  recheckInstall: () => Promise<void>;
  safety: UpdateSafetyStatus | null;
  confirmingForce: boolean;
  prepared: boolean;
  committed: boolean;
  preparationError: string | null;
  downloadIntent: Intent;
  mode: UpdateMode;
  lastInstall: UpdateInstallObservation | null;
  setMode: (mode: UpdateMode) => void;
  setPanelOpen: (open: boolean) => void;
  prepareForce: () => Promise<void>;
  cancelForce: () => void;
  cancelInstall: () => Promise<void>;
  phase: UpdaterPhase;
  currentVersion: string | null;
  pollHandle: number | null;
  safeRetryHandle: number | null;
  progressListening: boolean;
  dismissedVersion: string | null;        // user dismissed this version's banner; new versions still show
  forceRequested: boolean;                // user chose to interrupt running work for this update
  updateMinimized: boolean;               // waiting window shrunk to a chip; waiting continues
  waitingSince: number | null;            // when the current wait for a download began

  initialize: () => Promise<void>;        // start polling, fetch current version
  checkNow: () => Promise<void>;          // user-triggered check
  install: () => Promise<void>;
  forceInstall: () => Promise<void>;      // user-confirmed: install now, interrupting running work
  retryInstall: () => Promise<void>;      // user-requested: clear a failed attempt and start over
  setUpdateMinimized: (minimized: boolean) => void;
  dismiss: () => void;                    // hide banner for this version
}

export function downloadPercent(received: number, total: number | null): number | null {
  if (!total || !Number.isSafeInteger(total) || total < received || !Number.isSafeInteger(received) || received < 0) return null;
  // Only the native, signature-verified completion event ends this phase.
  return Math.min(99, Math.floor(received / total * 100));
}
export function formatUpdateBytes(bytes: number) {
  if (bytes < 1024) return Math.max(0, bytes) + " B";
  if (bytes < 1048576) return (bytes / 1024).toFixed(1) + " KB";
  return (bytes / 1048576).toFixed(1) + " MB";
}
function unresolved(s: UpdateSafetyStatus | null) {
  return ["observe_only", "still_unknown", "conflict"].includes(s?.update_install_state ?? "");
}
const modeKey = "cf.updater.mode";
const skipKey = "cf.updater.skip";
function preference(key: string) {
  try { return window.localStorage?.getItem(key); } catch { return undefined; }
}
function persist(key: string, value: string) {
  try {
    window.localStorage?.setItem(key, value);
    return preference(key) === value;
  } catch { return false; }
}
function readMode(): UpdateMode {
  const mode = preference(modeKey);
  return mode === "download" || mode === "idle" ? mode : "notify";
}
const target = (update: Update) => ({ targetVersion: update.version, targetBuild: targetBuildIdentity(update) });
const identity = (update: Update) => JSON.stringify(target(update));
const preview = (update: Update) => invoke<UpdateSafetyStatus>("preview_update_install", target(update));
const available = (update: Update) => ({ kind: "available" as const, update, checkedAt: Date.now() });
function newerRelease(candidate: Update, current: Update) {
  const release = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/;
  return candidate.available && /^[0-9a-f]{40}$/.test(targetBuildIdentity(candidate) ?? "")
    && release.test(candidate.version) && release.test(current.version)
    && candidate.version.localeCompare(current.version, "en", { numeric:true }) > 0;
}

function idleForReplacement(safety: UpdateSafetyStatus | null, update: Update) {
  return safety?.safe_to_restart === true && safety.restart_reserved === false && safety.locked === false
    && countUpdateBlockers(safety) === 0 && safety.update_install_state === null && !safety.update_receipt_id
    && safety.target_version === update.version && safety.target_build === targetBuildIdentity(update);
}

const initialAttempt = {
  stopping: false, prepared: false, committed: false, confirmingForce: false, forceRequested: false, safety: null,
  waitingSince: null, preparationError: null, safeRetryHandle: null, downloadIntent: "install" as const,
};

export const useUpdaterStore = create<UpdaterStore>((set, get) => {
  // Cancellation invalidates pending IPC replies even when the next attempt targets the same version.
  let generation = 0;
  let downloadFailures = 0;
  let executing = false;
  let resumeWait = false;
  let lastInput = 0;
  let initializing: Promise<void> | undefined;
  function stopTimer() {
    const handle = get().safeRetryHandle;
    if (handle != null) window.clearTimeout(handle);
    set({ safeRetryHandle: null });
  }
  function reschedule() {
    stopTimer();
    if (get().confirmingForce) return;
    set({ safeRetryHandle: window.setTimeout(() => {
      set({ safeRetryHandle: null });
      const {phase, waitingSince, forceRequested}=get();
      if (phase.kind==="waiting_for_safe_restart" && unresolved(phase.blockers)) {
        void get().recheckInstall().then(() => {
          if (get().phase===phase && Date.now()-(get().waitingSince??0)<60000) reschedule();
        });
      } else if (waitingSince != null && Date.now() - waitingSince >= UPDATE_AUTO_RETRY_MS
          && isUpdateStalled(phase, waitingSince, forceRequested)) {
        void get().retryInstall();
      } else void advance("install");
    }, SAFE_RESTART_RETRY_MS) });
  }
  function wait(update: Update, blockers: UpdateSafetyStatus | null, safetyCheckError: string | null = null) {
    const now = Date.now();
    set({
      safety: blockers, waitingSince: get().waitingSince ?? now,
      phase: { kind: "waiting_for_safe_restart", update, blockers, safetyCheckError, checkedAt: now },
    });
    reschedule();
  }
  function progress({ payload: p }: { payload: UpdateInstallProgress }) {
    const { phase } = get();
    if (!("update" in phase) || phase.kind === "available") return;
    const { update } = phase;
    if (update.version !== p.target_version || targetBuildIdentity(update) !== p.target_build) return;
    if (p.phase === "failed") {
      if (get().committed) {
        wait(update, null, "安装未完成，正在核对结果。");
      }
      return;
    }
    if (phase.kind === "installing") return;
    if (p.phase === "installing" || p.phase === "verifying") {
      stopTimer();
      set({ phase: { kind: p.phase, update } });
      return;
    }
    if (phase.kind === "verifying" || !Number.isSafeInteger(p.received) || p.received < 0) return;
    const previous = phase.kind === "downloading" ? phase : null;
    const received = Math.max(previous?.received ?? 0, p.received);
    const total = previous?.total ?? (downloadPercent(received, p.total) == null ? null : p.total);
    stopTimer();
    set({ phase: { kind: "downloading", update, received, total } });
  }
  async function inspect(update: Update) {
    if (!targetBuildIdentity(update)) return;
    const phase = get().phase;
    const safety = await preview(update).catch(() => null);
    if (get().phase === phase && !executing && !get().confirmingForce) set({ safety });
  }

  async function offer(update: Update) {
    set({...initialAttempt,phase:available(update)});
    const mode = get().mode;
    if (mode !== "notify" && preference(skipKey) !== identity(update)) {
      await advance(mode === "idle" ? "install" : "cache");
    } else if (get().panelOpen) await inspect(update);
  }

  // "committed" also covers a queued objective. Only a fresh native preview
  // can tell whether the old target is still idle, with no pending receipt.
  async function retry(checkOnly = false): Promise<void> {
    const { phase, committed, waitingSince, forceRequested, confirmingForce } = get();
    if (phase.kind !== "waiting_for_safe_restart" || executing || confirmingForce || unresolved(phase.blockers)) return;
    const { update, blockers } = phase;
    const refresh = !forceRequested && !blockers?.restart_reserved && !blockers?.update_receipt_id
      && (blockers?.update_install_state == null || blockers.update_install_state === "queued")
      && isUpdateStalled(phase, waitingSince, forceRequested);
    if (checkOnly && !refresh) return;

    const epoch = ++generation;
    executing = true;
    stopTimer();
    let candidate: Update | null = null;
    try {
      if (refresh) {
        candidate = await check({timeout: 10_000}).catch(() => null);
        if (get().phase !== phase) return;
        if (candidate && newerRelease(candidate, update)) {
          const safety = await preview(update).catch(() => null);
          if (get().phase !== phase) return;
          if (!idleForReplacement(safety, update)) {
            set({ waitingSince:Date.now() });
            wait(update, safety, safety ? null : "无法核对当前工作状态，稍后将自动重试。");
            return;
          }
          const replacement = candidate;
          candidate = null;
          void update.close?.().catch(() => {});
          executing = false;
          // Re-enter the normal offer path. Neither consent nor the cached
          // verification, checkpoint or install request transfers to this build.
          return offer(replacement);
        }
      }
      if (checkOnly) { reschedule(); return; }
      if (committed && targetBuildIdentity(update)) {
        await invoke("retry_update_install",target(update));
        if (get().phase !== phase) return;
      }
      set({waitingSince:Date.now()});
      executing = false;
      return advance("install");
    } catch {
      if (get().phase !== phase) return;
      set({preparationError:"安装状态暂时不可用，将自动核对。", waitingSince:Date.now()});
      reschedule();
    } finally {
      if (generation === epoch) executing = false;
      if (candidate && candidate !== update) void candidate.close?.().catch(() => {});
    }
  }

  function recoverDownload(update: Update, intent: Intent, cause: unknown) {
    const invalid = /signature|签名|校验|manifest.*mismatch|different target/i.test(String(cause));
    const delay = [5000,30000,120000][downloadFailures++];
    if (invalid || !delay) {
      persist(skipKey, identity(update));
      set({
        phase: available(update),
        preparationError: invalid ? "更新包未通过验证，已停止本次更新。" : "未能下载更新，已保留当前版本。可查看网络和可用空间。",
      });
      return;
    }
    const current = generation;
    set({
      phase: {kind:"preparing",update},
      preparationError: "下载暂时中断，将自动恢复。当前工作不受影响。",
      safeRetryHandle:window.setTimeout(()=>{
        if (current !== generation) return;
        set({safeRetryHandle:null,phase:available(update)});
        void advance(intent,undefined,true);
      },delay),
    });
  }

  async function advance(intent: Intent, consent?: string, recovering=false): Promise<void> {
    const { phase } = get();
    if (executing || (phase.kind !== "available" && phase.kind !== "waiting_for_safe_restart")) return;
    if (get().confirmingForce && !consent) return;
    const { update } = phase;
    if (!recovering) downloadFailures=0;
    const binding = target(update);
    const epoch = ++generation;
    const stale = () => epoch !== generation;
    executing = true;
    stopTimer();
    set({ stopping: !!consent, downloadIntent: intent, preparationError: null, confirmingForce: false });
    try {
      if (!binding.targetBuild) {
        wait(update, null, "更新清单缺少 build_git_sha，暂时无法更新。");
        return;
      }
      if (!get().prepared && !get().committed) {
        set({ phase: { kind: "preparing", update } });
        try {
          await invoke("prepare_update_install", binding);
        } catch (err) {
          if (!stale()) recoverDownload(update,intent,err);
          return;
        }
        if (stale()) return;
        set({ prepared: true });
      }
      if (!get().committed) {
        const safety = await preview(update);
        if (stale()) return;
        set({ safety });
        if (intent === "cache") { set({ phase: available(update) }); return; }
        if (!safety || unresolved(safety)) { wait(update, safety); return; }
        if (intent === "force" && !consent && (countUpdateBlockers(safety) > 0 || safety.locked || !get().panelOpen)) {
          if (resumeWait) wait(update, safety);
          else set({ phase: available(update) });
          if (!safety.force_token || safety.locked || countUpdateBlockers(safety) === 0) {
            set({ preparationError: safety.locked ? "请在解锁后继续。" :
              countUpdateBlockers(safety) ? "当前工作无法安全中断，请等任务结束后更新。" : null });
          } else if (get().panelOpen) {
            stopTimer();
            set({ confirmingForce: true });
          }
          return;
        }
        if (consent && (safety.locked || safety.force_token !== consent || !get().panelOpen)) {
          if (resumeWait) wait(update, safety);
          else set({ phase: available(update) });
          set({ preparationError: "运行中的任务已变化，请重新查看受影响的任务。" });
          return;
        }
        if (!consent && (safety.locked || !safety.safe_to_restart || countUpdateBlockers(safety) > 0 ||
          (lastInput && Date.now() - lastInput < 5000))) {
          wait(update, safety);
          return;
        }
        try {
          await saveUpdateWorkspace(binding.targetVersion, binding.targetBuild);
        } catch {
          if (!stale()) {
            wait(update, safety);
            set({ preparationError: "工作尚未保存，已暂停安装。输入、附件和存储状态恢复后会自动继续。" });
          }
          return;
        }
        if (stale()) return;
        if (consent) {
          if (!get().panelOpen) { set({phase:available(update)}); return; }
          try {
            await invoke("force_update_install", { ...binding, forceToken: consent });
          } catch {
            if (!stale()) {
              if (resumeWait) wait(update, safety); else set({ phase: available(update) });
              set({ preparationError: "工作状态已变化，未继续强制升级。请重新核对。" });
            }
            return;
          }
          if (stale()) return;
          set({ forceRequested: true, waitingSince: Date.now(), downloadIntent: "install" });
          wait(update, safety);
          return;
        }
        set({ committed: true });
      }
      // Only the backend supervisor may mutate the app, using its exact owner + epoch permit.
      const safety = await invoke<UpdateSafetyStatus>("reserve_update_install", { ...binding, requireIdle:true });
      if (stale() || ["downloading", "installing", "ready"].includes(get().phase.kind)) return;
      if (safety && safety.update_install_state === null) set({committed:false});
      if (safety?.update_install_state === "applied") {
        set({ ...initialAttempt, currentVersion: update.version, phase: {kind:"up_to_date",checkedAt:Date.now()} });
        return;
      }
      wait(update, safety);
      const state = get();
      if (state.waitingSince != null && Date.now() - state.waitingSince >= UPDATE_AUTO_RETRY_MS &&
          isUpdateStalled(state.phase, state.waitingSince, state.forceRequested) && !unresolved(safety)) {
        // Work can finish during the safety poll, after the timer checked
        // for a stall. Use the same refresh path in that race.
        executing = false;
        return retry();
      }
    } catch {
      if (stale()) return;
      if (intent !== "install" && !resumeWait) {
        set({ phase: available(update), preparationError: "无法核对当前任务，没有中断任何工作。" });
      } else wait(update, null, "无法核对当前工作状态，稍后将自动重试。");
    } finally {
      if (!stale()) { executing = false; set({stopping:false}); }
    }
  }
  return {
    ...initialAttempt,
    phase: { kind: "idle" }, currentVersion: null, pollHandle: null,
    progressListening: false, dismissedVersion: null, updateMinimized: false,
    panelOpen: false, lastInstall: null, mode: readMode(),
    initialize: async () => {
      if (initializing) return initializing;
      initializing = (async () => {
        if (!get().progressListening) {
          set({ progressListening: true });
          try { await listen<UpdateInstallProgress>("update-install-progress", progress); }
          catch { set({ progressListening: false }); }
        }
        if (get().pollHandle !== null) return;
        try { set({ currentVersion: await getVersion() }); } catch (e) { console.warn("[updater] getVersion failed:", e); }
        try {
          const observation = await invoke<UpdateInstallObservation | null>("observe_update_install");
          if (observation) set({lastInstall:observation});
          if (observation?.state === "applied" && !("update" in get().phase)) {
            set({currentVersion: observation.target_version, phase: {kind:"up_to_date",checkedAt:Date.now()}});
          }
        } catch { /* never infer installation from missing evidence */ }
        if ((import.meta as {env?:{DEV?:boolean}}).env?.DEV) return;
        const activity = () => { lastInput = Date.now(); };
        for (const type of ["input","keydown","pointerdown"]) window.addEventListener(type,activity,{capture:true,passive:true});
        set({ pollHandle: window.setInterval(() => void get().checkNow(), POLL_INTERVAL_MS) });
        void get().checkNow();
      })();
      try { await initializing; } finally { initializing = undefined; }
    },
    setMode: mode => {
      if (!persist(modeKey, mode)) { set({ mode:"notify" }); return; }
      set({mode});
      const {phase} = get();
      if (phase.kind === "available" && mode !== "notify" && preference(skipKey) !== identity(phase.update)) {
        void advance(mode === "idle" ? "install" : "cache");
      }
    },
    checkNow: async () => {
      const { phase } = get();
      if (phase.kind === "waiting_for_safe_restart") return retry(true);
      if (executing || phase.kind === "checking" || ("update" in phase && phase.kind !== "available") ||
          phase.kind === "ready" || get().confirmingForce || get().prepared) return;
      set({phase:{kind:"checking"}});
      try {
        const update = await check();
        if (!update?.available) {
          set({phase:{kind:"up_to_date",checkedAt:Date.now()}});
          return;
        }
        await offer(update);
      } catch {
        set({phase:{kind:"error",message:"暂时无法检查更新，网络恢复后会按计划检查。",checkedAt:Date.now()}});
      }
    },
    setPanelOpen: panelOpen => {
      set({panelOpen,updateMinimized:!panelOpen});
      if (!panelOpen) get().cancelForce();
      else {
        const {phase}=get();
        if (phase.kind === "available") void inspect(phase.update);
      }
    },
    recheckInstall: async () => {
      const {phase} = get();
      if (phase.kind !== "waiting_for_safe_restart" || !unresolved(phase.blockers)) return;
      const receipt = await invoke<UpdateInstallObservation | null>("observe_update_install").catch(() => null);
      if (!receipt || get().phase !== phase) return;
      set({lastInstall:receipt});
      if (receipt.state === "applied" && receipt.target_version === phase.update.version &&
          receipt.target_build === targetBuildIdentity(phase.update)) {
        stopTimer();
        set({...initialAttempt,currentVersion:receipt.target_version,phase:{kind:"up_to_date",checkedAt:Date.now()}});
      }
    },
    install: () => advance("install"),
    prepareForce: async () => {
      if (executing || get().committed || get().forceRequested) return;
      resumeWait = get().phase.kind === "waiting_for_safe_restart";
      await advance("force");
    },
    forceInstall: async () => {
      const {safety,confirmingForce,panelOpen}=get();
      if (panelOpen && confirmingForce && safety?.force_token) await advance("force",safety.force_token);
    },
    cancelForce: () => {
      if (!get().confirmingForce) return;
      set({confirmingForce:false,downloadIntent:"install"});
      if (resumeWait) reschedule();
    },
    cancelInstall: async () => {
      const {phase,committed,forceRequested}=get();
      if (!("update" in phase) || committed || forceRequested || get().stopping) return;
      const binding=target(phase.update);
      ++generation;
      executing=false;
      stopTimer();
      if (!persist(skipKey, identity(phase.update))) set({mode:"notify"});
      set({...initialAttempt,phase:available(phase.update)});
      try { await invoke("cancel_update_download",binding); } catch { /* No install admitted. */ }
      if (typeof indexedDB !== "undefined") await discardUpdateWorkspace().catch(()=>{});
    },
    retryInstall: () => retry(),
    setUpdateMinimized: minimized => get().setPanelOpen(!minimized),
    dismiss: () => {
      const {phase}=get();
      if (phase.kind==="available") set({dismissedVersion:phase.update.version});
      get().setPanelOpen(false);
    },
  };
});
