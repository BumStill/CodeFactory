// SPDX-License-Identifier: Apache-2.0
import { act, render, screen, waitFor } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import type { TurnView } from "./turnView";
import { useTurnView } from "./turnView";
import { MessageList } from "../components/MessageList";

const ipc = vi.hoisted(() => ({ invoke: vi.fn(), subscribe: vi.fn(), stop: vi.fn() }));
vi.mock("./tauri", () => ({ invoke: ipc.invoke, onTurnViewChanged: ipc.subscribe }));

function Session({ id }: { id: string }) {
  const turnView = useTurnView(id);
  return <MessageList streaming turnView={turnView} messages={[
    { id: "old", role: "assistant", content: "已保留的结果", createdAt: 1, turnActivity: {
      rootTurnId: "root", revision: 1, phase: "working", status: "active", kind: "tool_wait",
      label: "旧工具快照", waitingReason: null, updatedAt: 1, objectiveStatus: "waiting_system", terminalReason: null,
    } },
  ]} />;
}

it("renders approval and first-response waits, then clears them on backend events and focus", async () => {
  const now = Date.now();
  let view: TurnView = { status: "ended", reason: "会话已结束" };
  let invalidate = () => {};
  ipc.invoke.mockImplementation(async () => view);
  ipc.subscribe.mockImplementation(async (_id, callback) => { invalidate = callback; return ipc.stop; });
  const rendered = render(<Session id="fixture" />);
  expect(await screen.findByText("会话已结束")).toBeVisible();
  expect(screen.queryByTestId("inline-turn-status")).toBeNull();

  view = { status: "waiting", actor: "user", on: "等你批准：git status", started_at: now, until: now + 300000 };
  await act(async () => { invalidate(); });
  expect(await screen.findByTestId("inline-turn-status")).toHaveTextContent("等你批准：git status");

  view = { status: "waiting", actor: "system", on: "等 DeepSeek 首次回复", started_at: now - 41000, until: now + 49000 };
  await act(async () => { invalidate(); });
  await waitFor(() => expect(screen.getByTestId("inline-turn-status")).toHaveTextContent(/等 DeepSeek 首次回复.*已 00:4[12]/));

  view = { status: "ended", reason: "DeepSeek 首次回复超时；记录已保留" };
  act(() => { window.dispatchEvent(new Event("focus")); });
  expect(await screen.findByText(view.reason)).toBeVisible();
  expect(screen.queryByTestId("inline-turn-status")).toBeNull();
  rendered.unmount();
  expect(ipc.stop).toHaveBeenCalledOnce();
});
