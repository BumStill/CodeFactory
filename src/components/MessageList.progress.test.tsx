// SPDX-License-Identifier: Apache-2.0

import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import type { TurnPlan } from "../lib/chatPlan";
import type { UIMessage } from "../stores/chatEvents";
import { MessageList } from "./MessageList";

const plan: TurnPlan = {
  rootTurnId: "user",
  revision: 2,
  explanation: null,
  waitingReason: "等待 CI",
  changeReason: null,
  createdAt: 2,
  steps: [
    { id: "implement", title: "实现修改", kind: "implementation", status: "completed" },
    { id: "verify", title: "验证真实应用", kind: "verification", status: "in_progress" },
    { id: "deliver", title: "交付 PR", kind: "delivery", status: "pending" },
  ],
};

function messages(terminal: boolean): UIMessage[] {
  return [
    { id: "user", role: "user", content: "完成任务", createdAt: 1 },
    {
      id: "assistant",
      role: "assistant",
      content: terminal ? "已完成并验证。" : "正在验证。",
      createdAt: 2,
      durationMs: terminal ? 5_000 : undefined,
      plan: terminal
        ? {
            ...plan,
            waitingReason: null,
            waitingHistory: ["等待 CI"],
            steps: plan.steps.map((step) => ({ ...step, status: "completed" })),
          }
        : plan,
      toolCalls: [
        {
          id: "test",
          name: "bash",
          args: JSON.stringify({ command: "pnpm test" }),
          status: terminal ? "done" : "running",
        },
      ],
      segments: [
        { kind: "tool", toolCallId: "test" },
        { kind: "text", text: terminal ? "已完成并验证。" : "正在验证。" },
      ],
    },
  ];
}

