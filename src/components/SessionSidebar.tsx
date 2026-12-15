// SPDX-License-Identifier: Apache-2.0
//
// The default rail groups individual sessions by action and recency.
// Project navigation remains available through the toolbar toggle.
//
// Nobody creates a project here. There is no "new project" action and no
// classification step: a project is simply what a folder *becomes* after you
// have worked in it twice, and a folder used once stays an ordinary row. That
// keeps the concept a description of what happened rather than a decision
// forced before any work starts — and if the useful boundary later turns out
// not to be a directory, only `lib/projects` changes.
//
// Two rules this rail enforces:
//
//   1. "+" always opens a BLANK conversation. Picking a project (here or in
//      the composer) only chooses where the new conversation works — it never
//      re-opens an old one.
//   2. Entering an existing conversation happens ONE way: clicking its row.
//      Clicking a folder expands it, nothing more.
import { useTurnView } from "../lib/turnView";
import { currentTurnOwnership } from "../lib/turnOwnership";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { sessionAccessibleName } from "../lib/sessionLabel";
import {
  Plus,
  Folder,
  FolderOpen,
  MessageSquare,
  Loader2,
  Pause,
  Pencil,
  Trash2,
  MoreHorizontal,
  Search,
  ShieldQuestion,
  ChevronLeft,
} from "lucide-react";
import { useChatStore } from "../stores/chat";
import { formatRelativeTime } from "../lib/time";
import { buildSessionRail, folderName, isProjectSession } from "../lib/projects";
import type { UIMessage } from "../stores/chatEvents";
import type { Session } from "../lib/tauri";

const SECTION_LABELS = ["需要你", "进行中", "今天", "昨天", "更早"] as const;

function sidebarStatus(session: Session, runtime?: { messages?: UIMessage[]; streaming?: boolean; pendingPermission?: unknown }) {
  const messages = runtime?.messages ?? [];
  const turn = currentTurnOwnership(messages);
  const activity = [...turn.messages].reverse().find(message => message.turnActivity)?.turnActivity;
  const receipt = session.sidebar_receipt;
  const valid = receipt?.root_turn_id && Number.isFinite(receipt.expires_at) && receipt.expires_at > Date.now()
    && (!turn.rootTurnId || turn.rootTurnId === receipt.root_turn_id);
  const state = valid && (!turn.released || receipt.state === "interrupted") ? receipt.state : null;
  const running = state === "running";
  const needsYou = state === "waiting_user";
  // Preserve the existing close-out menu independently of the status indicator.
  const parked = !running && activity?.objectiveStatus === "waiting_system" && activity.nextObservationAt == null;
  const text = needsYou ? "等待确认" : running ? "运行中" : state === "interrupted" ? "已中断" : null;
  return { running, parked, activity, needsYou, inProgress: running, text };
}

function sidebarTitle(session: Session, messages: UIMessage[]) {
  const saved = session.title.trim();
  if (saved && session.title_source !== "placeholder" && session.title_source !== "fallback") return saved;
  // A fallback title can be a copy of the first prompt. Prefer a short,
  // neutral topic label from safe project metadata, never prompt text.
  if (isProjectSession(session)) return `${folderName(session.cwd)} · 会话`;
  return messages.some((message) => message.role === "user") ? "独立任务" : "新会话";
}

const SESSION_ACTIVITY_REFRESH_MS = 2_000;

interface SessionSidebarProps {
  /** The conversation currently open in the workspace (highlighted). */
  currentSessionId: string;
  /** Open an existing conversation (in-place; no Home round-trip). */
  onOpenSession: (id: string) => void;
  /** Start a blank conversation, optionally scoped to a project directory. */
  onNewConversation: (cwd?: string | null) => void;
  /** Collapse or dismiss this session-owned rail from its own header. */
  onCollapse?: () => void;
  /** Narrow overlays use close language; wide rails use collapse language. */
  collapseLabel?: "收起会话侧栏" | "关闭会话侧栏";
}

