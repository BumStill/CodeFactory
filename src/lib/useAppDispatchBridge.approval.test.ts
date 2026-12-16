// SPDX-License-Identifier: Apache-2.0
import { beforeEach, expect, it, vi } from "vitest";
import { spawnSync } from "node:child_process";
import { reduceChatStreamEvent } from "../stores/chatEvents";
import { useChatStore } from "../stores/chat";
import { useAppDispatchBridge } from "./useAppDispatchBridge";

const { bridge, invoke } = vi.hoisted(() => ({ bridge: vi.fn(), invoke: vi.fn() }));
vi.mock("./useDesktopDispatchBridge", () => ({ useDesktopDispatchBridge: bridge }));
vi.mock("./tauri", async (load) => ({ ...await load<typeof import("./tauri")>(), invoke }));
type Runtime = ReturnType<typeof useChatStore.getState>["runtime"][string];
function request(intent: string) {
  const base = { messages: [{ id: "m", role: "assistant", content: "" }], streaming: true, revision: 1 } as Runtime;
  return { ...base, ...reduceChatStreamEvent(base, {
    type: "permission_request", intent_id: intent, tool_call_id: "call", tool_name: "bash", args: {}, expires_at: 123,
  } as Parameters<typeof reduceChatStreamEvent>[1], "m") };
}
const current = () => useChatStore.getState().runtime;
const resolve = (approve = true) => bridge.mock.calls[0][0].handlers.resolveApproval({ approvalId: "a", approve });
beforeEach(() => {
  vi.clearAllMocks();
  useChatStore.setState({ runtime: { original: request("a"), other: request("b") } });
  useAppDispatchBridge(vi.fn());
});

it("clears only after native success, before execution, and preserves the final result", async () => {
  let settle!: () => void;
  invoke.mockReturnValueOnce(new Promise<void>(ok => { settle = ok; }));
  const other = current().other;
  const response = resolve();
  expect(current().original.pendingPermission?.intentId).toBe("a");
  settle();
  await response;
  expect(invoke).toHaveBeenCalledTimes(1);
  expect(invoke).toHaveBeenCalledWith("respond_to_permission", { intentId: "a", allow: true });
  expect(current().other).toBe(other);
  const running = current().original;
  expect.soft(running.pendingPermission).toBeNull();
  expect.soft(running.messages[0].toolCalls?.[0].status).toBe("running");
  const result = spawnSync(process.execPath, ["-p", "6*7"], { encoding: "utf8", timeout: 3000 });
  expect(result.status).toBe(0);
  const ended = reduceChatStreamEvent(running, { type: "tool_result", tool_call_id: "call", content: result.stdout.trim(), status: "done", is_error: false } as Parameters<typeof reduceChatStreamEvent>[1], "m");
  expect(ended.pendingPermission).toBeNull();
  expect(ended.messages[0].toolCalls?.[0]).toMatchObject({ status: "done", result: "42" });
});

it("ignores a late reply after replacement even with a reused tool call id", async () => {
  const response = resolve();
  const replacement = request("new");
  useChatStore.setState({ runtime: { ...current(), original: replacement } });
  await response;
  expect(current().original).toBe(replacement);
});

it("does not settle on native failure", async () => {
  const before = current();
  invoke.mockRejectedValueOnce(new Error("expired"));
  await expect(resolve()).rejects.toThrow("expired");
  expect(current()).toBe(before);
});

it("mirrors denial without another IPC", async () => {
  await resolve(false);
  expect(current().original.pendingPermission).toBeNull();
  expect(current().original.messages[0].toolCalls?.[0].status).toBe("denied");
  expect(invoke).toHaveBeenCalledTimes(1);
});