describe("MessageList structured progress and result", () => {
  it("keeps the current and next step visible while the turn runs", () => {
    render(<MessageList messages={messages(false)} streaming turnView={{ status: "running", detail: "正在执行计划", started_at: Date.now() }} cwd={null} />);

    expect(screen.getByRole("progressbar")).toHaveAttribute("aria-valuenow", "33");
    expect(screen.getByText(/当前 · 验证真实应用/)).toBeInTheDocument();
    expect(screen.getByText(/下一步 · 交付 PR/)).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /展开较早的执行过程/ }),
    ).not.toBeInTheDocument();
  });

  it("shows a compact activity snapshot before a structured plan exists", () => {
    render(
      <MessageList
        messages={[
          { id: "user", role: "user", content: "检查并修复", createdAt: 1 },
          {
            id: "assistant",
            role: "assistant",
            content: "",
            createdAt: Date.now() - 5_000,
            turnActivity: {
              rootTurnId: "user",
              revision: 4,
              phase: "recovering",
              status: "active",
              kind: "verification",
              label: "正在补跑检查",
              waitingReason: null,
              updatedAt: Date.now(),
              terminalReason: null,
            },
          },
        ]}
        streaming
        turnView={{ status: "running", detail: "正在补跑检查", started_at: Date.now() }}
        cwd={null}
      />,
    );

    expect(screen.getByTestId("inline-turn-status")).toHaveTextContent(
      "正在补跑检查",
    );
    // M37: the completion gate rerunning its checks is normal background work.
    // It must not read as a fault, and its internal wording must stay off screen.
    expect(screen.getByTestId("inline-turn-status")).toHaveAttribute(
      "data-status-tone",
      "progress",
    );
    expect(screen.getByTestId("inline-turn-status")).not.toHaveTextContent(
      "验证证据不足",
    );
  });

  it("keeps the completion-gate wording off screen for an already-open session", () => {
    // A pre-M37 build persisted the raw completion-gate prose in this field.
    // Reloading that session must not resurrect the warning or the jargon.
    render(
      <MessageList
        messages={[
          { id: "user", role: "user", content: "检查并修复", createdAt: 1 },
          {
            id: "assistant",
            role: "assistant",
            content: "",
            createdAt: Date.now() - 5_000,
            turnActivity: {
              rootTurnId: "user",
              revision: 4,
              phase: "recovering",
              status: "active",
              kind: "verification",
              label: "正在补跑检查",
              waitingReason: "验证证据不足",
              updatedAt: Date.now(),
              terminalReason: null,
            },
          },
        ]}
        streaming
        turnView={{ status: "running", detail: "正在补跑检查", started_at: Date.now() }}
        cwd={null}
      />,
    );

    const pill = screen.getByTestId("inline-turn-status");
    expect(pill).toHaveAttribute("data-status-tone", "progress");
    expect(pill).not.toHaveTextContent("验证证据不足");
  });

  it("keeps a non-terminal system-owned objective visible after the stream closes", () => {
    const nextObservationAt = Date.now() + 30_000;
    const activity = {
      rootTurnId: "user",
      revision: 5,
      phase: "recovering",
      status: "active",
      kind: "remediation",
      label: "已切换到备用模型 route",
      waitingReason: "等待退避窗口结束",
      updatedAt: Date.now(),
      terminalReason: null,
      objectiveId: "objective-1",
      objectiveStatus: "waiting_system",
      recoveryOwner: "系统恢复监督器",
      nextObservationAt,
      lastProgressAt: Date.now() - 5_000,
    } as UIMessage["turnActivity"] & {
      objectiveId: string;
      objectiveStatus: "waiting_system";
      recoveryOwner: string;
      nextObservationAt: number;
      lastProgressAt: number;
    };

    render(
      <MessageList
        messages={[
          { id: "user", role: "user", content: "完成并发布", createdAt: 1 },
          {
            id: "assistant",
            role: "assistant",
            content: "模型连接暂时中断。",
            createdAt: Date.now() - 10_000,
            turnActivity: activity,
          },
        ]}
        streaming={false}
        turnView={{ status: "waiting", on: "自动重试：模型连接暂时中断", actor: "system", until: nextObservationAt, started_at: Date.now() }}
        cwd={null}
      />,
    );

    const progress = screen.getByTestId("inline-turn-status");
    // CF-RSB-R1/R5: the banner no longer names an internal recovery owner or
    // echoes a raw backend label ("… route"); it states the plain state.
    expect(progress).not.toHaveTextContent("系统恢复监督器");
    expect(progress).not.toHaveTextContent("route");
    // CF-RSB-R3: waiting is shown with a truthful estimate, not "0ms".
    expect(progress).toHaveTextContent("自动重试：模型连接暂时中断");
    expect(progress).not.toHaveTextContent("截止");
    for (const forbiddenAction of [
      /继续执行/,
      /重试/,
      /重新发送/,
      /回到对话/,
    ]) {
      expect(screen.queryByRole("button", { name: forbiddenAction })).not.toBeInTheDocument();
    }
  });

  it("retires the progress banner once a system incident settles the transport turn", () => {
    // technical_recovery_exhausted remains system-owned but settles this turn.
    // The banner must not keep
    // advertising a next step, a live timer and an ETA for a turn nobody is running.
    const activity = {
      rootTurnId: "user",
      revision: 52,
      phase: "waiting",
      status: "waiting_system",
      kind: "technical_recovery_exhausted",
      label: "自动恢复已达到安全上限；系统已登记故障，无需补充输入",
      waitingReason: "technical_recovery_exhausted",
      updatedAt: Date.now(),
      terminalReason: "technical_recovery_exhausted",
      objectiveId: "objective-1",
      objectiveStatus: "waiting_system",
    } as UIMessage["turnActivity"] & {
      objectiveId: string;
      objectiveStatus: "waiting_system";
    };

    render(
      <MessageList
        messages={[
          { id: "user", role: "user", content: "只读分析", createdAt: 1 },
          {
            id: "assistant",
            role: "assistant",
            content: "分析结论如上，当前未修改代码。",
            createdAt: Date.now() - 10_000,
            plan,
            turnActivity: activity,
          },
        ]}
        streaming
        turnView={{ status: "ended", reason: "自动恢复已达到安全上限" }}
        cwd={null}
      />,
    );

    expect(screen.queryByTestId("turn-progress")).not.toBeInTheDocument();
    expect(screen.queryByTestId("inline-turn-status")).not.toBeInTheDocument();
    expect(screen.queryByText(/下一步 · /)).not.toBeInTheDocument();
    expect(screen.queryByText(/预计还需/)).not.toBeInTheDocument();
  });

  it("does not revive progress from an older segment after the root turn settles", () => {
    render(
      <MessageList
        messages={[
          { id: "user", role: "user", content: "继续完成", createdAt: 1 },
          {
            id: "assistant-before-steer",
            role: "assistant",
            rootTurnId: "user",
            content: "正在等待 CI。",
            createdAt: 2,
            plan,
            turnActivity: {
              rootTurnId: "user",
              revision: 8,
              phase: "waiting",
              status: "waiting_system",
              kind: "remediation",
              label: "系统仍在处理",
              waitingReason: "等待 CI",
              updatedAt: 8,
              terminalReason: null,
              objectiveStatus: "waiting_system",
            },
          },
          {
            id: "steer",
            role: "user",
            content: "继续收尾",
            createdAt: 8.5,
          },
          {
            id: "assistant-final",
            role: "assistant",
            rootTurnId: "user",
            content: "系统已登记故障，无需补充输入。",
            createdAt: 9,
            turnSettledAt: 9,
            turnActivity: {
              rootTurnId: "user",
              revision: 9,
              phase: "waiting",
              status: "waiting_system",
              kind: "technical_recovery_exhausted",
              label: "系统已登记故障，无需补充输入",
              waitingReason: "technical_recovery_exhausted",
              updatedAt: 9,
              terminalReason: "technical_recovery_exhausted",
              objectiveStatus: "waiting_system",
            },
          },
        ]}
        streaming={false}
        turnActive={false}
        cwd={null}
      />,
    );

    expect(screen.queryByTestId("turn-progress")).not.toBeInTheDocument();
    expect(screen.queryByTestId("inline-turn-status")).not.toBeInTheDocument();
    expect(screen.queryByText(/等待中/)).not.toBeInTheDocument();
    expect(screen.getAllByTestId("settled-turn-status")).toHaveLength(1);
  });

  it("does not revive progress from an older root after the latest root settles", () => {
    render(
      <MessageList
        messages={[
          { id: "root-old", role: "user", content: "旧任务", createdAt: 1 },
          {
            id: "assistant-old",
            role: "assistant",
            rootTurnId: "root-old",
            content: "旧任务正在等待 CI。",
            createdAt: 2,
            plan: { ...plan, rootTurnId: "root-old" },
            turnActivity: {
              rootTurnId: "root-old",
              revision: 8,
              phase: "waiting",
              status: "waiting_system",
              kind: "remediation",
              label: "旧任务仍在处理",
              waitingReason: "等待 CI",
              updatedAt: 8,
              terminalReason: null,
              objectiveStatus: "waiting_system",
            },
          },
          { id: "root-new", role: "user", content: "新任务", createdAt: 9 },
          {
            id: "assistant-new",
            role: "assistant",
            rootTurnId: "root-new",
            content: "新任务已登记系统故障。",
            createdAt: 10,
            turnSettledAt: 10,
            turnActivity: {
              rootTurnId: "root-new",
              revision: 2,
              phase: "waiting",
              status: "waiting_system",
              kind: "technical_recovery_exhausted",
              label: "系统已登记故障，无需补充输入",
              waitingReason: "technical_recovery_exhausted",
              updatedAt: 10,
              terminalReason: "technical_recovery_exhausted",
              objectiveStatus: "waiting_system",
            },
          },
        ]}
        streaming={false}
        turnActive={false}
        cwd={null}
      />,
    );

    expect(screen.queryByTestId("turn-progress")).not.toBeInTheDocument();
    expect(screen.queryByTestId("inline-turn-status")).not.toBeInTheDocument();
    expect(screen.queryByText("旧任务仍在处理")).not.toBeInTheDocument();
  });

  it("keeps a long-tool waiting reason visible even when a structured plan exists", () => {
    const running = messages(false);
    running[1] = {
      ...running[1],
      plan: { ...plan, waitingReason: null },
      turnActivity: {
        rootTurnId: "user",
        revision: 8,
        phase: "working",
        status: "active",
        kind: "tool",
        label: "命令仍在运行（约 1 分钟）",
        waitingReason: "命令已连续运行约 1 分钟",
        updatedAt: Date.now(),
        terminalReason: null,
      },
    };

    render(<MessageList messages={running} streaming turnView={{ status: "running", detail: "命令已连续运行约 1 分钟", started_at: Date.now() - 60000 }} cwd={null} />);

    expect(screen.getByTestId("inline-turn-status")).toHaveTextContent(
      "命令已连续运行约 1 分钟",
    );
    expect(screen.getByTestId("turn-progress")).not.toHaveTextContent(
      "SECRET_COMMAND",
    );
  });

  it("forms a local result snapshot immediately after the terminal state", () => {
    const onOpenEvidence = vi.fn();
    render(
      <MessageList
        messages={messages(true)}
        streaming={false}
        cwd={null}
        onOpenEvidence={onOpenEvidence}
      />,
    );

    expect(screen.getByTestId("turn-result-snapshot")).toHaveTextContent("已完成");
    fireEvent.click(screen.getByRole("button", { name: "查看改动" }));
    expect(onOpenEvidence).toHaveBeenCalledWith("assistant");
    expect(screen.queryByText("改动的文件")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "结果摘要" }));
    expect(screen.getByRole("status")).toHaveTextContent("完成 3/3 个计划步骤");
  });

  it("does not claim a plan is done when the same turn has a boundary failure", () => {
    const failed = messages(true);
    failed[1] = {
      ...failed[1],
      failureEvidence: "provider credential unavailable",
    };

    render(<MessageList messages={failed} streaming={false} cwd={null} />);

    const card = screen.getByTestId("turn-result-snapshot");
    expect(card).toHaveAttribute("data-verdict", "incomplete");
    expect(card).toHaveTextContent("还没做完");
    expect(card).not.toHaveTextContent("已完成");
    expect(card).not.toHaveTextContent("证据");
    expect(card).not.toHaveTextContent("需要你处理");
    expect(screen.getByTestId("failure-resolution-card")).toHaveAccessibleName("失败证据");
    expect(screen.queryByText("需要处理")).not.toBeInTheDocument();
  });

  it.each([
    ["system", "系统处理中", false],
    ["external", "外部等待", false],
    ["user", "需要你处理", true],
  ] as const)("keeps failure evidence neutral when next action owner is %s", (owner, label, userOwned) => {
    const failed = messages(true);
    failed[1] = {
      ...failed[1],
      failureEvidence: "provider credential unavailable",
      plan: {
        ...failed[1].plan!,
        waitingReason: "等待下一步",
        nextActionOwner: owner,
      },
    };

    render(<MessageList messages={failed} streaming={false} cwd={null} />);

    expect(screen.getByTestId("failure-resolution-card")).toHaveAccessibleName("失败证据");
    expect(screen.getByTestId("turn-result-snapshot")).toHaveTextContent(label);
    expect(screen.queryByText("需要处理")).not.toBeInTheDocument();
    expect(screen.queryAllByText("需要你处理")).toHaveLength(userOwned ? 1 : 0);
  });
});
