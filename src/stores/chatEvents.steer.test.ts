// SPDX-License-Identifier: Apache-2.0
//
// Mid-run steering: a message typed while the agent works reaches the model at
// its next round boundary. Until the loop confirms that, the bubble must read
// as undelivered — the model genuinely has not seen it yet.

import { describe, it, expect } from "vitest";
import { reduceChatStreamEvent, type ChatEventState, type UIMessage } from "./chatEvents";

function stateWith(messages: UIMessage[]): ChatEventState {
  return {
    messages,
    streaming: true,
    inputTokenTotal: 0,
    outputTokenTotal: 0,
    pendingPermission: null,
    contextUsage: null,
    compressionToast: null,
  };
}

const pendingSteer = (id: string, content: string): UIMessage => ({
  id,
  role: "user",
  content,
  createdAt: 1,
  steerPending: true,
});

describe("steer_rejected", () => {
  const receipt = {
    type: "steer_rejected" as const, root_turn_id: "root", client_message_id: "b", message_id: "saved",
  };
  const steer = (id: string) => ({
    ...pendingSteer(id, "同样的正文"), rootTurnId: "root", steerClientMessageId: id,
  });
  const assistant: UIMessage = {
    role: "assistant", id: "assistant", rootTurnId: "root", createdAt: 1, content: "",
  };

  it("preserves the rejection when late tool output follows objective_failed", () => {
    const rejected = reduceChatStreamEvent(stateWith([steer("b"), assistant]), receipt, assistant.id);
    const stopped = reduceChatStreamEvent(rejected, { type: "error", message: "附件无法核验" }, assistant.id);
    const settled = reduceChatStreamEvent(stopped, {
      type: "turn_settled", root_turn_id: "root", run_instance_id: "run", status: "objective_failed",
    }, assistant.id);
    const late = reduceChatStreamEvent(settled, {
      type: "tool_call_start", id: "late", name: "read_xlsx", args: {},
    }, assistant.id);
    expect(late).toBe(settled);
    expect(settled.messages[0].steerRejected).toBe(true);
    expect(settled.messages[1].turnSettledAt).toBeDefined();
  });

  it("rejects only the matching client in this root and leaves settlement to the owner", () => {
    const first = steer("a");
    const second = steer("b");
    const state = stateWith([first, second, assistant]);
    const next = reduceChatStreamEvent(state, receipt, assistant.id);
    expect(next.streaming).toBe(true);
    expect(next.messages[0]).toBe(first);
    expect(next.messages[1]).toEqual({
      ...second, id: "saved", steerPending: undefined, steerRejected: true,
    });
    expect(reduceChatStreamEvent(next, receipt, assistant.id)).toBe(next);
  });

  it.each([
    { client_message_id: null }, { client_message_id: "" }, { client_message_id: "unknown" },
    { message_id: "" }, { message_id: "assistant" }, { root_turn_id: "" },
    { root_turn_id: "old-root" }, { source_root_turn_id: "other" },
  ])("ignores missing or mismatched identity %o", (change) => {
    const state = stateWith([steer("b"), assistant]);
    expect(reduceChatStreamEvent(state, { ...receipt, ...change }, assistant.id)).toBe(state);
  });

  it("does not guess between duplicate client ids or consume an earlier root's steer", () => {
    for (const rows of [
      [steer("b"), { ...steer("c"), steerClientMessageId: "b" }],
      [{ ...steer("b"), rootTurnId: "other" }],
    ]) {
      const state = stateWith([...rows, assistant]);
      expect(reduceChatStreamEvent(state, receipt, assistant.id)).toBe(state);
    }
  });
});

describe("steer_applied", () => {
  it("confirms the pending steer and adopts its persisted id", () => {
    const next = reduceChatStreamEvent(
      stateWith([pendingSteer("local-1", "改用 chrome channel")]),
      { type: "steer_applied", message_id: "db-42", content: "改用 chrome channel" },
      "assistant-1",
    );

    expect(next.messages[0].steerPending).toBeUndefined();
    expect(next.messages[0].id).toBe("db-42");
    expect(next.messages[0].content).toBe("改用 chrome channel");
  });

  it("keeps the local id when the run is anonymous and nothing was persisted", () => {
    const next = reduceChatStreamEvent(
      stateWith([pendingSteer("local-1", "别提交")]),
      { type: "steer_applied", message_id: null, content: "别提交" },
      "assistant-1",
    );

    expect(next.messages[0].steerPending).toBeUndefined();
    expect(next.messages[0].id).toBe("local-1");
  });

  it("confirms one steer per event when the same text was sent twice", () => {
    const next = reduceChatStreamEvent(
      stateWith([pendingSteer("local-1", "停"), pendingSteer("local-2", "停")]),
      { type: "steer_applied", message_id: "db-1", content: "停" },
      "assistant-1",
    );

    expect(next.messages[0].steerPending).toBeUndefined();
    expect(next.messages[1].steerPending).toBe(true);
  });

  it("leaves already-delivered user turns alone", () => {
    const delivered: UIMessage = { id: "u1", role: "user", content: "停", createdAt: 1 };
    const next = reduceChatStreamEvent(
      stateWith([delivered, pendingSteer("local-1", "停")]),
      { type: "steer_applied", message_id: "db-1", content: "停" },
      "assistant-1",
    );

    expect(next.messages[0].id).toBe("u1");
    expect(next.messages[1].id).toBe("db-1");
    expect(next.messages[1].steerPending).toBeUndefined();
  });
});
