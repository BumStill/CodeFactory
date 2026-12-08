// SPDX-License-Identifier: Apache-2.0
import { createRoot } from "react-dom/client";
import { useState } from "react";
import "../styles/globals.css";
import { ContextUsageBar } from "../components/ContextUsageBar";
import { MessageInput } from "../components/MessageInput";
import { MessageList } from "../components/MessageList";
import { freshRuntime, useChatStore } from "../stores/chat";

useChatStore.setState((state) => ({ runtime: { ...state.runtime, "m296-session": { ...freshRuntime(), contextUsage: { used: 42000, limit: 100000, maxLimit: 100000 } } } }));

function Acceptance() {
  const [projectOpen, setProjectOpen] = useState(false);
  const [reply, setReply] = useState("");
  const [attachmentsAdded, setAttachmentsAdded] = useState(false);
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
        <p data-testid="turn-state">{reply ? "已结束" : "待发送"}</p>
      </section>
      <MessageInput cwd="C:\\synthetic\\m296" sessionId="m296-session" disabled={!projectOpen} streaming={false} onCancel={() => {}} onSend={() => setReply("合成端点回复：主路径完成")} />
    </main>
  );
}

createRoot(document.getElementById("root")!).render(<Acceptance />);
