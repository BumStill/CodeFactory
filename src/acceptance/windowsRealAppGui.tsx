// SPDX-License-Identifier: Apache-2.0
import { createRoot } from "react-dom/client";
import { useState } from "react";
import "../styles/globals.css";
import { ContextUsageBar } from "../components/ContextUsageBar";
import { MessageInput } from "../components/MessageInput";
import { MessageList } from "../components/MessageList";
import { ModelPicker } from "../components/ModelPicker";
import { PermissionModePicker } from "../components/PermissionModePicker";
import { freshRuntime, useChatStore } from "../stores/chat";
import { SessionSidebar } from "../components/SessionSidebar";
import type { Session } from "../lib/tauri";

const now = new Date();
const sidebarSessions: Session[] = Array.from({ length: 22 }, (_, i) => ({
  id: `ui2-${i}`, title: `检查交付记录 ${i + 1}`, title_source: "generated",
  kind: "project", cwd: "C:\\synthetic\\m296", model_id: "synthetic",
  created_at: 0, updated_at: new Date(now.getFullYear(), now.getMonth(), now.getDate() - Math.floor(i / 8)).getTime() + i,
  total_input_tokens: 0, total_output_tokens: 0, is_running: i === 1 || i === 2,
  // Mirror the list IPC boundary, not a live user's permissions. Row 2 is
  // deliberately stale: a legacy running bit without a receipt must stay idle.
  sidebar_receipt: i < 2 ? {
    root_turn_id: `ui2-root-${i}`, state: i === 0 ? "waiting_user" : "running",
    expires_at: now.getTime() + 300_000,
  } : null,
}));
import { WorkspacePage } from "../pages/Workspace/WorkspacePage";
import { UpdaterBanner } from "../components/UpdaterBanner";
import { useUpdaterStore } from "../stores/updater";
import type { Update } from "@tauri-apps/plugin-updater";

function UpdateNoticeFixture() {
  return <>
    <UpdaterBanner />
    <WorkspacePage sessionId="ui5-fixture" onNewConversation={() => {}} onOpenSettings={() => {}} onOpenSession={() => {}} />
  </>;
}

function showUpdateNoticeFixture() {
  useChatStore.setState({ loadSessions: async () => [] });
  useUpdaterStore.setState({
    phase: {
      kind: "available",
      checkedAt: Date.now(),
      update: { version: "99.5.0", body: "### 修复启动崩溃\n\n- **更稳定**\n- 恢复上一次会话\n\n> 保留本地记录\n\n```text\nupdate-ready\n```" } as Update,
    },
    dismissedVersion: null,
    // Exercise the real disclosure and dismiss handlers. Keep the fixture
    // disconnected from native polling, installation and restart.
    initialize: async () => {},
    currentVersion: "99.4.0",
    safety: {
      safe_to_restart: true, restart_reserved: false, active_chat_turns: 0, active_task_schedulers: 0,
      active_delivery_leases: 0, active_objective_leases: 0, objective_blocker_owners: [],
      pending_permissions: 0, managed_browser_sessions: 0, terminal_sessions: 0,
    },
    install: async () => { throw new Error("The UI-5 fixture must not install updates"); },
  });
  createRoot(document.getElementById("root")!).render(<UpdateNoticeFixture />);
}

useChatStore.setState((state) => ({ runtime: { ...state.runtime, "m296-session": { ...freshRuntime(), contextUsage: { used: 42000, limit: 100000, maxLimit: 100000 } } } }));

