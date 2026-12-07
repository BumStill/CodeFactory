// SPDX-License-Identifier: Apache-2.0
import { beforeEach, describe, expect, it, vi } from "vitest";
import { useChatStore } from "./chat";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
}));

vi.mock("../lib/tauri", () => ({
  invoke: mocks.invoke,
  onStream: vi.fn(),
  onSessionUpdated: vi.fn(),
  sendMessageAnonymous: vi.fn(),
}));

type CatalogState = typeof useChatStore.getState extends () => infer State
  ? State & { modelCatalogWarning?: string | null }
  : never;

describe("chat store model loading", () => {
  beforeEach(() => {
    mocks.invoke.mockReset();
    useChatStore.setState({ models: [] });
  });

  it("M321 retains same-endpoint rows and explains an IPC catalog failure", async () => {
    const model = { id: "configured-model", name: "Configured Model", context_length: 32768 };
    mocks.invoke.mockResolvedValueOnce([model]).mockRejectedValueOnce("MODEL_CATALOG_UNAVAILABLE: fixture failure");
    await useChatStore.getState().loadModels("fixture");
    await useChatStore.getState().loadModels("fixture");
    const { models, modelCatalogWarning } = useChatStore.getState() as CatalogState;
    expect({ models, modelCatalogWarning }).toEqual({
      models: [model],
      modelCatalogWarning: "无法读取模型目录，请检查端点配置后重试",
    });
  });

  it("does not let an older endpoint response replace the latest endpoint models", async () => {
    let resolveChatgpt:
      | ((models: Array<{ id: string; name: string }>) => void)
      | undefined;
    let resolveDeepseek:
      | ((models: Array<{ id: string; name: string }>) => void)
      | undefined;

    mocks.invoke.mockImplementation((_command: string, args: { endpointName: string }) => {
      return new Promise((resolve) => {
        if (args.endpointName === "chatgpt") {
          resolveChatgpt = resolve;
        } else if (args.endpointName === "deepseek") {
          resolveDeepseek = resolve;
        }
      });
    });

    const chatgptLoad = useChatStore.getState().loadModels("chatgpt");
    const deepseekLoad = useChatStore.getState().loadModels("deepseek");

    resolveDeepseek?.([{ id: "deepseek-v4-pro", name: "DeepSeek V4 Pro" }]);
    await deepseekLoad;
    expect(useChatStore.getState().models.map((model) => model.id)).toEqual([
      "deepseek-v4-pro",
    ]);

    resolveChatgpt?.([{ id: "gpt-5.6-sol", name: "GPT-5.6 Sol" }]);
    await chatgptLoad;

    expect(useChatStore.getState().models.map((model) => model.id)).toEqual([
      "deepseek-v4-pro",
    ]);
  });
});
