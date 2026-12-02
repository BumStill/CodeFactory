// SPDX-License-Identifier: Apache-2.0
import { createRoot } from "react-dom/client";
import { useState } from "react";
import "../styles/globals.css";
import { ContextUsageBar } from "../components/ContextUsageBar";
import { MessageInput } from "../components/MessageInput";
import { freshRuntime, useChatStore } from "../stores/chat";
import { mockIPC } from "@tauri-apps/api/mocks";

const summary = { input_tokens: 12000, output_tokens: 3000, reasoning_tokens: 0, cached_tokens: 0, requests: 1, actual_cost_usd: 0.01, estimated_cost_usd: null, cost_source: "provider_actual" };
const syntheticImage = "C:\\synthetic\\m296\\image.png";
const syntheticLargeFile = "C:\\synthetic\\m296\\40mb.bin";
mockIPC((command) => {
  if (command === "get_usage_dashboard") return { summary };
  if (command === "get_session_usage") return summary;
  if (command === "plugin:dialog|open") return [syntheticImage, syntheticLargeFile];
  if (command === "attachment_metadata") return { max_bytes: 209715200, max_mebibytes: 200, max_clipboard_bytes: 20971520, max_clipboard_mebibytes: 20, max_model_image_bytes: 8388608, max_model_image_mebibytes: 8 };
  if (command === "copy_session_attachments") return [
    { path: syntheticImage, name: "image.png", size_bytes: 68 },
    { path: syntheticLargeFile, name: "40mb.bin", size_bytes: 40 * 1024 * 1024 },
  ];
  return undefined;
});
useChatStore.setState((state) => ({ runtime: { ...state.runtime, "m296-session": { ...freshRuntime(), contextUsage: { used: 42000, limit: 100000, maxLimit: 100000 } } } }));

function Acceptance() {
  const [projectOpen, setProjectOpen] = useState(false);
  const [reply, setReply] = useState("");
  return (
    <main aria-label="M296 Windows real app GUI" className="flex h-screen flex-col bg-surface-0 p-4 text-gray-200">
      <header className="flex items-center justify-between rounded-xl border border-border bg-surface-2 p-3">
        <button type="button" onClick={() => setProjectOpen(true)} className="rounded-lg bg-accent px-4 py-2 text-white">打开合成项目</button>
        <ContextUsageBar sessionId="m296-session" />
      </header>
      <section className="min-h-0 flex-1 py-4" aria-label="合成会话">
        <p data-testid="project-state">{projectOpen ? "项目已打开：C:\\synthetic\\m296" : "尚未打开项目"}</p>
        {reply && <article aria-label="助手回复" className="mt-4 rounded-xl border border-border bg-surface-2 p-4">{reply}</article>}
        <p data-testid="turn-state">{reply ? "已结束" : "待发送"}</p>
      </section>
      <MessageInput cwd="C:\\synthetic\\m296" sessionId="m296-session" disabled={!projectOpen} streaming={false} onCancel={() => {}} onSend={() => setReply("合成端点回复：主路径完成")} />
    </main>
  );
}

createRoot(document.getElementById("root")!).render(<Acceptance />);
