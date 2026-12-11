// SPDX-License-Identifier: Apache-2.0
import { useState } from "react";
import { createRoot } from "react-dom/client";
import "../styles/globals.css";
import { MessageInput } from "../components/MessageInput";
import { ModelPicker } from "../components/ModelPicker";
import { PermissionModePicker } from "../components/PermissionModePicker";
import { useChatStore } from "../stores/chat";

useChatStore.setState({
  activeSession: { id: "synthetic", title: "输入区验收", cwd: "/fixture/project", model_id: "synthetic", permission_mode: "trusted", created_at: 0, updated_at: 0, total_input_tokens: 0, total_output_tokens: 0 },
  activeModel: "synthetic",
  loadModels: async () => {},
});

function App() {
  const [running, setRunning] = useState(false);
  const [theme, setTheme] = useState(document.documentElement.dataset.theme);
  const toggleTheme = () => {
    const next = theme === "dark" ? "light" : "dark";
    document.documentElement.dataset.theme = next;
    setTheme(next);
  };
  const [message, setMessage] = useState("");
  return (
    <main aria-label="Composer refresh acceptance" className="flex h-screen flex-col justify-end bg-[var(--bg)] p-4 text-[var(--ink)]">
      <button type="button" onClick={toggleTheme} className="absolute left-4 top-4">切换主题</button>
      <div className="mx-auto w-full max-w-[720px]">
        <p className="mb-4 text-reading">{message || "输入区验收 · 合成会话"}</p>
        <MessageInput
          cwd="/fixture/project"
          disabled={false}
          streaming={running}
          onSend={(text) => { setMessage(text); setRunning(true); }}
          onCancel={() => setRunning(false)}
          toolbar={<><ModelPicker portal /><PermissionModePicker /></>}
        />
      </div>
    </main>
  );
}

createRoot(document.getElementById("root")!).render(<App />);
