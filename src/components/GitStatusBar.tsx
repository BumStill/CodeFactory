// SPDX-License-Identifier: Apache-2.0
import { useEffect } from "react";
import { FileText } from "lucide-react";
import { useGitStore } from "../stores/git";

interface Props {
  cwd: string | null;
  onOpenChanges: () => void;
  detailsId?: string;
  detailsOpen?: boolean;
}

export function GitStatusBar({ cwd, onOpenChanges, detailsId, detailsOpen = false }: Props) {
  const { status, refreshing, setCwd, refreshStatus } = useGitStore();

  useEffect(() => { setCwd(cwd); }, [cwd, setCwd]);
  useEffect(() => {
    if (!cwd) return;
    void refreshStatus();
    const id = window.setInterval(() => {
      if (document.visibilityState === "visible") void refreshStatus();
    }, 5000);
    return () => window.clearInterval(id);
  }, [cwd, refreshStatus]);

  if (!cwd) return null;
  const count = status?.is_repo ? new Set([
    ...status.staged.map(({ path }) => path),
    ...status.unstaged.map(({ path }) => path),
    ...status.untracked,
  ]).size : 0;
  const label = !status ? "变更 · 正在读取" : `变更 · ${count} 个文件`;

  return (
    <button
      type="button"
      aria-controls={detailsId}
      aria-expanded={detailsOpen}
      aria-busy={refreshing}
      onClick={onOpenChanges}
      className="inline-flex h-11 shrink-0 items-center gap-1.5 whitespace-nowrap rounded-lg border border-border bg-surface-1 px-2 text-caption text-gray-300 hover:bg-surface-3 lg:h-9"
    >
      <FileText size={14} aria-hidden="true" />
      {label}
    </button>
  );
}
