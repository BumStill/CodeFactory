// SPDX-License-Identifier: Apache-2.0
import { createRoot } from "react-dom/client";
import { mockIPC } from "@tauri-apps/api/mocks";
import { ModelPicker } from "../components/ModelPicker";
import { useChatStore } from "../stores/chat";
import type { Session } from "../lib/tauri";
import "../styles/globals.css";
document.documentElement.dataset.theme = new URLSearchParams(location.search).get("theme") ?? "dark";
let unexpectedReleaseIPC = false;
mockIPC((command) => {
  if (command.includes("session_release_urgency")) unexpectedReleaseIPC = true;
  throw new Error(`Unexpected IPC: ${command}`);
});
Object.defineProperty(window, "releaseUrgencyIPCUsed", { get: () => unexpectedReleaseIPC });
useChatStore.setState({
  activeSession: { id: "synthetic-release-session", kind: "project", endpoint_id: "openrouter" } as Session,
  activeModel: "synthetic-model",
  loadModels: async () => {},
});
createRoot(document.getElementById("root")!).render(<main className="min-h-screen bg-surface-1 p-4 text-gray-200"><ModelPicker portal /></main>);
