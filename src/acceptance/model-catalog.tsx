// SPDX-License-Identifier: Apache-2.0
import { createRoot } from "react-dom/client";
import { mockIPC } from "@tauri-apps/api/mocks";
import { ModelPicker } from "../components/ModelPicker";
import type { Settings } from "../lib/tauri";
import { useChatStore } from "../stores/chat";
import { useSettingsStore } from "../stores/settings";
import "../styles/globals.css";

const params = new URLSearchParams(location.search);
const theme = params.get("theme") === "light" ? "light" : "dark";
document.documentElement.dataset.theme = theme;
const settings: Settings = {
  theme,
  permissions: { allow: [], ask: [], deny: [], full_access: true },
  shell: { shell: "" },
  auto_create_pr: false,
  font_family: "Inter",
  mono_font_family: "monospace",
  font_size: 14,
  default_endpoint: "fixture",
  default_model: "selected-model",
  endpoints: {
    fixture: {
      base_url: "https://models.invalid/v1",
      api_style: "openai",
      custom_models: [{ id: "configured-model" }],
      active_model: "selected-model",
    },
  },
};
const models = [
  { id: "configured-model", name: "Configured Model", context_length: 32768, is_custom: true },
  { id: "selected-model", name: "Selected Model", context_length: 0 },
];
mockIPC((command, payload) => {
  if (command === "get_endpoint_active_model") return settings.default_model;
  if (command === "list_models") {
    if ((payload as { cachedOnly?: boolean })?.cachedOnly) return { models };
    return { models, warning: params.get("failure") === "offline" ? "无法连接模型服务，请检查网络" : "API 密钥无效或无权读取目录" };
  }
  if (command === "get_session_usage_window_overrides") return [];
  return null;
});
useSettingsStore.setState({ settings });
useChatStore.setState({ activeModel: settings.default_model });
createRoot(document.getElementById("root")!).render(
  <main aria-label="M321 模型目录验收" className="flex min-h-screen items-end justify-end bg-surface-1 p-4">
    <ModelPicker portal />
  </main>,
);