function Acceptance() {
  const [projectOpen, setProjectOpen] = useState(false);
  const [reply, setReply] = useState("");
  const [attachmentsAdded, setAttachmentsAdded] = useState(false);
  const [refreshOpen, setRefreshOpen] = useState(false);
  const [sidebarSession, setSidebarSession] = useState<string | null>(null);
  const [running, setRunning] = useState(false);
  const [sent, setSent] = useState("");
  const [process, setProcess] = useState<"running" | "waiting" | null>(null);
  if (process) {
    return <main className="flex h-screen flex-col bg-[color:var(--bg)] p-4 text-[color:var(--ink)]">
      <button type="button" data-testid="ui4-wait" className="self-start rounded bg-[color:var(--panel)] px-3 py-2 hover:bg-[color:var(--hover)]" onClick={() => setProcess((state) => state === "running" ? "waiting" : "running")}>{process === "running" ? "模拟模型不可用" : "恢复运行"}</button>
      <MessageList streaming={process === "running"} turnView={process === "running"
        ? { status: "running", detail: "正在调用 synthetic-model", started_at: 1 }
        : { status: "waiting", kind: "model", actor: "system", on: "DeepSeek 余额不足，充值后自动继续", until: null, started_at: 1 }} messages={[
        { id: "ui4-ask", role: "user", content: "请运行测试并告诉我结果。", createdAt: 1 },
        { id: "ui4-result", role: "assistant", content: "验证通过，可以继续。", createdAt: 2,
          toolCalls: [{ id: "ui4-test", name: "bash", args: '{"command":"cargo test example"}', status: "done", result: `${"synthetic output\n".repeat(250)}test result: ok. 67 passed; 0 failed;\n日志结束` }],
          segments: [{ kind: "tool", toolCallId: "ui4-test" }, { kind: "text", text: "验证通过，可以继续。" }] },
      ]} />
    </main>;
  }
  const openRefresh = () => {
    useChatStore.setState({
      activeSession: { id: "m296-session", title: "输入区验收", cwd: "C:\\synthetic\\m296", model_id: "synthetic", permission_mode: "trusted", created_at: 0, updated_at: 0, total_input_tokens: 0, total_output_tokens: 0 },
      activeModel: "synthetic",
      loadModels: async () => {},
    });
    setRefreshOpen(true);
  };
  if (sidebarSession) return (
    <main className="flex h-screen bg-[var(--bg)]" data-testid="ui2-sidebar">
      <aside className="flex w-[272px] min-w-0 flex-col" aria-label="会话列表">
        <SessionSidebar currentSessionId={sidebarSession} onOpenSession={setSidebarSession} onNewConversation={() => {}} />
      </aside>
      <button type="button" className="sr-only focus:not-sr-only" data-testid="ui2-sidebar-close" onClick={() => setSidebarSession(null)}>返回验收入口</button>
    </main>
  );
  if (refreshOpen) {
    return (
      <main className="flex h-screen flex-col justify-end bg-[var(--bg)] p-4 text-[var(--ink)]">
        <div className="mx-auto w-full max-w-[720px]">
          <button type="button" data-testid="ui2-sidebar-open" onClick={() => {
            useChatStore.setState((state) => ({ sessions: sidebarSessions, loadSessions: async () => sidebarSessions,
              runtime: { ...state.runtime, "ui2-0": { ...freshRuntime(), pendingPermission: { intentId: "fixture", toolCallId: "fixture", toolName: "fixture", args: {} } } },
            }));
            setSidebarSession("ui2-1");
          }}>侧栏验收</button>
          <p className="mb-4" data-testid="ui-refresh-message">{sent || "输入区验收 · 合成会话"}</p>
          <MessageInput
            cwd={"C:\\synthetic\\m296"}
            sessionId="m296-session"
            disabled={false}
            streaming={running}
            onCancel={() => setRunning(false)}
            onSend={(message) => { setSent(message); setRunning(true); }}
            toolbar={<><ModelPicker portal inToolbar /><PermissionModePicker /></>}
          />
        </div>
        <button type="button" data-testid="ui4-open" className="mx-auto mb-2 rounded bg-[color:var(--panel)] px-3 py-2 hover:bg-[color:var(--hover)]" onClick={() => setProcess("running")}>过程输出验收</button>
      </main>
    );
  }
  return (
    <main aria-label="M296 Windows real app GUI" className="flex h-screen flex-col bg-surface-0 p-4 text-gray-200">
      <header className="flex items-center justify-between rounded-xl border border-border bg-surface-2 p-3">
        <button type="button" onClick={() => setProjectOpen(true)} className="rounded-lg bg-accent px-4 py-2 text-white">打开合成项目</button>
        <span className="text-caption text-gray-400">M296 合成验收</span>
      </header>
      <section className="min-h-0 flex-1 overflow-y-auto py-4" aria-label="合成会话">
        <p data-testid="project-state">{projectOpen ? "项目已打开：C:\\synthetic\\m296" : "尚未打开项目"}</p>
        <button type="button" data-testid="m296-add-synthetic-attachments" onClick={() => setAttachmentsAdded(true)} className="mt-3 rounded-lg border border-border px-3 py-2">添加附件（合成）</button>
        {attachmentsAdded && <div data-testid="m296-attachments" className="mt-3 flex gap-2"><span>image.png</span><span>40mb.bin · 40 MB</span></div>}
        {projectOpen && <div data-testid="m325-ended-fixture" className="relative mt-3 flex min-h-40 flex-col">
          <MessageList streaming turnView={{ status: "ended", reason: "会话已结束，结果已保留" }} messages={[{
            id: "m325-stale", role: "assistant", content: "合成历史结果", createdAt: 1,
            turnActivity: { rootTurnId: "m325-root", revision: 1, phase: "working", status: "active", kind: "thin_running", label: "旧快照", waitingReason: null, updatedAt: 1, terminalReason: null, objectiveStatus: "active" },
          }]} />
        </div>}
        {reply && <article aria-label="助手回复" className="mt-4 rounded-xl border border-border bg-surface-2 p-4">{reply}</article>}
        {reply && <button type="button" data-testid="ui-refresh-open" onClick={openRefresh}>输入区验收</button>}
        <p data-testid="turn-state">{reply ? "已结束" : "待发送"}</p>
      </section>
      <div className="mb-2 flex items-center justify-end">
        <ContextUsageBar sessionId="m296-session" />
      </div>
      <MessageInput cwd="C:\\synthetic\\m296" sessionId="m296-session" disabled={!projectOpen} streaming={false} onCancel={() => {}} onSend={() => setReply("合成端点回复：主路径完成")} />
    </main>
  );
}

function showComposerRingFixture() {
  const session: Session = {
    ...sidebarSessions[0], id: "cf031", title: "上下文用量验收", permission_mode: "trusted", is_running: false, sidebar_receipt: null,
  };
  useChatStore.setState({
    activeSession: session, sessions: [session], activeModel: session.model_id,
    loadSessions: async () => [session], loadModels: async () => {},
    runtime: { [session.id]: {
      ...freshRuntime(), contextUsage: { used: 42000, limit: 100000, maxLimit: 100000 },
    } },
  });
  createRoot(document.getElementById("root")!).render(
    <WorkspacePage sessionId={session.id} onNewConversation={() => {}} onOpenSettings={() => {}} onOpenSession={() => {}} />,
  );
}

const params = new URLSearchParams(location.search);
if (params.has("cf031")) {
  const dark = params.get("theme") === "dark";
  document.documentElement.dataset.theme = dark ? "dark" : "light";
  document.documentElement.classList.toggle("dark", dark);
  showComposerRingFixture();
} else if (params.has("ui5")) {
  document.documentElement.dataset.theme = params.get("theme") === "dark" ? "dark" : "light";
  showUpdateNoticeFixture();
} else {
  createRoot(document.getElementById("root")!).render(<Acceptance />);
}
