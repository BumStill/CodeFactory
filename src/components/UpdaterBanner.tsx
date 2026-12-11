// SPDX-License-Identifier: Apache-2.0
import { useEffect } from "react";
import { Minus, RefreshCw, CheckCircle, AlertCircle } from "lucide-react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { UpdateBlockerChoice } from "./UpdateBlockerChoice";
import { UpdateStalledChoice } from "./UpdateStalledChoice";
import {
  canChooseUpdateTiming,
  countUpdateBlockers,
  describeUpdateObjectiveBlockers,
  isUpdateStalled,
  useUpdaterStore,
} from "../stores/updater";

/**
 * Renders release notes without loading remote images or navigating the app.
 */
export function UpdateReleaseNotes({ body }: { body: string }) {
  return (
    <div tabIndex={0} role="region" aria-label="发版说明" className="prose prose-sm max-h-[min(32vh,14rem)] max-w-none overflow-auto rounded-[var(--r-s)] bg-[var(--panel)] p-2 [overflow-wrap:anywhere] [--tw-prose-body:var(--ink2)] [--tw-prose-headings:var(--ink)] [--tw-prose-bold:var(--ink)] [--tw-prose-bullets:var(--muted)] [--tw-prose-links:var(--acc)] [--tw-prose-code:var(--ink)] [--tw-prose-pre-code:var(--ink)] [--tw-prose-pre-bg:var(--code)] [--tw-prose-quotes:var(--ink2)] [--tw-prose-counters:var(--ink2)]">
      <ReactMarkdown remarkPlugins={[remarkGfm]} skipHtml disallowedElements={["img", "a"]} unwrapDisallowed>{body}</ReactMarkdown>
    </div>
  );
}

