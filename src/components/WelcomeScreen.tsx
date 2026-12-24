// SPDX-License-Identifier: Apache-2.0
import { FolderOpen, MessageSquare, BookOpen, Activity, CodeXml, CircleCheck, type LucideIcon } from "lucide-react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { useChatStore } from "../stores/chat";
import { WelcomeUsageCard } from "./WelcomeUsageCard";
import { folderName } from "../lib/projects";

export function BeikeMark({ size }: { size: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
      <path d="M4 15C0 9 5 3 12 3s12 6 8 12l-6 6h-4z M5 6l6 14M12 3v17M19 6l-6 14M3 11l7 9M21 11l-7 9M9 21h6" />
    </svg>
  );
}

interface Props {
  name?: string;
  /**
   * Called when the user clicks an example prompt. The parent (ChatPage)
   * decides what to do — typically: fill the input box.
   */
  onUsePrompt?: (text: string) => void;
  /** Opens Settings directly on the first-class usage dashboard. */
  onOpenUsage?: () => void;
  /** Resume an existing conversation. Always an explicit, labelled act — this
   *  screen must never move the user into old history as a side effect. */
  onOpenSession?: (id: string) => void;
  /** Re-scope the current draft to a project directory (null = standalone).
   *  Only meaningful while the conversation is still a draft. */
  onPickProject?: (cwd: string | null) => void;
}

// Curated short prompts that hint at what the agent can do, mostly bias
// toward "do something useful with my current project" rather than generic
// LLM chat openers.
const EXAMPLES: { title: string; prompt: string; icon: LucideIcon }[] = [
  {
    title: "了解当前代码库",
    icon: BookOpen,
    prompt:
      "概览这个项目的用途、主要模块和推荐阅读顺序。",
  },
  {
    title: "找出快速改进",
    icon: Activity,
    prompt:
      "检查最近提交，找出三个可以快速完成的小缺陷、缺失测试或过期 TODO。",
  },
  {
    title: "实现一个功能",
    icon: CodeXml,
    prompt:
      "我要添加一个功能。先读取仓库里的约束和规格，再直接实现并验证。",
  },
  {
    title: "审查当前改动",
    icon: CircleCheck,
    prompt:
      "像资深工程师一样审查未提交改动，指出风险、歧义和值得重构的部分。",
  },
];

export function WelcomeScreen({ name = "贝壳", onUsePrompt, onOpenUsage, onOpenSession, onPickProject }: Props) {
  const { sessions, activeSession, draftSession } = useChatStore();

  const scopeCwd = draftSession ? draftSession.cwd : activeSession?.cwd ?? null;
  // One resume list, capped short. The per-project "接着上次说" shortcut that
  // used to live here was a second, unlabelled way back into old history — the
  // exact mis-click this page must not offer — and it duplicated the first row
  // of this list. A start page starts something; history is one explicit list.
  const recentSessions = (sessions ?? [])
    .filter((s) => s.id !== activeSession?.id)
    .slice(0, 3);

  const browseForProject = async () => {
    const dir = await openDialog({ directory: true, title: "选择项目目录" });
    if (dir) onPickProject?.(dir as string);
  };

  // No height or overflow classes here on purpose: the caller owns both.
  // MessageList renders this inside an `absolute inset-0 overflow-y-auto` box,
  // so adding a scroll container here would nest scrollbars.
  return (
    <div>
      <div className="mx-auto max-w-3xl space-y-5 px-4 py-6 sm:px-6">
        <section role="region" aria-label={`${name} 欢迎`} className="flex flex-wrap items-center gap-3">
          <span className="text-indigo-600 dark:text-indigo-400"><BeikeMark size={24} /></span>
          <h1 className="text-display font-semibold text-gray-100">{name}</h1>
          <p className="hidden text-body text-gray-400 min-[750px]:block">带上代码库，说明目标，直接交付。</p>
        </section>

        <WelcomeUsageCard
          anonymous={activeSession?.kind === "anonymous"}
          onOpenUsage={onOpenUsage}
        />

        {/* Resume — deliberately the only path back into old history, and it
            says so. It sits directly under the usage card, i.e. as far from the
            composer as this page allows: as the LAST block it butted up against
            the input box, where a stray click silently opened an old session
            instead of starting the new one the user asked for. */}
        {onOpenSession && recentSessions.length > 0 && (
          <div>
            <h2 className="mb-2.5 text-body font-semibold text-gray-100">继续之前的会话</h2>
            {recentSessions.map((s) => (
              <button
                key={s.id}
                onClick={() => onOpenSession(s.id)}
                className="w-full text-left rounded-[10px] hover:bg-surface-2 px-1 py-2 transition-shadow hover:shadow-sm"
              >
                <div className="flex items-center gap-3">
                  <MessageSquare size={16} className="shrink-0 text-gray-400" aria-hidden />
                  <span className="text-body text-gray-300 truncate flex-1">{s.title || "未命名"}</span>
                  <span className="max-w-[35%] truncate text-caption text-gray-400" title={s.cwd}>
                    {s.kind === "quick" ? "独立任务" : folderName(s.cwd)}
                  </span>
                </div>
              </button>
            ))}
          </div>
        )}

        {/* One quiet line, not a question you must answer first. A blank
            conversation is always valid; attaching a folder is an option the
            user reaches for when they happen to need one. */}
        {draftSession && onPickProject && !scopeCwd && (
          <div className="flex flex-wrap items-center gap-2 px-1 text-caption text-gray-500">
            <span>没有指定目录，不会碰任何代码。</span>
            <button
              onClick={() => void browseForProject()}
              className="inline-flex items-center gap-1 rounded text-accent transition-colors hover:underline"
            >
              <FolderOpen size={14} />
              要在某个目录里干活？
            </button>
          </div>
        )}

        {/* Example prompts */}
        <section className="space-y-2" aria-labelledby="welcome-suggestions-title">
          <h2 id="welcome-suggestions-title" className="text-body font-semibold text-gray-100">可以试试</h2>
          <div className="grid grid-cols-1 gap-2.5 min-[750px]:grid-cols-2">
            {EXAMPLES.map((ex) => (
              <button
                key={ex.title}
                onClick={() => onUsePrompt?.(ex.prompt)}
                title={ex.prompt}
                className="flex min-h-[46px] items-center gap-3 rounded-xl bg-surface-1 px-4 py-2 text-left text-body text-gray-100 transition-shadow hover:bg-surface-2 hover:shadow-sm focus:outline-none focus:ring-2 focus:ring-accent/50"
              >
                <ex.icon size={16} className="shrink-0 text-gray-400" aria-hidden />
                {ex.title}
              </button>
            ))}
          </div>
        </section>
      </div>
    </div>
  );
}
