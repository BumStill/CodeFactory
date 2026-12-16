// SPDX-License-Identifier: Apache-2.0
// Real-browser acceptance entry for preserving expanded project groups.

import React from "react";
import { createRoot } from "react-dom/client";

import "../styles/globals.css";
import { ProjectPmEntry } from "../pages/Workspace/ProjectPmEntry";
import { SessionSidebar } from "../components/SessionSidebar";
import { freshRuntime, useChatStore } from "../stores/chat";
import type { Session } from "../lib/tauri";

const mk = (over: Partial<Session>): Session => ({
  id: "x",
  title: "",
  cwd: "/x",
  endpoint_id: "openrouter",
  model_id: "test-model",
  model_policy: "prefer",
  permission_mode: "standard",
  created_at: 1,
  updated_at: 1,
  total_input_tokens: 0,
  total_output_tokens: 0,
  kind: "project",
  ...over,
});

const sessions: Session[] = [
  mk({ id: "p1a", title: "CodeFactory 主线", cwd: "/code/CodeFactory", updated_at: 400 }),
  mk({ id: "q1", title: "改图脚本", cwd: "/home/.codefactory/quick/q1", updated_at: 300, kind: "quick" }),
  mk({ id: "p1b", title: "CodeFactory 旧会话", cwd: "/code/CodeFactory", updated_at: 200 }),
  mk({ id: "p2", title: "记账 app", cwd: "/code/ledger", updated_at: 100 }),
];

const dense = new URLSearchParams(location.search).has("dense");
const now = new Date();
const denseSessions = Array.from({ length: 22 }, (_, i) => mk({
  id: `dense-${i}`,
  title: i === 0 ? '修复订阅派单归属与失败重试' : i === 1 ? '验证新版启动与跨项目会话列表中超长标题的省略和操作菜单位置' : ["审批配置调整", "验证新版启动", "检查交付结果", "更新使用说明", "整理测试记录"][i % 5] + ` ${i + 1}`,
  title_source: "generated",
  cwd: "/code/Example",
  is_running: i === 1 || i === 2,
  sidebar_receipt: i < 2 ? {
    root_turn_id: `dense-root-${i}`, state: i === 0 ? "waiting_user" : "running",
    expires_at: now.getTime() + 300_000,
  } : null,
  updated_at: new Date(now.getFullYear(), now.getMonth(), now.getDate() - (i < 10 ? 0 : i < 16 ? 1 : 3)).getTime() + i,
}));
if (dense) document.documentElement.dataset.theme = matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";

useChatStore.setState({
  sessions: dense ? denseSessions : sessions,
  activeSession: sessions[1],
  draftSession: null,
  runtime: dense ? { "dense-0": { ...freshRuntime(), pendingPermission: { intentId: "fixture", toolCallId: "fixture", toolName: "fixture", args: {} } } } : {},
  loadSessions: async () => dense ? denseSessions : sessions,
  deleteSession: async () => {},
  renameSession: async () => {},
});

function SidebarExpansionAcceptance() {
  const [current, setCurrent] = React.useState(dense ? "dense-1" : "q1");
  const [newConversations, setNewConversations] = React.useState(0);
  const select = (id: string) => { useChatStore.setState({ draftSession: null }); setCurrent(id); };
  return (
    <main className={`flex h-screen ${dense ? "w-[262px]" : "w-[360px]"} max-w-full flex-col bg-surface-0 text-gray-200`} aria-label="Sidebar expansion acceptance">
      <ProjectPmEntry sessionId={current} onOpen={select} />
      <SessionSidebar
        currentSessionId={current}
        onOpenSession={select}
        onNewConversation={() => setNewConversations((n) => n + 1)}
      />
      {!dense && <nav className="flex shrink-0 flex-wrap gap-2 p-2" aria-label="Synthetic boundary controls">
        <button onClick={() => { const draft = useChatStore.getState().beginDraft(); setCurrent(draft.id); }}>无项目草稿</button>
        <button onClick={() => { const draft = useChatStore.getState().beginDraft({cwd:"/code/CodeFactory",anonymous:true}); setCurrent(draft.id); }}>匿名草稿</button>
        <button onClick={() => select("unbound-project")}>未绑定项目</button>
      </nav>}
      <div aria-label="Sidebar expansion probe" data-current-session={current} data-new-conversations={newConversations} />
    </main>
  );
}

const pmJourney = new URLSearchParams(location.search).get('pmJourney');

// Isolated browser-only boundary: reload preserves the synthetic Router, not selection.
function installPmJourney(legacy: boolean) {
  document.documentElement.dataset.theme = matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
  const project = sessions[0];
  const key = 'acceptance.pm';
  const stored = sessionStorage.getItem(key);
  let id = stored ?? (legacy ? 'legacy-router' : '');
  const router = () => mk({ id, kind: 'project_pm', title: legacy ? '旧伙伴' : '项目数字人' });
  useChatStore.setState({activeSession: project, sessions: id ? [project, router()] : [project]});
  Object.defineProperty(window, '__TAURI_INTERNALS__', {value: {
    async invoke(command: string, args?: Record<string, unknown>) {
      const count = `acceptance.${command}`;
      sessionStorage.setItem(count, String(Number(sessionStorage.getItem(count)) + 1));
      if (command === 'pm_status') {
        if (!id) throw 'Router has not been initialized';
        return {pm: {sessionId: id, runtimeAvailable: true}};
      }
      if (command !== 'pm_ensure' || id || args?.project !== project.cwd || args.model !== project.model_id) {
        throw new Error('Unexpected synthetic IPC');
      }
      id = crypto.randomUUID();
      sessionStorage.setItem(key, id);
      useChatStore.setState({sessions: [project, router()]});
      return {sessionId: id, runtimeAvailable: true};
    },
  }});
}

function PmJourney() {
  const active = useChatStore(s => s.activeSession)!;
  const select = (id: string) => {
    const target = useChatStore.getState().sessions.find(s => s.id === id);
    if (!target) throw new Error('Unknown session');
    useChatStore.setState({activeSession: target});
  };
  return <main aria-label="PM journey" data-session={active.id} className="w-[272px] max-w-full bg-[color:var(--side)]">
    <ProjectPmEntry sessionId={active.id} onOpen={select}/>
    <button onClick={() => select(sessions[0].id)}>普通会话</button>
  </main>;
}

if (pmJourney) installPmJourney(pmJourney === 'legacy');
createRoot(document.getElementById("root")!).render(pmJourney ? <PmJourney/> : <SidebarExpansionAcceptance />);
