// SPDX-License-Identifier: Apache-2.0
import { expect, it, vi } from "vitest";
import { useChatStore } from "./chat";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("../lib/tauri", async (original) => ({ ...await original<typeof import("../lib/tauri")>(), invoke }));

it.each(["missing", "project", "project_pm_archived", "pm_worker"])('keeps the draft when the local Router resolves to %s', async (kind) => {
  const draft = { id: "draft-a", cwd: "/A", anonymous: false, modelId: "chosen", text: "unsent" };
  useChatStore.setState({ draftSession: draft, activeSession: null });
  invoke.mockReset();
  if (kind === "missing") invoke.mockRejectedValueOnce(new Error("missing"));
  else invoke.mockResolvedValueOnce({ id: "local", kind });
  await expect(useChatStore.getState().selectSession("local", "project_pm")).rejects.toThrow();
  expect(invoke.mock.calls).toEqual([["get_session", { sessionId: "local" }]]);
  expect(useChatStore.getState().draftSession).toBe(draft);
  expect(useChatStore.getState().activeSession).toBeNull();
});
