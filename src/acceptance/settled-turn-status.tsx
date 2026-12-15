// SPDX-License-Identifier: Apache-2.0
// Real-browser acceptance entry for M254: a settled turn never says it is running.
import { createRoot } from "react-dom/client";
import { mockIPC } from "@tauri-apps/api/mocks";
import "../styles/globals.css";
import { MessageList } from "../components/MessageList";
import { SessionSidebar } from "../components/SessionSidebar";
import { freshRuntime, useChatStore } from "../stores/chat";
import type { TurnView } from "../lib/turnView";
import type { UIMessage } from "../stores/chatEvents";

const params = new URLSearchParams(location.search);
document.documentElement.dataset.theme = params.get("theme") === "light" ? "light" : "dark";
const now = Date.now();
const modelCase = params.get("case")?.startsWith("model") ?? false;
const modelNoReset = params.get("case") === "model-no-reset";
const modelWait: TurnView = { status: "waiting", kind: "model", actor: modelNoReset ? "user" : "system", until: modelNoReset ? null : now + 3_600_000, started_at: now - 120_000,
  on: modelNoReset ? "DeepSeek 余额不足，充值后自动继续；OpenRouter 缺少可用凭据，配置后自动继续" : "ChatGPT 订阅用量已达上限；DeepSeek 余额不足，充值后自动继续；OpenAI 今日预算已用完；OpenRouter 缺少可用凭据" };
mockIPC((cmd) => cmd === "turn_view" ? modelWait : null, { shouldMockEvents: true });
const activity = (kind: string, rootTurnId: string): NonNullable<UIMessage["turnActivity"]> => ({
  rootTurnId, revision: 1, phase: "working", status: "active", kind, label: "运行中",
  waitingReason: null, updatedAt: now, terminalReason: null,
});
const user = (id: string, at: number): UIMessage => ({ id, role: "user", content: "继续", createdAt: at });
const answer = (id: string, at: number, extra: Partial<UIMessage>): UIMessage => ({
  id, role: "assistant", rootTurnId: "root", content: "合成回答：PR 已合并。", createdAt: at, ...extra,
});
const cases: Record<string, UIMessage[]> = {
  stopped: [user("root", now - 120_000), answer("a", now - 100_000, {
    turnSettledAt: now - 4_000,
    turnActivity: { ...activity("thin_running", "root"), objectiveStatus: "cancelled", terminalReason: "cancelled：用户已停止会话" },
  })],
  settled: [user("root", now - 120_000), answer("a", now - 100_000, { turnSettledAt: now - 4_000, turnActivity: activity("thin_running", "root") })],
  waiting: [user("root", now - 120_000), answer("a", now - 100_000, { turnSettledAt: now - 4_000, turnActivity: activity("thin_waiting_wake", "root") })],
  running: [user("root", now - 120_000), answer("a", now - 100_000, { turnActivity: activity("thin_running", "root") })],
};
const messages = cases[modelCase ? "running" : params.get("case") ?? "settled"];
const session = { id: "synthetic", title: "模型等待合成会话", cwd: "/synthetic", model_id: "synthetic", created_at: now, updated_at: now, total_input_tokens: 0, total_output_tokens: 0 };
// Seed the same hydrated turn for the sidebar and the conversation, without
// inventing a live send acknowledgement for an already persisted answer.
useChatStore.setState({
  sessions: [session], activeSession: session,
  runtime: { synthetic: { ...freshRuntime(), messages } },
  loadSessions: async () => useChatStore.getState().sessions,
});
createRoot(document.getElementById("root")!).render(
  <div className="flex h-screen bg-surface-primary">
    {modelCase && <aside className="flex w-24 shrink-0 border-r border-border sm:w-64"><SessionSidebar currentSessionId="synthetic" onOpenSession={() => {}} onNewConversation={() => {}} /></aside>}
    <div className="flex min-w-0 flex-1 flex-col">
      <MessageList messages={messages} streaming={false} cwd={null} conversationKey="synthetic" turnView={modelCase ? modelWait : undefined} />
    </div>
  </div>,
);
