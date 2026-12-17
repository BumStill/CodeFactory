// SPDX-License-Identifier: Apache-2.0
//
// Completion-gate isolation tests for MessageList.
//
// Two field reports shape this contract. 2026-07-16: every rejected candidate
// rendered as a full normal reply, so the assistant appeared to repeat itself
// for 13 minutes. 2026-07-25: the fix for that erased the whole turn instead —
// one session lost 1111 rows of visible work, up to 152 steps at once.
//
// The contract that satisfies both: the gate's own control traffic (injected
// prompts) never renders, and withdrawn final-answer drafts do not remain as
// normal assistant replies. Recovery-round work still stays in the live turn
// timeline as ordinary steps; only the last accepted prose block is the answer.

import { describe, it, expect } from "vitest";
import { render, screen } from "@testing-library/react";
import { MessageList } from "./MessageList";
import {
  reduceChatStreamEvent,
  type ChatEventState,
  type UIMessage,
} from "../stores/chatEvents";

const msg = (over: Partial<UIMessage> = {}): UIMessage => ({
  id: "m1",
  role: "assistant",
  content: "candidate answer with a very long plan",
  createdAt: Date.now(),
  ...over,
});

describe("MessageList completion-review isolation", () => {
  it("keeps the model error and reported usage after a successful browser read", () => {
    const detail = "模型返回了空答复。已完成的工具结果和当前进度已保留，本次未重放工具操作。";
    let state: ChatEventState = {
      messages: [msg({ id: "a", rootTurnId: "root", content: "" })],
      streaming: true, inputTokenTotal: 0, outputTokenTotal: 0,
      pendingPermission: null, contextUsage: null, compressionToast: null,
    };
    const apply = (event: Parameters<typeof reduceChatStreamEvent>[1]) => {
      state = reduceChatStreamEvent(state, event, "a");
    };
    apply({ type: "tool_call_start", id: "t", name: "browser_session", args: { action: "read" } });
    apply({ type: "tool_result", tool_call_id: "t", content: "Example Domain", is_error: false, status: "done" });
    apply({ type: "interrupted_usage", input_tokens: 120, output_tokens: 8 });
    apply({ type: "completion_gate_action", kind: "turn_notice", detail });
    apply({
      type: "turn_activity_updated", root_turn_id: "root", revision: 2, phase: "finalizing",
      status: "failed_internal", recent_activity_kind: "model_output_incomplete",
      recent_activity_label: "模型答复未完成", terminal_reason: "model_output_incomplete", updated_at: Date.now(),
    });
    apply({ type: "error", message: detail });
    apply({ type: "interrupted_usage", input_tokens: 120, output_tokens: 8 });
    expect(state.messages[0].toolCalls?.[0]).toMatchObject({ status: "done", result: "Example Domain" });
    expect(state.streaming).toBe(false);
    expect(state.transportDoneSucceeded).toBe(false);
    const { rerender } = render(<MessageList messages={state.messages} streaming={false} cwd={null} />);
    expect(screen.getAllByText(detail)).toHaveLength(1);
    expect(screen.getByTestId("settled-turn-status")).toHaveTextContent("128 tokens");
    rerender(<MessageList streaming={false} cwd={null} messages={[
      { ...state.messages[0], gateActions: undefined },
      msg({ id: "notice", role: "system", completionState: "turn_notice", content: detail }),
    ]} />);
    expect(screen.getAllByText(detail)).toHaveLength(1);
  });

  it("hides gate-rejected final-answer drafts while keeping the accepted final reply", () => {
    render(
      <MessageList
        messages={[
          msg({ id: "candidate", completionState: "rejected_candidate" }),
          msg({ id: "final", content: "brief final answer" }),
        ]}
        streaming={false}
        cwd={null}
      />,
    );

    expect(screen.queryByText(/candidate answer with a very long plan/)).toBeNull();
    expect(screen.getByText(/brief final answer/)).toBeTruthy();
    expect(screen.queryByText(/完成度检查|执行已中断|第 \d\/3 次/)).toBeNull();
  });

  it("does not render gate-rejected assistant delivery-summary drafts", () => {
    render(
      <MessageList
        messages={[
          msg({ id: "user", role: "user", content: "修复并上线" }),
          msg({
            id: "draft-final",
            content: "已修复并发布：**v1.69.1**。",
            completionState: "rejected_candidate",
          }),
          msg({ id: "real-final", content: "补充验证已通过。" }),
        ]}
        streaming={false}
        cwd={null}
      />,
    );

    expect(screen.queryByText(/已修复并发布/)).toBeNull();
    expect(screen.getByText(/补充验证已通过/)).toBeTruthy();
  });

  it("hides persisted gate instructions entirely", () => {
    const { container } = render(
      <MessageList
        messages={[
          msg({
            id: "recovery",
            role: "user",
            content: "The completion gate rejected the attempted final response…",
            completionState: "gate_recovery",
          }),
          msg({
            id: "ready",
            role: "user",
            content: "The structured completion evidence is satisfied…",
            completionState: "gate_ready",
          }),
          msg({
            id: "blocked",
            role: "user",
            content: "Completion blocked because required verification is still missing…",
            completionState: "gate_blocked",
          }),
        ]}
        streaming={false}
        cwd={null}
      />,
    );

    expect(container.textContent).toBe("");
    expect(container.querySelector(".justify-end")).toBeNull();
  });

  it("keeps the recovery round's work on screen and ends with the final answer", () => {
    let state: ChatEventState = {
      messages: [
        msg({
          id: "streaming",
          content: "先执行与用户无关的内部步骤。",
          toolCalls: [
            { id: "old", name: "bash", args: "{}", status: "done", result: "ok" },
          ],
          segments: [
            { kind: "text", text: "先执行与用户无关的内部步骤。" },
            { kind: "tool", toolCallId: "old" },
          ],
        }),
      ],
      streaming: true,
      inputTokenTotal: 0,
      outputTokenTotal: 0,
      pendingPermission: null,
      contextUsage: null,
      compressionToast: null,
    };

    state = reduceChatStreamEvent(
      state,
      {
        type: "completion_gate_action",
        kind: "recovery",
        detail: "background services require a later successful bounded functional probe",
      },
      "streaming",
    );
    state = reduceChatStreamEvent(
      state,
      { type: "text_delta", content: "后台服务已运行，现在执行后续探针。" },
      "streaming",
    );
    state = reduceChatStreamEvent(
      state,
      { type: "tool_call_start", id: "probe", name: "bash", args: {} },
      "streaming",
    );
    state = reduceChatStreamEvent(
      state,
      { type: "completion_gate_action", kind: "ready", detail: "" },
      "streaming",
    );
    state = reduceChatStreamEvent(
      state,
      {
        type: "text_delta",
        content: "已完成：拆任务能力已内置到当前会话，用户无需进入独立页面。",
      },
      "streaming",
    );

    const { container } = render(
      <MessageList messages={state.messages} streaming={false} cwd={null} />,
    );
    // Everything the model did survives, in order…
    expect(screen.getByText(/先执行与用户无关的内部步骤/)).toBeTruthy();
    expect(screen.getByText(/后台服务已运行，现在执行后续探针/)).toBeTruthy();
    // …as dim step lines, with only the last prose block as the answer.
    expect(container.querySelectorAll("[data-segment='step']").length).toBe(2);
    expect(
      screen.getByText("已完成：拆任务能力已内置到当前会话，用户无需进入独立页面。"),
    ).toBeTruthy();
    // The gate's own vocabulary still never reaches the screen.
    expect(screen.queryByText(/完成度检查|执行已中断|background services/)).toBeNull();
  });

  it("shows a user-facing verification warning without internal gate wording", () => {
    render(
      <MessageList
        messages={[
          msg({
            id: "warning",
            content: "功能已经内置到会话。",
            gateActions: [
              { kind: "warning", detail: "⚠ 仍有一项检查未通过。" },
            ],
          }),
        ]}
        streaming={false}
        cwd={null}
      />,
    );

    expect(screen.getByText("功能已经内置到会话。")).toBeTruthy();
    expect(screen.getByText("⚠ 仍有一项检查未通过。")).toBeTruthy();
    expect(screen.queryByText(/完成度检查|completion gate/)).toBeNull();
  });

  it("renders a persisted turn error as a visible error notice, not a user bubble", () => {
    // 2026-07-21 field report: four interruptions, zero forensic trace — the
    // error only existed as a transient stream event. Persisted turn errors
    // must render as an error notice and survive reloads.
    const { container } = render(
      <MessageList
        messages={[
          msg({
            id: "err",
            role: "user",
            content: "[回合错误] 400 This model does not support image input",
            completionState: "turn_error",
          }),
        ]}
        streaming={false}
        cwd={null}
      />,
    );
    expect(screen.getByText(/回合中断/)).toBeTruthy();
    expect(screen.getByText(/does not support image input/)).toBeTruthy();
    expect(container.querySelector(".justify-end")).toBeNull();
  });

  it("renders a turn notice (e.g. images stripped for a no-vision model) as a neutral notice", () => {
    const { container } = render(
      <MessageList
        messages={[
          msg({
            id: "notice",
            role: "system",
            content: "已自动移除历史中的图片后重试:当前模型不支持图片输入。",
            completionState: "turn_notice",
          }),
        ]}
        streaming={false}
        cwd={null}
      />,
    );
    expect(screen.getByText(/已自动移除历史中的图片/)).toBeTruthy();
    expect(container.querySelector(".justify-end")).toBeNull();
  });

  it("never renders a legacy tool-amplification notice as a visible warning", () => {
    const { container } = render(
      <MessageList
        messages={[
          msg({
            id: "amplification-warning",
            role: "system",
            content: "本回合工具调用较多，系统已要求复用已有证据并收敛剩余步骤。",
            completionState: "turn_notice",
          }),
        ]}
        streaming={false}
        cwd={null}
      />,
    );
    // M193：收敛只在工具结果通道里说明卡住的证据，不再有可见警告。
    expect(screen.queryByText(/工具调用较多/)).toBeNull();
    expect(container.querySelector(".text-status-warning")).toBeNull();
  });

  it("renders a verification-incomplete warning as an amber notice, with the reply left visible", () => {
    // 2026-07-21 field report: exhausting gate recovery used to FOLD the
    // reply and kill the turn with an untranslated internal error. Now the
    // reply stands and a plain-Chinese warning follows it.
    const { container } = render(
      <MessageList
        messages={[
          msg({ id: "answer", content: "这是最终回复内容。" }),
          msg({
            id: "warn",
            role: "user",
            content: "⚠ 以上回复未经完整验证:本轮修改后仍有检查未复验。",
            completionState: "gate_warning",
          }),
        ]}
        streaming={false}
        cwd={null}
      />,
    );
    expect(screen.getByText(/这是最终回复内容/)).toBeTruthy();
    expect(screen.getByText(/未经完整验证/)).toBeTruthy();
    expect(container.querySelector(".justify-end")).toBeNull();
  });
});