export function SessionSidebar({
  currentSessionId,
  onOpenSession,
  onNewConversation,
  onCollapse,
  collapseLabel = "收起会话侧栏",
}: SessionSidebarProps) {
  const sessions = useChatStore((s) => s.sessions);
  const runtime = useChatStore((s) => s.runtime);
  const draftSession = useChatStore((s) => s.draftSession);
  const loadSessions = useChatStore((s) => s.loadSessions);
  const deleteSession = useChatStore((s) => s.deleteSession);
  const renameSession = useChatStore((s) => s.renameSession);

  const [, setClock] = useState(0);
  const list = useRef<HTMLDivElement>(null);
  const focused = useRef<HTMLElement | null>(null);
  // Regrouping remounts the row in a different section. Restore the same
  // control only if removal itself dropped focus, never over another control.
  useLayoutEffect(() => {
    const old = focused.current;
    if (!old || old.isConnected) return;
    focused.current = null;
    if (document.activeElement !== document.body) return;
    const id = old.closest<HTMLElement>("[data-session-row]")?.dataset.sessionRow;
    const rows = list.current?.querySelectorAll<HTMLElement>("[data-session-row]");
    const row = Array.from(rows ?? []).find(node => node.dataset.sessionRow === id);
    const selector = old.getAttribute("aria-label") === "更多操作" ? "button[title='更多操作']" : "button";
    row?.querySelector<HTMLElement>(selector)?.focus({ preventScroll: true });
  });

  const now = Date.now();
  const nextExpiry = sessions.reduce((next, session) => {
    const end = session.sidebar_receipt?.expires_at;
    return end && end > now ? Math.min(next, end) : next;
  }, Infinity);
  useEffect(() => {
    if (!Number.isFinite(nextExpiry)) return;
    const timer = window.setTimeout(() => setClock(Date.now()), Math.max(0, nextExpiry - Date.now()));
    return () => window.clearTimeout(timer);
  }, [nextExpiry]);

  useEffect(() => {
    const refresh = () => {
      if (document.visibilityState === "hidden") return;
      setClock(Date.now());
      void loadSessions();
    };
    refresh();
    const timer = window.setInterval(refresh, SESSION_ACTIVITY_REFRESH_MS);
    document.addEventListener("visibilitychange", refresh);
    window.addEventListener("pageshow", refresh);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", refresh);
      window.removeEventListener("pageshow", refresh);
    };
  }, [loadSessions]);

  const [query, setQuery] = useState("");
  const [projectView, setProjectView] = useState(false);
  const [calendarDay, setCalendarDay] = useState(() => new Date().setHours(0, 0, 0, 0));
  useEffect(() => {
    const refreshDay = () => setCalendarDay(new Date().setHours(0, 0, 0, 0));
    const timer = window.setInterval(refreshDay, SESSION_ACTIVITY_REFRESH_MS);
    return () => window.clearInterval(timer);
  }, []);
  const filteredSessions = useMemo(() => {
    const normalized = query.trim().toLocaleLowerCase();
    const visible = sessions.filter((session) => session.kind !== "anonymous");
    if (!normalized) return visible;
    return visible.filter((session) =>
      `${sidebarTitle(session, runtime?.[session.id]?.messages ?? [])}\n${session.title ?? ""}\n${session.cwd ?? ""}`
        .toLocaleLowerCase()
        .includes(normalized),
    );
  }, [query, sessions, runtime]);
  const groups = useMemo(() => {
    const buckets: Session[][] = SECTION_LABELS.map(() => []);
    const yesterday = new Date(calendarDay);
    yesterday.setDate(yesterday.getDate() - 1);
    for (const session of [...filteredSessions].sort((a, b) => b.updated_at - a.updated_at)) {
      const status = sidebarStatus(session, runtime?.[session.id]);
      const index = status.needsYou ? 0 : status.inProgress ? 1
        : session.updated_at >= calendarDay ? 2 : session.updated_at >= yesterday.getTime() ? 3 : 4;
      buckets[index].push(session);
    }
    return buckets;
  }, [calendarDay, filteredSessions, runtime, now]);
  const rail = useMemo(() => buildSessionRail(filteredSessions), [filteredSessions]);
  const draftActive = draftSession?.id === currentSessionId;
  const draftProject = draftActive ? draftSession?.cwd ?? null : null;

  // A project expands when the user opens it, or when it contains the open
  // conversation/draft. Once expanded, keep it open across later session
  // switches; switching rows is not a collapse command. The only way to close a
  // visible project is clicking that project row again.
  const activeProjectCwd = useMemo(() => {
    if (draftProject) return draftProject;
    const current = sessions.find((s) => s.id === currentSessionId);
    return current && current.kind !== "quick" ? current.cwd : null;
  }, [currentSessionId, draftProject, sessions]);
  const [expandedProjects, setExpandedProjects] = useState<Record<string, boolean>>({});
  const isExpanded = (cwd: string) => Boolean(expandedProjects[cwd] || cwd === activeProjectCwd);
  const toggleProject = (cwd: string) =>
    setExpandedProjects((prev) => ({ ...prev, [cwd]: !isExpanded(cwd) }));

  // Remember projects that became visible because they held the active
  // conversation. Without this, clicking a standalone/quick session would make
  // the previously expanded project snap shut even though the user never asked
  // to collapse it.
  useEffect(() => {
    if (!activeProjectCwd) return;
    setExpandedProjects((prev) => {
      if (prev[activeProjectCwd]) return prev;
      return { ...prev, [activeProjectCwd]: true };
    });
  }, [activeProjectCwd, currentSessionId]);

  return (
    <div className="flex min-h-0 flex-1 flex-col bg-[color:var(--side)] text-[var(--ink)] [font-family:var(--font)]">
      {/* ── Toolbar: one unambiguous "new blank conversation" action. ──── */}
      <div className="shrink-0 border-b border-border/80 px-2 pb-2">
        <div className="flex h-11 items-center justify-between px-1">
          <div className="flex min-w-0 items-center gap-1">
            <span className="text-note font-semibold text-[color:var(--ink)]">会话</span>
            {onCollapse && (
              <button
                type="button"
                onClick={onCollapse}
                aria-label={collapseLabel}
                title={collapseLabel}
                className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg text-gray-500 transition-colors hover:bg-surface-3 hover:text-gray-200"
              >
                <ChevronLeft size={16} aria-hidden="true" />
              </button>
            )}
          </div>
          <div className="flex items-center gap-1">
          <button
            type="button"
            aria-label="按项目查看会话"
            aria-pressed={projectView}
            title="按项目查看会话"
            onClick={() => setProjectView((value) => !value)}
            className="flex h-8 w-8 items-center justify-center rounded-[var(--r-s)] text-[var(--muted)] hover:bg-[color:var(--hover)] aria-pressed:bg-[color:var(--sel)]"
          >
            <Folder size={16} aria-hidden="true" />
          </button>
          <button
            type="button"
            onClick={() => onNewConversation(null)}
            aria-label="新建会话"
            title="新建会话（空白，可在输入框上方选择项目）"
            className="flex h-8 w-8 items-center justify-center rounded-lg text-gray-500 transition-colors hover:bg-surface-3 hover:text-gray-200"
          >
            <Plus size={16} />
          </button>
          </div>
        </div>
        <label className="flex h-8 items-center gap-2 rounded-[var(--r-s)] border border-[color:var(--line)] bg-[color:var(--side)] px-2 text-[color:var(--ink)] focus-within:border-[color:var(--acc)]">
          <Search size={14} aria-hidden="true" className="shrink-0" />
          <span className="sr-only">搜索会话</span>
          <input
            type="search"
            aria-label="搜索会话"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder="搜索会话"
            // Fills the 32px label rather than sitting as a 20px box inside it,
            // so the input's own target matches the control the user sees.
            className="h-full min-w-0 flex-1 bg-transparent text-note text-[color:var(--ink)] placeholder:text-[color:var(--ink2)] placeholder:opacity-100 outline-none"
          />
        </label>
      </div>

      <div ref={list} onFocusCapture={event => { focused.current = event.target; }}
        onBlurCapture={() => { focused.current = null; }}
        className="flex-1 overflow-y-auto scrollbar-auto-hide px-1.5 py-2.5">
        {draftActive && draftSession && (
          <div
            aria-current="page"
            data-draft-row
            className="relative mb-1 flex h-10 w-full items-center gap-2 rounded-[var(--r-s)] bg-[color:var(--sel)] px-2 text-left"
          >
            <MessageSquare size={14} className="shrink-0 text-accent" />
            <span className="min-w-0 flex-1 truncate text-reading leading-[22px] font-medium text-[color:var(--ink)]">
              新会话
            </span>
            <span className="max-w-[35%] truncate text-label text-[color:var(--ink2)]">{draftSession.anonymous ? "匿名草稿" : "草稿"}</span>
          </div>
        )}

        {rail.length === 0 ? (
          <p className="px-2 py-8 text-center text-note leading-relaxed text-gray-600">
            {query ? "没有匹配的会话" : "还没有会话"}
            <br />
            <span className="text-caption text-gray-600">
              {query ? "试试标题或项目路径" : "点右上角「＋」开始"}
            </span>
          </p>
        ) : !projectView ? (
          groups.map((sessions, index) => sessions.length > 0 && (
            <section key={SECTION_LABELS[index]} aria-label={SECTION_LABELS[index]}>
              <h2 className="flex h-5 items-center px-2 text-caption font-medium text-[var(--muted)]">{SECTION_LABELS[index]}</h2>
              <ul>
                {sessions.map((session) => (
                  <SessionRow
                    key={session.id}
                    session={session}
                    active={session.id === currentSessionId}
                    projectName={isProjectSession(session) ? folderName(session.cwd) : null}
                    onClick={() => onOpenSession(session.id)}
                    onDelete={() => deleteSession(session.id)}
                    onRename={(title) => renameSession(session.id, title)}
                  />
                ))}
              </ul>
            </section>
          ))
        ) : (
          <ul className="space-y-0.5">
            {rail.map((entry) =>
              entry.kind === "project" ? (
                <ProjectRow
                  key={entry.project.cwd}
                  name={entry.project.name}
                  cwd={entry.project.cwd}
                  count={entry.project.sessions.length}
                  expanded={isExpanded(entry.project.cwd)}
                  running={entry.project.sessions.some(
                    (session) => sidebarStatus(session, runtime?.[session.id]).running,
                  )}
                  waitingPermission={entry.project.sessions.some(
                    (session) => sidebarStatus(session, runtime?.[session.id]).needsYou,
                  )}
                  onToggle={() => toggleProject(entry.project.cwd)}
                  onNewConversation={() => {
                    setExpandedProjects((prev) => ({ ...prev, [entry.project.cwd]: true }));
                    onNewConversation(entry.project.cwd);
                  }}
                >
                  {entry.project.sessions.map((session) => (
                    <SessionRow
                      key={session.id}
                      session={session}
                      active={session.id === currentSessionId}
                      nested
                      onClick={() => onOpenSession(session.id)}
                      onDelete={() => deleteSession(session.id)}
                      onRename={(title) => renameSession(session.id, title)}
                    />
                  ))}
                </ProjectRow>
              ) : (
                <SessionRow
                  key={entry.session.id}
                  session={entry.session}
                  active={entry.session.id === currentSessionId}
                  projectName={entry.projectName}
                  onClick={() => onOpenSession(entry.session.id)}
                  onDelete={() => deleteSession(entry.session.id)}
                  onRename={(title) => renameSession(entry.session.id, title)}
                />
              ),
            )}
          </ul>
        )}
      </div>
    </div>
  );
}