// The global instance polls; the available-only instance lives in the session rail.
export function UpdaterBanner({ availableOnly = false }: { availableOnly?: boolean }) {
  const phase = useUpdaterStore((s) => s.phase);
  const dismissedVersion = useUpdaterStore((s) => s.dismissedVersion);
  const initialize = useUpdaterStore((s) => s.initialize);
  const install = useUpdaterStore((s) => s.install);
  const dismiss = useUpdaterStore((s) => s.dismiss);
  const minimized = useUpdaterStore((s) => s.updateMinimized);
  const setMinimized = useUpdaterStore((s) => s.setUpdateMinimized);
  const waitingSince = useUpdaterStore((s) => s.waitingSince);
  const forceRequested = useUpdaterStore((s) => s.forceRequested);

  useEffect(() => { if (!availableOnly) void initialize(); }, [availableOnly, initialize]);

  if (availableOnly) {
    if (phase.kind !== "available" || phase.update.version === dismissedVersion) return null;
    return (
      <details key={phase.update.version} className="group mx-1.5 my-1.5 min-w-0 shrink-0 rounded-[var(--r-s)] border border-[var(--line)] bg-[var(--side)] text-[var(--ink)]">
        <summary className="cursor-pointer truncate rounded-[var(--r-s)] px-2 py-1.5 text-caption font-medium group-open:bg-[var(--sel)] hover:!bg-[var(--hover)] focus-visible:outline focus-visible:outline-[var(--acc)]">
          {`有可用更新：v${phase.update.version}`}
        </summary>
        <div className="border-t border-[var(--line)] p-2">
          {phase.update.body && <UpdateReleaseNotes body={phase.update.body} />}
          <div className="flex flex-wrap items-center justify-end gap-1 text-caption">
            <button type="button" onClick={dismiss} className="rounded-[var(--r-s)] px-2 py-1 hover:bg-[var(--hover)]">稍后</button>
            <button type="button" onClick={() => void install()} className="rounded-[var(--r-s)] px-2 py-1 font-medium text-[var(--acc)] hover:bg-[var(--hover)]">立即安装</button>
          </div>
        </div>
      </details>
    );
  }


  // Banner is visible only during user-actionable phases. "checking" /
  // "up_to_date" / "idle" / "error" stay in the header pill instead so the
  // banner doesn't flicker every poll cycle.
  const visible =
    phase.kind === "downloading" ||
    phase.kind === "waiting_for_safe_restart" ||
    phase.kind === "installing" ||
    phase.kind === "ready";
  const observingUnknownInstall =
    phase.kind === "waiting_for_safe_restart" &&
    (phase.blockers?.update_install_state === "still_unknown" ||
      phase.blockers?.update_install_state === "observe_only");
  const startingDownload =
    phase.kind === "waiting_for_safe_restart" &&
    !observingUnknownInstall &&
    !phase.safetyCheckError &&
    phase.blockers?.update_install_state === "queued" &&
    countUpdateBlockers(phase.blockers) === 0;
  const stalled = isUpdateStalled(phase, waitingSince, forceRequested);
  if (!visible) return null;

  if (phase.kind === "waiting_for_safe_restart" && minimized && !stalled) {
    return (
      <button
        type="button"
        onClick={() => setMinimized(false)}
        title="打开更新窗口"
        className="fixed top-3 right-3 z-50 flex items-center gap-1.5 rounded-full border border-accent/40 bg-surface-2 px-2.5 py-1 text-caption text-amber-700 dark:text-amber-300 shadow-lg hover:bg-surface-3 transition-colors"
      >
        <RefreshCw size={14} />
        等待更新 · {countUpdateBlockers(phase.blockers)}
      </button>
    );
  }

  return (
    <div className="fixed top-3 right-3 z-50 w-80 rounded-lg border border-accent/40 bg-surface-2 shadow-2xl overflow-hidden">
      {phase.kind === "downloading" && (
        <div className="p-3 space-y-2">
          <div className="flex items-center gap-2 text-label text-gray-300">
            <RefreshCw size={14} className="text-accent animate-spin motion-reduce:animate-none" />
            <span>正在下载更新…</span>
          </div>
          <div className="h-1 bg-surface-3 rounded-full overflow-hidden">
            <div
              className="h-full bg-accent transition-all duration-300"
              style={{
                width: phase.total
                  ? `${Math.min(100, (phase.received / phase.total) * 100)}%`
                  : "30%",
              }}
            />
          </div>
          <div className="text-caption text-gray-600 text-right tabular-nums">
            {(phase.received / 1024 / 1024).toFixed(1)} MB
            {phase.total && ` / ${(phase.total / 1024 / 1024).toFixed(1)} MB`}
          </div>
        </div>
      )}

      {phase.kind === "installing" && (
        <div className="flex items-center gap-2 p-3 text-label text-gray-300">
          <RefreshCw size={14} className="text-accent animate-spin motion-reduce:animate-none" />
          <span>安装中…</span>
        </div>
      )}

      {phase.kind === "waiting_for_safe_restart" && (
        <div className="p-3 space-y-1 text-label text-amber-700 dark:text-amber-300">
          <div className="flex items-center gap-2">
            <RefreshCw size={14} />
            <span className="flex-1">
              {stalled
                ? "更新没有开始"
                : observingUnknownInstall
                ? "正在核对上次安装结果…"
                : startingDownload
                  ? "安全检查已通过，正在启动下载…"
                : "更新已排队，正在等待安全安装…"}
            </span>
            <button
              type="button"
              onClick={() => setMinimized(true)}
              aria-label="收起"
              title="收起，继续在后台等待"
              className="p-0.5 text-gray-600 hover:text-gray-300 transition-colors"
            >
              <Minus size={14} />
            </button>
          </div>
          {stalled ? (
            <UpdateStalledChoice version={phase.update.version} detail={phase.safetyCheckError} />
          ) : observingUnknownInstall ? (
            <p className="text-caption text-gray-500">
              当前仅观察目标版本与 build_git_sha，不会重复安装未知结果。
            </p>
          ) : startingDownload ? (
            <p className="text-caption text-gray-500">
              后端正在取得安装许可；下载开始后会显示实时进度。
            </p>
          ) : (
            <p className="text-caption text-gray-500">
              当前 {countUpdateBlockers(phase.blockers)} 项本地执行仍在运行。
            </p>
          )}
          {stalled ? null : canChooseUpdateTiming(phase.blockers) ? (
            <UpdateBlockerChoice blockers={phase.blockers} />
          ) : describeUpdateObjectiveBlockers(phase.blockers) && (
            <p className="text-caption text-gray-500">
              {describeUpdateObjectiveBlockers(phase.blockers)}。
            </p>
          )}
        </div>
      )}

      {phase.kind === "ready" && (
        <div className="flex items-center gap-2 p-3 text-label text-green-400">
          <CheckCircle size={14} />
          <span>已安装，正在重启…</span>
        </div>
      )}

      {/* error phase intentionally not shown in the floating banner — it
          sits in the header pill so transient network errors don't yank
          attention with a giant popup. */}
      {false && phase.kind === "error" && (
        <div className="p-3 flex items-start gap-2 text-label text-red-400">
          <AlertCircle size={14} className="shrink-0 mt-0.5" />
          <span className="flex-1 break-words">更新失败</span>
        </div>
      )}
    </div>
  );
}
