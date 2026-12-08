// SPDX-License-Identifier: Apache-2.0
import { render, screen } from "@testing-library/react";
import { expect, it } from "vitest";
import { MessageList } from "./MessageList";
import type { UIMessage } from "../stores/chatEvents";

const history: UIMessage[] = [{
  id: "old", role: "assistant", content: "已保存的结论", createdAt: 1,
  turnActivity: { rootTurnId: "root", revision: 1, phase: "working", status: "active", kind: "tool",
    label: "旧工具状态", waitingReason: "旧重试理由", updatedAt: 1, terminalReason: null,
    objectiveStatus: "waiting_system", recoveryOwner: "objective-supervisor:chat" },
}];

it("renders only the backend phase, with a concrete object and deadline for waits", () => {
  const now = Date.now();
  const { rerender } = render(<MessageList messages={history} streaming={false}
    turnView={{ status: "running", detail: "正在调用模型", started_at: now }} />);
  const banner = () => screen.getByTestId("inline-turn-status");
  expect(banner()).toHaveTextContent("正在调用模型");
  expect(banner()).not.toHaveTextContent(/旧重试理由|objective-supervisor/);

  rerender(<MessageList messages={history} streaming
    turnView={{ status: "waiting", on: "等你批准：git status", actor: "user", until: now + 120000, started_at: now }} />);
  expect(banner()).toHaveTextContent(/等你批准：git status.*审批截止/);
  expect(banner()).toHaveAttribute("data-status-tone", "warning");

  rerender(<MessageList messages={history} streaming
    turnView={{ status: "ended", reason: "没有可确认的恢复时间，记录已保留" }} />);
  expect(screen.queryByTestId("inline-turn-status")).toBeNull();
  expect(screen.getByText("没有可确认的恢复时间，记录已保留")).toBeVisible();
  expect(screen.getByText("已保存的结论")).toBeVisible();
});