/** A project: a place to work. Clicking it expands — it never opens a
 *  conversation, which is exactly the confusion this rail is fixing. */
function ProjectRow({
  name,
  cwd,
  count,
  expanded,
  running,
  waitingPermission,
  onToggle,
  onNewConversation,
  children,
}: {
  name: string;
  cwd: string;
  count: number;
  expanded: boolean;
  running: boolean;
  waitingPermission: boolean;
  onToggle: () => void;
  onNewConversation: () => void;
  children: React.ReactNode;
}) {
  return (
    <li>
      <div className="group flex min-h-9 w-full items-center gap-2 rounded-lg px-2 py-1.5 text-left transition-colors hover:bg-surface-2">
        <button
          type="button"
          aria-label={`${expanded ? "收起" : "展开"}项目 ${name}`}
          aria-expanded={expanded}
          title={cwd}
          onClick={onToggle}
          className="flex min-w-0 flex-1 cursor-pointer items-center gap-2 self-stretch rounded-lg text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-accent/60"
        >
          {expanded ? (
            <FolderOpen size={14} className="shrink-0 text-gray-400" />
          ) : (
            <Folder size={14} className="shrink-0 text-gray-500" />
          )}
          <span className="min-w-0 flex-1 truncate text-note font-medium text-gray-200">
            {name}
          </span>
          {!expanded && waitingPermission ? (
            <ShieldQuestion
              size={14}
              className="shrink-0 text-status-warning"
              aria-label="项目内有会话等待批准"
            />
          ) : !expanded && running ? (
            <Loader2
              size={14}
              className="shrink-0 animate-spin text-status-progress motion-reduce:animate-none"
              aria-label="项目内有会话运行中"
            />
          ) : null}
          <span className="shrink-0 text-caption tabular-nums text-gray-600">{count}</span>
        </button>
        <button
          type="button"
          aria-label={`在 ${name} 里新建会话`}
          title="在此项目里新建会话"
          onClick={onNewConversation}
          className="flex h-7 w-7 shrink-0 items-center justify-center rounded-lg text-gray-600 opacity-0 transition-opacity hover:bg-surface-3 hover:text-gray-200 group-hover:opacity-100 group-focus-within:opacity-100"
        >
          <Plus size={14} />
        </button>
      </div>
      {expanded && <ul className="mt-0.5 space-y-0.5 pl-3">{children}</ul>}
    </li>
  );
}

