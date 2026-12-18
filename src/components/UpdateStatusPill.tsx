// SPDX-License-Identifier: Apache-2.0
import { ArrowUpCircle, ChevronRight, CircleCheck, Clock, Download, RefreshCw, ShieldCheck, TriangleAlert } from "lucide-react";
import {
  countUpdateBlockers,
  downloadPercent,
  formatUpdateBytes,
  isUpdateStalled,
  useUpdaterStore,
  type UpdaterPhase,
} from "../stores/updater";
import "./UpdatePanel.css";

export function UpdateDownloadProgress({ received, total }: { received: number; total: number | null }) {
  const percent = downloadPercent(received, total);
  if (percent === null || !total) {
    return (
      <div className="update-measure">
        <RefreshCw size={14} className="animate-spin motion-reduce:animate-none" aria-hidden />
        {received > 0 ? `已下载 ${formatUpdateBytes(received)}` : "正在连接更新服务…"}
      </div>
    );
  }
  return (
    <div className="update-transfer">
      <div>{formatUpdateBytes(received)} / {formatUpdateBytes(total)}<strong>{percent}%</strong></div>
      <progress aria-label="下载更新包" max={100} value={percent} />
    </div>
  );
}

export function observingInstall(phase: UpdaterPhase) {
  if (phase.kind !== "waiting_for_safe_restart") return false;
  const state = phase.blockers?.update_install_state;
  return state === "still_unknown" || state === "observe_only" || state === "conflict";
}

function useUpdateEntry() {
  const phase = useUpdaterStore(s => s.phase);
  const waitingSince = useUpdaterStore(s => s.waitingSince);
  const prepared = useUpdaterStore(s => s.prepared);
  const forceRequested = useUpdaterStore(s => s.forceRequested);
  const confirming = useUpdaterStore(s => s.confirmingForce);
  const stopping = useUpdaterStore(s => s.stopping);
  const error = useUpdaterStore(s => s.preparationError);
  if (stopping) return { Icon: Clock, text: "正在停止任务" };
  if (observingInstall(phase)) {
    return { Icon: Clock, text: "正在核对更新", title: "系统只读核对，不会重复安装。" };
  }
  if (isUpdateStalled(phase, waitingSince, forceRequested)) return { Icon: TriangleAlert, text: "更新没有开始" };
  if (confirming) return { Icon: TriangleAlert, text: "等待确认", value: "强制升级" };
  if (error) return { Icon: TriangleAlert, text: "更新已暂停", value: "查看原因" };
  switch (phase.kind) {
    case "available":
      return { Icon: prepared ? CircleCheck : ArrowUpCircle, text: prepared ? "已下载更新" : "有新版本", value: phase.update.version };
    case "preparing":
      return { Icon: Download, text: "准备下载" };
    case "downloading": {
      const percent = downloadPercent(phase.received, phase.total);
      return { Icon: Download, text: "正在下载", value: percent === null ? formatUpdateBytes(phase.received) : `${percent}%` };
    }
    case "verifying":
      return { Icon: ShieldCheck, text: "正在校验" };
    case "waiting_for_safe_restart": {
      if (forceRequested) return { Icon: Clock, text: "正在停止任务" };
      if (phase.blockers?.locked) return { Icon: Clock, text: "等待解锁" };
      const count = phase.blockers && countUpdateBlockers(phase.blockers);
      return count
        ? { Icon: Clock, text: "空闲时更新", value: `${count} 项进行中`, title: "任务完成且空闲后会自动安装并重启。" }
        : { Icon: Clock, text: "正在准备更新" };
    }
    case "installing":
      return { Icon: RefreshCw, text: "正在安装" };
    case "ready":
      return { Icon: RefreshCw, text: "正在重启" };
    case "error":
      return { Icon: TriangleAlert, text: "更新检查失败", title: "系统会按计划自动再次检查。" };
    default:
      return null;
  }
}

/** The rail and the narrow header both disclose the same read-only summary. */
export function UpdateStatusPill({ compact = false }: { compact?: boolean }) {
  const entry = useUpdateEntry();
  const open = useUpdaterStore(s => s.panelOpen);
  const setOpen = useUpdaterStore(s => s.setPanelOpen);
  if (!entry) return null;
  const { Icon, text, value, title } = entry;
  return (
    <button
      type="button"
      className={compact ? "update-entry compact" : "update-entry"}
      title={title ?? [text, value].filter(Boolean).join(" ")}
      aria-expanded={open}
      aria-controls={open ? "update-panel" : undefined}
      aria-haspopup="dialog"
      onClick={() => setOpen(!open)}
    >
      <Icon size={16} aria-hidden />
      <span>{text}</span>
      {value && <small>{value}</small>}
      {!compact && <ChevronRight size={14} aria-hidden />}
    </button>
  );
}
