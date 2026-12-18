// SPDX-License-Identifier: Apache-2.0
import { Check, LoaderCircle } from "lucide-react";
import {
  countUpdateBlockers,
  describeUpdateBlockers,
  useUpdaterStore,
  type UpdateSafetyStatus,
} from "../stores/updater";

function RunningWork({ blockers, confirming = false }: { blockers: UpdateSafetyStatus; confirming?: boolean }) {
  const sessions = blockers.active_sessions ?? [];
  // The backend signals chat/scheduler cancellations per session. Terminals,
  // approvals and leases still block installation; never promise to stop them.
  const lines = describeUpdateBlockers({
    ...blockers,
    active_chat_turns: sessions.length ? 0 : blockers.active_chat_turns,
    active_task_schedulers: sessions.length ? 0 : blockers.active_task_schedulers,
  });
  return (
    <ul className="update-work">
      {sessions.map(({ id, title }) => (
        <li key={id}><LoaderCircle size={14} aria-hidden /><span tabIndex={0} title={title}>{title || "会话正在运行"}</span></li>
      ))}
      {confirming && lines.length > 0 && <li>仍需等待以下工作结束</li>}
      {lines.map(line => <li key={line}><LoaderCircle size={14} aria-hidden /><span>{line}</span></li>)}
    </ul>
  );
}

export function UpdateBlockerChoice({ blockers, waiting }: { blockers: UpdateSafetyStatus | null; waiting: boolean }) {
  const { confirmingForce, prepared, prepareForce, forceInstall, cancelForce, install, dismiss,
    cancelInstall, setPanelOpen, committed } = useUpdaterStore();
  const count = blockers ? countUpdateBlockers(blockers) : 0;
  const locked = blockers?.locked;
  const affected = blockers?.active_sessions?.length ?? 0;
  const canInterrupt = blockers && affected > 0 && !committed && !locked && (!prepared || !!blockers.force_token);
  if (confirmingForce) {
    const valid = canInterrupt && prepared && !!blockers.force_token;
    return (
      <>
        <p>{valid ? `以下 ${affected} 项任务会被中断，贝壳将在安全时重启。` : "暂时无法安全中断任务，请返回核对当前状态。"}</p>
        {blockers && <RunningWork blockers={blockers} confirming />}
        {valid && <p className="update-caution">尚未保存的任务进度可能丢失，重启后需要核对执行结果。</p>}
        <footer>
          <button type="button" data-update-cancel onClick={cancelForce}>取消</button>
          {valid && (
            <button type="button" className="danger" onClick={() => void forceInstall()}>
              中断 {affected} 项任务并升级
            </button>
          )}
        </footer>
      </>
    );
  }

  const busy = count > 0 || locked || !blockers;
  return (
    <>
      {waiting ? (
        <>
          {blockers && count > 0 && <RunningWork blockers={blockers} />}
          <p>{locked ? "解锁后会重新核对运行中的任务。" : "可以继续工作。任务结束且空闲后，贝壳会自动安装并重启。"}</p>
        </>
      ) : (
        <div className="update-timing">
          <strong>
            {busy ? <LoaderCircle size={14} aria-hidden /> : <Check size={16} aria-hidden />}
            {!blockers ? "正在核对运行中的任务" : locked ? "设备已锁屏" : count ? `${count} 项任务正在运行` : "当前没有运行中的任务"}
          </strong>
          {busy ? "空闲时将自动安装并重启。" : "更新包通过校验后，贝壳会自动安装并重启。"}
          {canInterrupt && "强制升级会中断任务。"}
          {blockers && count > 0 && <details><summary>查看任务</summary><RunningWork blockers={blockers} /></details>}
        </div>
      )}
      {count > 0 && !canInterrupt && !locked && <p className="update-caution">当前任务无法安全中断，请等待任务结束。</p>}
      <footer>
        {canInterrupt && <button type="button" className="force" onClick={() => void prepareForce()}>强制升级…</button>}
        {waiting ? (
          <>
            {!committed && <button type="button" onClick={() => void cancelInstall()}>取消安排</button>}
            <button type="button" className="primary" onClick={() => setPanelOpen(false)}>收起</button>
          </>
        ) : (
          <>
            <button type="button" onClick={dismiss}>稍后</button>
            <button type="button" className={busy ? "primary" : "primary wide"} onClick={() => void install()}>
              {busy ? "空闲时更新" : "更新并重启"}
            </button>
          </>
        )}
      </footer>
    </>
  );
}