function SessionRow({
  session,
  active,
  nested = false,
  projectName = null,
  onClick,
  onDelete,
  onRename,
}: {
  session: Session;
  active: boolean;
  nested?: boolean;
  /** Folder this conversation ran in, when it isn't already under one. */
  projectName?: string | null;
  onClick: () => void;
  onDelete: () => void;
  onRename: (title: string) => void;
}) {
  // Per-session streaming indicator: with concurrent sessions, any row may be
  // mid-stream even when it's not the foreground one. CF-HDE-R11: the spinner
  // and the top banner read the SAME truth (M53) — a settled turn's leftover
  // `streaming` flag must not keep the row spinning forever.
  const runtime = useChatStore((s) => s.runtime?.[session.id]);
  const status = sidebarStatus(session, runtime);
  const { running, parked: parkedWaiting, activity: waitingActivity } = status;
  const [closeError, setCloseError] = useState<string | null>(null);
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState("");
  const [confirming, setConfirming] = useState(false);
  const [menuOpen, setMenuOpen] = useState(false);
  const menuRef = useRef<HTMLDivElement>(null);

  // Close the ⋯ menu on an outside click.
  useEffect(() => {
    if (!menuOpen) return;
    const onDoc = (e: MouseEvent) => {
      if (menuRef.current && !menuRef.current.contains(e.target as Node)) setMenuOpen(false);
    };
    document.addEventListener("mousedown", onDoc);
    return () => document.removeEventListener("mousedown", onDoc);
  }, [menuOpen]);

  const startRename = () => {
    setConfirming(false);
    setMenuOpen(false);
    setDraft(session.title_source === "fallback" ? "" : session.title || "");
    setEditing(true);
  };
  const commitRename = () => {
    const t = draft.trim();
    setEditing(false);
    if (t && t !== session.title) onRename(t);
  };
  const title = sidebarTitle(session, runtime?.messages ?? []);
  const view = useTurnView(session.id);
  const ownership = currentTurnOwnership(runtime?.messages ?? []);
  const root = ownership.messages.find(message => message.role === "user" && message.id === ownership.rootTurnId);
  const waitingModel = !status.text && !session.sidebar_receipt && !ownership.released
    && view?.status === "waiting" && view.kind === "model" && !!view.on.trim()
    && view.started_at > 0 && view.started_at <= Date.now()
    && (view.until === null || view.until > Date.now())
    && (!ownership.rootTurnId || (root != null && root.createdAt <= view.started_at));
  const statusIndicator = running ? (
    <Loader2 size={14} className="shrink-0 animate-spin text-[var(--acc)] motion-reduce:animate-none" aria-label="运行中" />
  ) : status.needsYou ? (
    <Pause size={14} fill="currentColor" className="shrink-0 text-[var(--warn)]" aria-label="等待确认" />
  ) : status.text === "已中断" ? (
    <span role="img" aria-label="已中断" className="grid size-3 shrink-0 place-items-center">
      <span aria-hidden="true" className="size-[10px] rounded-[1.5px] bg-[var(--bad)]" />
    </span>
  ) : waitingModel ? (
    <span aria-label="等模型" className="flex w-3 shrink-0 justify-center">
      <span aria-hidden="true" className="size-1.5 rounded-full bg-[var(--warn)]" />
    </span>
  ) : (
    <span aria-hidden="true" className="flex w-3 shrink-0 justify-center">
      <span className="size-1.5 rounded-full bg-[var(--ok)]" />
    </span>
  );
  const statusText = waitingModel ? "等模型" : status.text ?? formatRelativeTime(session.updated_at);

  return (
    <li>
      <div
        data-session-row={session.id}
        className={`group relative flex h-10 w-full items-center rounded-[var(--r-s)] px-2 text-left ${
          active ? "bg-[color:var(--sel)]" : "hover:bg-[color:var(--hover)]"
        }`}
      >
        {editing ? (
          <div className="min-w-0 flex-1">
            <div className="flex items-center gap-1.5">
              {statusIndicator}
              <input
                autoFocus
                aria-label="重命名会话"
                value={draft}
                onChange={(e) => setDraft(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") commitRename();
                  if (e.key === "Escape") setEditing(false);
                }}
                onBlur={commitRename}
                className="min-w-0 flex-1 rounded-lg border border-accent/50 bg-surface-3 px-1.5 py-0.5 text-reading leading-[22px] text-gray-100 outline-none"
              />
            </div>
          </div>
        ) : (
          <button
            type="button"
            aria-label={`打开会话 ${sessionAccessibleName(title, session.id, session.updated_at)}`}
            aria-current={active ? "page" : undefined}
            title={[title, !nested && projectName, formatRelativeTime(session.updated_at), "双击标题可重命名"].filter(Boolean).join(" · ")}
            onClick={onClick}
            className="min-w-0 flex-1 cursor-pointer rounded-lg text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-accent/60"
          >
            <div className="flex items-center gap-1.5">
              {statusIndicator}
              <span
                title={`${title} · 双击重命名`}
                onDoubleClick={(e) => {
                  e.stopPropagation();
                  startRename();
                }}
                data-session-title
                className={`min-w-0 flex-1 truncate text-reading leading-[22px] text-[color:var(--ink)] ${active ? "font-medium" : ""}`}
              >
                {title}
              </span>
              <span data-session-meta className={`max-w-[35%] truncate text-label ${status.needsYou ? "text-[var(--warn)]" : status.text === "已中断" ? "text-[var(--bad)]" : active ? "text-[color:var(--ink)]" : "text-[color:var(--ink2)]"}`}>{statusText}</span>
            </div>
          </button>
        )}
        {!editing && !confirming && (
          <div className="relative shrink-0" ref={menuRef}>
            <button
              type="button"
              title="更多操作"
              aria-label="更多操作"
              onClick={() => setMenuOpen((v) => !v)}
              className={`flex h-6 w-6 items-center justify-center rounded transition-opacity hover:bg-surface-3 hover:text-gray-200 ${
                menuOpen
                  ? "text-gray-200 opacity-100"
                  : "text-gray-600 opacity-0 group-hover:opacity-100 group-focus-within:opacity-100"
              }`}
            >
              <MoreHorizontal size={14} />
            </button>
            {menuOpen && (
              <div className="absolute right-0 top-full z-50 mt-1 min-w-[100px] overflow-hidden rounded-lg border border-border bg-surface-2 py-0.5 shadow-xl">
                <button
                  type="button"
                  onClick={startRename}
                  className="flex min-h-8 w-full items-center gap-1.5 px-2.5 py-1.5 text-note text-gray-300 hover:bg-surface-3"
                >
                  <Pencil size={14} />
                  重命名
                </button>
                {closeError && <p role="alert" className="px-2 text-status-danger">{closeError}</p>}
                {parkedWaiting && <button type="button"
                  className="flex min-h-8 w-full items-center px-2.5 py-1.5 text-note text-gray-300 hover:bg-surface-3"
                  onClick={async () => {
                    try {
                      const { invoke: call } = await import("../lib/tauri");
                      await call("close_objective", { sessionId: session.id, outcome: "accepted", objectiveId: waitingActivity?.objectiveId });
                      await useChatStore.getState().loadSessions();
                      setCloseError(null);
                      setMenuOpen(false);
                    } catch (error) { setCloseError(String(error)); }
                  }}>确认验收 / 结案</button>}
                <button
                  type="button"
                  onClick={() => {
                    setMenuOpen(false);
                    setConfirming(true);
                  }}
                  className="flex min-h-8 w-full items-center gap-1.5 px-2.5 py-1.5 text-note text-status-danger hover:bg-status-danger-soft"
                >
                  <Trash2 size={14} />
                  删除
                </button>
              </div>
            )}
          </div>
        )}
        {confirming && (
          <span className="flex shrink-0 items-center gap-1">
            <button
              type="button"
              aria-label="确认删除"
              title="确认删除"
              onClick={onDelete}
              className="inline-flex min-h-7 items-center rounded-lg bg-status-danger-soft px-1.5 text-caption text-status-danger hover:brightness-95"
            >
              删除
            </button>
            <button
              type="button"
              aria-label="取消删除"
              title="取消"
              onClick={() => setConfirming(false)}
              className="inline-flex min-h-7 items-center rounded-lg px-1.5 text-caption text-gray-500 hover:bg-surface-3"
            >
              取消
            </button>
          </span>
        )}
      </div>
    </li>
  );
}
