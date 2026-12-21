// SPDX-License-Identifier: Apache-2.0
import { useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { AlertTriangle, ArrowUpCircle, CheckCircle, Clock, Download, RefreshCw, ShieldCheck, X, type LucideIcon } from "lucide-react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { UpdateBlockerChoice } from "./UpdateBlockerChoice";
import { UpdateStalledChoice } from "./UpdateStalledChoice";
import { observingInstall, UpdateDownloadProgress } from "./UpdateStatusPill";
import { countUpdateBlockers, isUpdateStalled, useUpdaterStore } from "../stores/updater";

/** Keep the human-facing changes, not the install instructions or internal references. */
export function UpdateReleaseNotes({ body }: { body: string }) {
  const notes = body.split(/^#{1,6}\s+(?:Install(?:ation)?|安装说明)\s*$/im)[0]
    .replace(/^-{3,}\s*$/gm, "")
    .replace(/^#{1,6}\s+[^\p{L}\n]*(?:Bug Fixes|Features|Other Changes)\s*$/gimu, "")
    .replace(/^-\s+\*\*[\w-]+\*\*:\s*/gm, "- ")
    .replace(/\s*[（(](?:CF-[A-Z-]+\d+[A-Z]*|#\d+)[）)]/gi, "")
    .trim();
  if (!notes) return null;
  return (
    <div tabIndex={0} role="region" aria-label="发版说明" className="update-notes">
      <ReactMarkdown remarkPlugins={[remarkGfm]} skipHtml disallowedElements={["img", "a"]} unwrapDisallowed>{notes}</ReactMarkdown>
    </div>
  );
}

function Heading({ icon: Icon, children, subtitle, caution = false }: {
  icon: LucideIcon; children: ReactNode; subtitle?: string; caution?: boolean;
}) {
  return (
    <header>
      <span className={caution ? "update-symbol caution" : "update-symbol"}><Icon size={24} aria-hidden /></span>
      <div><h2 id="update-title" aria-live="polite">{children}</h2>{subtitle && <small>{subtitle}</small>}</div>
    </header>
  );
}

function UpdateContent({ stalled }: { stalled: boolean }) {
  const {
    phase, confirmingForce, safety, prepared, forceRequested, committed, preparationError, downloadIntent,
    currentVersion, checkNow, setPanelOpen, cancelInstall, stopping, recheckInstall,
  } = useUpdaterStore();
  const version = "update" in phase ? `贝壳 ${phase.update.version}` : undefined;
  const current = currentVersion ? `当前版本 ${currentVersion}` : undefined;
  const close = <button type="button" className="primary" onClick={() => setPanelOpen(false)}>收起</button>;
  const error = preparationError && <p role="alert" className="update-caution">{preparationError}</p>;

  if (stopping) return <Heading icon={Clock} subtitle={version}>正在保存工作并停止任务</Heading>;
  switch (phase.kind) {
    case "available":
    case "waiting_for_safe_restart": {
      const waiting = phase.kind === "waiting_for_safe_restart";
      const blockers = waiting ? phase.blockers : safety;
      if (observingInstall(phase)) {
        return (
          <>
            <Heading icon={Clock} subtitle={version}>正在核对更新结果</Heading>
            <p>尚未收到启动确认。贝壳会继续核对，不会重复安装或再次重启。</p>
            {error}
            <footer>
              <button type="button" onClick={() => void recheckInstall()}>重新核对</button>
              {close}
            </footer>
          </>
        );
      }
      if (stalled) {
        return (
          <>
            <Heading icon={AlertTriangle} subtitle={version} caution>更新没有开始</Heading>
            {error}
            <UpdateStalledChoice version={phase.update.version} />
          </>
        );
      }
      if (confirmingForce) {
        return (
          <>
            <Heading icon={AlertTriangle} subtitle={prepared ? "更新包已通过校验" : undefined} caution>
              强制升级到 {phase.update.version}？
            </Heading>
            {error}
            <UpdateBlockerChoice blockers={blockers} waiting={waiting} />
          </>
        );
      }
      if (!waiting) {
        return (
          <>
            <Heading icon={prepared ? CheckCircle : ArrowUpCircle} subtitle={prepared ? `${version} 已下载并校验` : current}>
              {prepared ? "更新已准备好" : version}
            </Heading>
            {error}
            {phase.update.body && <UpdateReleaseNotes body={phase.update.body} />}
            <UpdateBlockerChoice blockers={blockers} waiting={false} />
          </>
        );
      }
      if (forceRequested) {
        return (
          <>
            <Heading icon={Clock} subtitle={version}>正在停止任务</Heading>
            {error || <p>等待任务安全停止，随后将自动安装并重启。</p>}
          </>
        );
      }
      const checking = !blockers || (!blockers.locked && !countUpdateBlockers(blockers));
      return (
        <>
          <Heading icon={Clock} subtitle={prepared ? `${version} 已下载并校验` : version}>
            {blockers?.locked ? "等待解锁后更新" : checking ? "正在准备更新" : "等任务完成后更新"}
          </Heading>
          {error}
          {checking ? (
            <>
              <p>正在核对安装条件，确认安全后会自动安装并重启。</p>
              <footer>
                {!committed && <button type="button" onClick={() => void cancelInstall()}>取消安排</button>}
                {close}
              </footer>
            </>
          ) : <UpdateBlockerChoice blockers={blockers} waiting />}
        </>
      );
    }
    case "preparing":
    case "downloading":
    case "verifying":
      return (
        <>
          <Heading icon={phase.kind === "verifying" ? ShieldCheck : Download} subtitle={version}>
            {phase.kind === "verifying" ? "正在校验更新包" : phase.kind === "preparing" ? "准备下载" : "正在下载更新"}
          </Heading>
          {error}
          {phase.kind === "downloading" ? <UpdateDownloadProgress received={phase.received} total={phase.total} /> : (
            <div className="update-measure">
              <RefreshCw size={14} className="animate-spin motion-reduce:animate-none" aria-hidden />
              {phase.kind === "verifying" ? "下载完成，正在验证签名和文件完整性…" : "正在连接更新服务…"}
            </div>
          )}
          <p>{downloadIntent === "force" ? "当前任务继续运行。校验通过后，需你确认才会中断任务。"
            : downloadIntent === "cache" ? "下载并验证后会提示你选择升级时间。"
            : "可以继续工作。校验通过且任务结束后，贝壳会自动安装并重启。"}</p>
          <footer>
            {!committed && <button type="button" onClick={() => void cancelInstall()}>取消更新</button>}
            {close}
          </footer>
        </>
      );
    case "installing":
      return <><Heading icon={RefreshCw} subtitle={version}>正在安装更新</Heading><p>安装完成后将自动重启。</p></>;
    case "ready":
      return <Heading icon={RefreshCw}>正在重启贝壳</Heading>;
    case "error":
      return (
        <>
          <Heading icon={AlertTriangle} subtitle={current} caution>暂时无法检查更新</Heading>
          {error || <p>请检查网络连接，贝壳也会稍后自动检查。</p>}
          <footer><button type="button" className="primary" onClick={() => void checkNow()}>重新检查</button></footer>
        </>
      );
    case "up_to_date":
      return <Heading icon={CheckCircle} subtitle={current}>已是最新版本</Heading>;
    default:
      return <Heading icon={RefreshCw} subtitle={current}>正在检查更新</Heading>;
  }
}

// Matching the receipt alone is insufficient. Wait for the workspace to
// restore its editor before announcing success, without focusing a dialog.
function useRestoredVersion() {
  const [version, setVersion] = useState<string>();
  useLayoutEffect(() => {
    let timer: number | undefined;
    const restored = () => {
      const { lastInstall, currentVersion } = useUpdaterStore.getState();
      if (lastInstall?.state !== "applied" || lastInstall.target_version !== currentVersion) return;
      setVersion(currentVersion);
      window.clearTimeout(timer);
      timer = window.setTimeout(() => setVersion(undefined), 3000);
    };
    window.addEventListener("beike:update-restored", restored);
    return () => {
      window.clearTimeout(timer);
      window.removeEventListener("beike:update-restored", restored);
    };
  }, []);
  return version;
}

/** One panel for workspace and settings. Background transfer never reopens a dismissed panel. */
export function UpdaterBanner() {
  const restored = useRestoredVersion();
  const phase = useUpdaterStore(s => s.phase);
  const open = useUpdaterStore(s => s.panelOpen);
  const setOpen = useUpdaterStore(s => s.setPanelOpen);
  const initialize = useUpdaterStore(s => s.initialize);
  const confirming = useUpdaterStore(s => s.confirmingForce);
  const since = useUpdaterStore(s => s.waitingSince);
  const forcing = useUpdaterStore(s => s.forceRequested);
  const stalled = !observingInstall(phase) && isUpdateStalled(phase, since, forcing);
  const panel = useRef<HTMLElement>(null);

  useEffect(() => { void initialize(); }, [initialize]);
  useEffect(() => { if (stalled) setOpen(true); }, [stalled, setOpen]);

  useLayoutEffect(() => {
    const element = panel.current;
    if (!open || !element) return;
    const origin = document.activeElement;
    const cancel = element.querySelector<HTMLButtonElement>("[data-update-cancel]");
    if (confirming && cancel) cancel.focus({ preventScroll: true });
    else if (!stalled) element.focus({ preventScroll: true });
    const keydown = (event: KeyboardEvent) => {
      if (confirming && event.key === "Tab") {
        const controls = element.querySelectorAll<HTMLElement>('button:not(:disabled), [tabindex="0"]');
        const first = controls[0];
        const last = controls[controls.length - 1];
        if (event.shiftKey && document.activeElement === first) {
          event.preventDefault();
          last.focus();
        } else if (!event.shiftKey && document.activeElement === last) {
          event.preventDefault();
          first.focus();
        }
      }
      if (event.key === "Escape" && !event.isComposing) {
        event.preventDefault();
        event.stopPropagation();
        setOpen(false);
      }
    };
    const outside = (event: PointerEvent) => {
      if (event.target instanceof Element && !element.contains(event.target) && !event.target.closest(".update-entry")) setOpen(false);
    };
    document.addEventListener("keydown", keydown, true);
    document.addEventListener("pointerdown", outside, true);
    return () => {
      document.removeEventListener("keydown", keydown, true);
      document.removeEventListener("pointerdown", outside, true);
      if (origin instanceof HTMLElement && element.contains(document.activeElement)) origin.focus({ preventScroll: true });
    };
  }, [open, confirming, setOpen, stalled]);

  if (!open) return restored ? (
    <div className="update-restored" role="status">
      <CheckCircle size={16} aria-hidden />
      已更新到 {restored}，会话和草稿已恢复
    </div>
  ) : null;
  return (
    <section ref={panel} id="update-panel" role="dialog" tabIndex={-1} aria-labelledby="update-title">
      <button type="button" className="update-close" aria-label="关闭更新面板" onClick={() => setOpen(false)}><X size={16} /></button>
      <UpdateContent stalled={stalled} />
    </section>
  );
}
