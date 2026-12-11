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

useChatStore.setState((state) => ({ runtime: { ...state.runtime, "m296-session": { ...freshRuntime(), contextUsage: { used: 42000, limit: 100000, maxLimit: 100000 } } } }));

function Acceptance() {
  const [projectOpen, setProjectOpen] = useState(false);
  const [reply, setReply] = useState("");
  const [attachmentsAdded, setAttachmentsAdded] = useState(false);
  const [refreshOpen, setRefreshOpen] = useState(false);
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
  if (refreshOpen) {
    return (
      <main className="flex h-screen flex-col justify-end bg-[var(--bg)] p-4 text-[var(--ink)]">
        <div className="mx-auto w-full max-w-[720px]">
          <p className="mb-4" data-testid="ui-refresh-message">{sent || "输入区验收 · 合成会话"}</p>
          <MessageInput
            cwd={"C:\\synthetic\\m296"}
            sessionId="m296-session"
            disabled={false}
            streaming={running}
            onCancel={() => setRunning(false)}
            onSend={(message) => { setSent(message); setRunning(true); }}
            toolbar={<><ModelPicker portal /><PermissionModePicker /></>}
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
        <ContextUsageBar sessionId="m296-session" />
      </header>
      <section className="min-h-0 flex-1 py-4" aria-label="合成会话">
        <p data-testid="project-state">{projectOpen ? "项目已打开：C:\\synthetic\\m296" : "尚未打开项目"}</p>
        <button type="button" data-testid="m296-add-synthetic-attachments" onClick={() => setAttachmentsAdded(true)} className="mt-3 rounded-lg border border-border px-3 py-2">添加附件（合成）</button>
        {attachmentsAdded && <div data-testid="m296-attachments" className="mt-3 flex gap-2"><span>image.png</span><span>40mb.bin · 40 MB</span></div>}
        {projectOpen && <div data-testid="m325-ended-fixture" className="relative h-24">
          <MessageList streaming turnView={{ status: "ended", reason: "会话已结束，结果已保留" }} messages={[{
            id: "m325-stale", role: "assistant", content: "合成历史结果", createdAt: 1,
            turnActivity: { rootTurnId: "m325-root", revision: 1, phase: "working", status: "active", kind: "thin_running", label: "旧快照", waitingReason: null, updatedAt: 1, terminalReason: null, objectiveStatus: "active" },
          }]} />
        </div>}
        {reply && <article aria-label="助手回复" className="mt-4 rounded-xl border border-border bg-surface-2 p-4">{reply}</article>}
        {reply && <button type="button" data-testid="ui-refresh-open" onClick={openRefresh}>输入区验收</button>}
        <p data-testid="turn-state">{reply ? "已结束" : "待发送"}</p>
      </section>
      <MessageInput cwd="C:\\synthetic\\m296" sessionId="m296-session" disabled={!projectOpen} streaming={false} onCancel={() => {}} onSend={() => setReply("合成端点回复：主路径完成")} />
    </main>
  );
}

createRoot(document.getElementById("root")!).render(<Acceptance />);
