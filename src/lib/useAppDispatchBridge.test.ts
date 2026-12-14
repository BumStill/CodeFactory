// SPDX-License-Identifier: Apache-2.0
import { beforeEach, expect, it, vi } from "vitest";
import { applyDispatchRequest } from "./desktopDispatch";
import type { DispatchHandlers } from "./desktopDispatch";
import { useAppDispatchBridge } from "./useAppDispatchBridge";

const m = vi.hoisted(() => ({
  bridge: vi.fn(), invoke: vi.fn(), send: vi.fn(), setModel: vi.fn(),
  store: { activeModel: "paid-global-default", loadSessions: vi.fn(), selectSession: vi.fn(), createSession: vi.fn() },
}));
vi.mock("./useDesktopDispatchBridge", () => ({ useDesktopDispatchBridge: m.bridge }));
vi.mock("./tauri", () => ({ invoke: m.invoke }));
vi.mock("../stores/chat", () => ({ useChatStore: { getState: () => m.store } }));
vi.mock("./dispatchActions", () => ({ dispatchSend: m.send, dispatchSetModel: m.setModel, dispatchSetPermission: vi.fn(), dispatchStatus: vi.fn(), dispatchStop: vi.fn() }));
vi.mock("./subscriptionQuota", () => ({ getQuota: vi.fn(), setQuotaCap: vi.fn() }));
vi.mock("./modelUsageWindows", () => ({ getUsageWindows: vi.fn(), setUsageWindow: vi.fn(), setSessionUsageWindowOverride: vi.fn() }));

beforeEach(() => vi.resetAllMocks());
const request = { project: "/synthetic/project", message: "fixture", client_request_id: "stable-key", subscription_only: true, delivery_authorized: false };
function dispatch(fields: Record<string, unknown>) {
  useAppDispatchBridge(vi.fn());
  const { handlers } = m.bridge.mock.calls[0][0] as { handlers: DispatchHandlers };
  return applyDispatchRequest({ request_id: "fixture", operation: "create_and_send", request: fields }, handlers);
}

it("passes the subscription flag and stable key to native materialization without selecting a global model", async () => {
  m.invoke.mockResolvedValueOnce([{ id: "pinned", model_id: "chatgpt-model" }, "durable-root"]);
  m.send.mockResolvedValueOnce({ session_id: "pinned" });
  expect(await dispatch(request)).toMatchObject({ ok: true, result: { session_id: "pinned", model: "chatgpt-model" } });
  expect(m.invoke.mock.calls).toEqual([["materialize_dispatch_session", {
    clientRequestId: "stable-key", cwd: "/synthetic/project", modelId: "", firstMessage: "fixture", subscriptionOnly: true,
  }]]);
  expect(m.send).toHaveBeenCalledTimes(1);
  expect(m.send).toHaveBeenCalledWith({ sessionId: "pinned", message: "fixture", mode: "steer", rootTurnId: "durable-root", deliveryAuthorized: false, releaseUrgency: undefined });
  expect(m.setModel).not.toHaveBeenCalled();
  expect(m.store.createSession).not.toHaveBeenCalled();
  expect(m.store.activeModel).toBe("paid-global-default");
});

it.each([true, false])("checks an existing keyed root without sending again (confirmed=%s)", async (confirmed) => {
  m.invoke.mockResolvedValueOnce([{ id: "pinned", model_id: "fixture" }, "original", true]);
  m.invoke.mockResolvedValueOnce(confirmed ? {
    session_id: "pinned", root_turn_id: "original", turn_exists: true, status: "started", next_at: null,
  } : null);
  const response = await dispatch(request);
  expect(m.send).not.toHaveBeenCalled();
  expect(m.invoke).toHaveBeenLastCalledWith("dispatch_delivery_receipt", {
    sessionId: "pinned", rootTurnId: "original", message: "fixture",
  });
  expect(response.ok).toBe(confirmed);
  expect(m.setModel).not.toHaveBeenCalled();
});

it("does not fall back to ordinary session creation when subscription materialization fails", async () => {
  m.invoke.mockRejectedValueOnce(new Error("subscription unavailable"));
  expect(await dispatch(request)).toMatchObject({ ok: false });
  expect(m.invoke).toHaveBeenCalledTimes(1);
  expect(m.send).not.toHaveBeenCalled();
  expect(m.store.createSession).not.toHaveBeenCalled();
  expect(m.setModel).not.toHaveBeenCalled();
});

it("refuses a paid model override before touching the native bridge", async () => {
  expect(await dispatch({ ...request, model: "deepseek" })).toMatchObject({ ok: false });
  expect(m.invoke).not.toHaveBeenCalled();
  expect(m.setModel).not.toHaveBeenCalled();
  expect(m.send).not.toHaveBeenCalled();
});
